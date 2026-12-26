//! One read-only snapshot per local connection. No command parser or history file.
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use myremote::PairingState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::mac_accessibility::Permission;
use crate::mac_bonjour::Bonjour;
use crate::{input, ActiveReceiver, Options, VERSION};

const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REPORT: u64 = 8192;

pub fn summary(
    state: &PairingState,
    bonjour: Option<&Bonjour>,
    dry_run: bool,
    permission: Option<Permission>,
) -> String {
    let discovery = bonjour.map_or_else(
        || "via Tailscale bridge".into(),
        |service| format!("{:?}", service.status()),
    );
    let nearby = bonjour.and_then(Bonjour::nearby_status).map_or_else(
        || "off".into(),
        |status| {
            // Registration can be ready while the peer interface is dormant.
            // Neither the index nor a local address proves phone reachability.
            let awdl = match if_addrs::get_if_addrs() {
                Ok(interfaces)
                    if interfaces
                        .iter()
                        .any(|i| i.name == "awdl0" && i.is_oper_up()) =>
                {
                    "active"
                }
                Ok(_) => "inactive",
                Err(_) => "unknown",
            };
            format!("{status:?} · AWDL {awdl}")
        },
    );
    // A fresh probe can succeed while the running process is still blocked.
    let pointer = if dry_run {
        "disabled in dry run"
    } else if input::can_post_input() {
        "allowed"
    } else if permission == Some(Permission::PostEvents) {
        "restart myRemote to apply permission"
    } else {
        "needs Accessibility permission"
    };
    format!(
        "myRemote {VERSION} · Bonjour {discovery} · Nearby {nearby}\nMouse control · {pointer}\n{}",
        state.connection_report()
    )
}

fn path(options: &Options) -> io::Result<PathBuf> {
    options
        .state_dir
        .clone()
        .or_else(crate::default_state_dir)
        .map(|dir| dir.join("report.sock"))
        .ok_or_else(|| io::Error::other("No user state directory found"))
}

fn same_user(socket: &UnixStream) -> bool {
    socket
        .peer_cred()
        .is_ok_and(|peer| peer.uid() == unsafe { libc::geteuid() })
}

pub async fn read(options: &Options) -> io::Result<String> {
    let path = path(options)?;
    timeout(TIMEOUT, async {
        let socket = UnixStream::connect(path).await.map_err(|err| {
            io::Error::new(err.kind(), format!("Cannot read the connection report from myRemote. Check that the app is running and up to date. ({err})"))
        })?;
        if !same_user(&socket) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut report = String::new();
        socket.take(MAX_REPORT).read_to_string(&mut report).await?;
        if report.len() >= MAX_REPORT as usize
            || !report.starts_with("myRemote ")
            || report.chars().any(|c| c.is_control() && c != '\n')
        {
            return Err(io::Error::other("Invalid connection report"));
        }
        Ok(report)
    }).await?
}

pub struct Server {
    path: PathBuf,
    task: JoinHandle<()>,
}

// PairingState holds the exclusive receiver.lock for this directory. Only
// recover our own stale socket after a crash. Never unlink a file or symlink.
fn bind(path: &Path) -> io::Result<UnixListener> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() } => {
            fs::remove_file(path)?
        }
        Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

impl Server {
    pub fn start(
        options: &Options,
        active: &ActiveReceiver,
        permission: Option<watch::Receiver<Permission>>,
    ) -> Option<Self> {
        let (path, listener) =
            match path(options).and_then(|path| bind(&path).map(|listener| (path, listener))) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!("Local connection report unavailable: {error}");
                    return None;
                }
            };
        let state = Arc::downgrade(&active.state);
        let discovery = active.bonjour.as_ref().map(Arc::downgrade);
        let dry_run = options.dry_run;
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                };
                if !same_user(&socket) {
                    continue;
                }
                let report = {
                    let Some(state) = state.upgrade() else { break };
                    let bonjour = discovery.as_ref().and_then(|b| b.upgrade());
                    summary(
                        &state,
                        bonjour.as_deref(),
                        dry_run,
                        permission.as_ref().map(|p| *p.borrow()),
                    )
                };
                let _ = timeout(TIMEOUT, socket.write_all(report.as_bytes())).await;
            }
        });
        Some(Self { path, task })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        if fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tailnet_host_reports_that_discovery_runs_on_the_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let state = PairingState::open(dir.path()).unwrap();
        let report = summary(&state, None, true, None);
        assert!(report.contains("Bonjour via Tailscale bridge · Nearby off"));
        assert!(report.contains("disabled in dry run"));
    }

    #[tokio::test]
    async fn recovers_stale_socket_but_leaves_files_and_symlinks_alone() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("report.sock");
        drop(bind(&path).unwrap());
        drop(bind(&path).unwrap());
        fs::remove_file(&path).unwrap();
        fs::write(&path, "preserve").unwrap();
        assert!(bind(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "preserve");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(bind(&link).is_err());
        assert!(link.is_symlink());
    }
}
