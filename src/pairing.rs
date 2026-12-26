use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use ed25519_dalek::{SigningKey, VerifyingKey};
use rand::{rngs::OsRng, Rng, RngCore};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use uuid::Uuid;

use crate::remote_keyboard::{KeyboardEditError, KeyboardField};
use crate::{Error, Result};

pub const PAIRING_WINDOW: Duration = Duration::from_secs(120);
const AUTOMATIC_PAIRING_COOLDOWN: Duration = Duration::from_secs(300);

struct PairingWindow {
    generation: u64,
    pin: u32,
    expires: Instant,
    attempts: u8,
    show_code: bool,
}

struct Pairing {
    window: Option<PairingWindow>,
    next_automatic: Option<Instant>,
    status: &'static str,
    connected_remotes: usize,
    remotes_with_input: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct JellyfinButtons {
    // Guide can bring the channel rocker with it. Require a fresh opt-in
    // even if 2.21.0's "Enable All" saved guide=true.
    #[serde(rename = "guide_layout")]
    pub guide: bool,
    pub subtitles: bool,
    pub skip_intro: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PointerAcceleration {
    Off,
    Adaptive,
    Fast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct RemoteControls {
    pub pointer_acceleration: PointerAcceleration,
    pub scroll_percent: u8,
    pub jellyfin: JellyfinButtons,
}

impl Default for RemoteControls {
    fn default() -> Self {
        Self {
            pointer_acceleration: if cfg!(target_os = "macos") {
                PointerAcceleration::Adaptive
            } else {
                PointerAcceleration::Off
            },
            scroll_percent: if cfg!(target_os = "macos") { 20 } else { 15 },
            jellyfin: JellyfinButtons::default(),
        }
    }
}

impl RemoteControls {
    fn valid(&self) -> bool {
        matches!(self.scroll_percent, 0 | 15 | 20 | 25)
    }

    fn load(path: &Path) -> Self {
        fs::read(path.join("remote-controls.json"))
            .ok()
            .and_then(|data| serde_json::from_slice::<Self>(&data).ok())
            .filter(Self::valid)
            .unwrap_or_default()
    }

    pub(crate) fn in_scroll_strip(self, x: f64, width: f64) -> bool {
        self.scroll_percent > 0
            && (width * f64::from(100 - self.scroll_percent) / 100.0..=width).contains(&x)
    }
}

pub struct PairingState {
    controls: Mutex<RemoteControls>,
    path: PathBuf,
    _lock: File,
    pub(crate) signing_key: SigningKey,
    pub(crate) identifier: String,
    pub(crate) mac: [u8; 6],
    pairing: Mutex<Pairing>,
    remotes: Mutex<HashMap<[u8; 32], VecDeque<VerifiedConnection>>>,
    pub(crate) suspended: watch::Sender<bool>,
    pub(crate) keyboard_fields: Mutex<KeyboardFields>,
    pub(crate) diagnostics: Diagnostics,
}

// Rapport can return to an earlier encrypted connection. Retain a small
// per-phone pool, independent of the listener and its LAN or Nearby route.
const MAX_VERIFIED_PER_PHONE: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    Ready,
    Active,
    Parked,
    Retired,
}

struct VerifiedConnection {
    number: u64,
    role: watch::Sender<Role>,
}

type KeyboardFields = HashMap<([u8; 32], [u8; 16]), (watch::Sender<Role>, KeyboardField)>;

#[derive(Default)]
pub(crate) struct Diagnostics {
    pub connections: AtomicU64,
    // Volatile milestones only. Never store peer addresses, IDs or input payloads.
    recent: Mutex<VecDeque<(Instant, u64, &'static str)>>,
    pub verified_connections: AtomicU32,
    pub verification_rejections: AtomicU32,
    pub replaced_connections: AtomicU32,
    pub warm_reopens: AtomicU32,
    pub protocol_errors: AtomicU32,
    pub read_timeouts: AtomicU32,
    pub preverify_timeouts: AtomicU32,
    pub media_probes: AtomicU32,
    pub airplay_probes: AtomicU32,
    pub(crate) last_verify_ms: Mutex<Option<u128>>,
    pub(crate) last_open_ms: Mutex<Option<u128>>,
    pub double_clicks: AtomicU32,
    pub triple_clicks: AtomicU32,
    pub right_clicks: AtomicU32,
    pub keyboard_subscriptions: AtomicU32,
    pub keyboard_focuses: AtomicU32,
    pub keyboard_messages: AtomicU32,
    pub keyboard_edits: AtomicU32,
    pub keyboard_matched: AtomicU32,
    pub keyboard_posted: AtomicU32,
    pub keyboard_composition_updates: AtomicU32,
    pub keyboard_suggestions: AtomicU32,
    pub keyboard_session_edits: AtomicU32,
    pub keyboard_scope_rejections: AtomicU32,
    pub keyboard_failures: [AtomicU32; KeyboardEditError::NoEdit as usize + 1],
    pub keyboard_version: Mutex<Option<u64>>,
    pub player: AtomicU8,
    pub native_skips: AtomicU32,
    pub scroll_gestures: AtomicU32,
    pub back_presses: AtomicU32,
}

fn timing(value: &Mutex<Option<u128>>) -> String {
    value
        .lock()
        .unwrap()
        .map_or_else(|| "—".to_owned(), |ms| format!("{ms} ms"))
}

impl PairingState {
    pub fn open(path: &Path) -> Result<Self> {
        fs::create_dir_all(path)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path.join("receiver.lock"))?;
        lock.try_lock().map_err(|err| {
            Error::Protocol(format!("cannot lock state at {}: {err}", path.display()))
        })?;
        let key_path = path.join("identity.key");
        let private_key = match fs::read(&key_path) {
            Ok(key) => key
                .try_into()
                .map_err(|_| Error::Protocol("invalid identity.key".into()))?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                let mut key = [0; 32];
                OsRng.fill_bytes(&mut key);
                write_private(&key_path, &key)?;
                key
            }
            Err(err) => return Err(err.into()),
        };
        let identity_hash = Sha256::new()
            .chain_update(b"myRemote device identifier v1")
            .chain_update(private_key)
            .finalize();
        let identifier = Uuid::from_bytes(identity_hash[..16].try_into().unwrap())
            .to_string()
            .to_uppercase();
        let mut mac: [u8; 6] = identity_hash[16..22].try_into().unwrap();
        mac[0] = (mac[0] | 2) & !1;
        Ok(Self {
            controls: Mutex::new(RemoteControls::load(path)),
            path: path.to_owned(),
            _lock: lock,
            signing_key: SigningKey::from_bytes(&private_key),
            identifier,
            mac,
            pairing: Mutex::new(Pairing {
                window: None,
                next_automatic: None,
                status: "Waiting for iPhone",
                connected_remotes: 0,
                remotes_with_input: 0,
            }),
            remotes: Mutex::default(),
            suspended: watch::channel(false).0,
            keyboard_fields: Mutex::default(),
            diagnostics: Diagnostics::default(),
        })
    }

    pub fn controls(&self) -> RemoteControls {
        *self.controls.lock().unwrap()
    }

    pub fn save_controls(&self, settings: RemoteControls) -> io::Result<()> {
        if !settings.valid() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid scroll width",
            ));
        }
        // Only the Mac menu writes settings. Never block input on a file write.
        write_private(
            &self.path.join("remote-controls.json"),
            &serde_json::to_vec(&settings)?,
        )?;
        *self.controls.lock().unwrap() = settings;
        Ok(())
    }

    pub(crate) fn pause_buttons(&self, socket: u64, offered: JellyfinButtons) {
        let mut controls = self.controls.lock().unwrap();
        // Leave any intervening menu changes alone. A manual toggle or
        // restarting the Mac receiver allows another attempt.
        if controls.jellyfin == offered {
            controls.jellyfin = JellyfinButtons::default();
            self.milestone(socket, "Jellyfin buttons paused after early disconnect");
        }
    }

    pub(crate) fn milestone(&self, socket: u64, stage: &'static str) {
        let mut recent = self.diagnostics.recent.lock().unwrap();
        if recent.len() == 12 {
            recent.pop_front();
        }
        recent.push_back((Instant::now(), socket, stage));
    }

    pub fn connection_report(&self) -> String {
        use std::fmt::Write;
        let counters = &self.diagnostics;
        let mut report = format!(
            "Verified {} · Warm reopens {} · Timeouts {} · Protocol errors {}",
            counters.verified_connections.load(Ordering::Relaxed),
            counters.warm_reopens.load(Ordering::Relaxed),
            counters.read_timeouts.load(Ordering::Relaxed),
            counters.protocol_errors.load(Ordering::Relaxed)
        );
        let _ = write!(
            report,
            " · Right edge {}% · Scroll gestures {}",
            self.controls().scroll_percent,
            counters.scroll_gestures.load(Ordering::Relaxed)
        );
        let (mut active, mut ready, mut parked) = (0, 0, 0);
        for socket in self.remotes.lock().unwrap().values().flatten() {
            match *socket.role.borrow() {
                Role::Active => active += 1,
                Role::Ready => ready += 1,
                Role::Parked => parked += 1,
                Role::Retired => {}
            }
        }
        let _ = write!(
            report,
            "\nSockets now · {active} active · {ready} ready · {parked} parked · Handovers {}\nLast socket → verified {} · Verified → Remote {}\nVerify rejects {} · Timeouts before verification {} · Media / AirPlay probes {} / {}",
            counters.replaced_connections.load(Ordering::Relaxed),
            timing(&counters.last_verify_ms),
            timing(&counters.last_open_ms),
            counters.verification_rejections.load(Ordering::Relaxed),
            counters.preverify_timeouts.load(Ordering::Relaxed),
            counters.media_probes.load(Ordering::Relaxed),
            counters.airplay_probes.load(Ordering::Relaxed)
        );
        let recent = counters.recent.lock().unwrap();
        if recent.is_empty() {
            report.push_str("\nNo incoming Remote connections yet.");
        } else {
            let now = Instant::now();
            for (when, number, stage) in recent.iter() {
                let age = now.duration_since(*when).as_secs_f32();
                let _ = write!(report, "\n{age:.3}s ago · #{number} · {stage}");
            }
        }
        report
    }

    pub fn remote_diagnostics(&self) -> String {
        let counters = &self.diagnostics;
        let read = |counter: &AtomicU32| counter.load(Ordering::Relaxed);
        let player = match counters.player.load(Ordering::Relaxed) {
            1 => "Jellyfin",
            2 => "YouTube",
            _ => "None",
        };
        let keyboard_version = counters
            .keyboard_version
            .lock()
            .unwrap()
            .map_or_else(|| "—".to_owned(), |version| version.to_string());
        let failed = |error: KeyboardEditError| read(&counters.keyboard_failures[error as usize]);
        format!(
            "Companion sockets / verified: {} / {}\nSession handovers / warm reopens: {} / {}\nLast socket → verified: {}\nLast verified → first Remote ready: {}\nVerify rejects / timeouts / protocol errors: {} / {} / {}\nMedia Remote / AirPlay probes: {} / {}\nKeyboard requests / fields offered: {} / {}\nKeyboard messages / decoded / matched / posted: {} / {} / {} / {}\nKeyboard composition updates / suggestions: {} / {}\nKeyboard envelope / archive / operation errors: {} / {} / {}\nKeyboard target / output errors / no edit: {} / {} / {}\nKeyboard session-scoped / scope rejected: {} / {}\nLast keyboard version: {keyboard_version}\nLast player advertised: {player}\nNative skip commands / Back presses: {} / {}\nDouble-click / triple-click / right-click events sent: {} / {} / {}",
            counters.connections.load(Ordering::Relaxed),
            read(&counters.verified_connections),
            read(&counters.replaced_connections),
            read(&counters.warm_reopens),
            timing(&counters.last_verify_ms),
            timing(&counters.last_open_ms),
            read(&counters.verification_rejections),
            read(&counters.read_timeouts),
            read(&counters.protocol_errors),
            read(&counters.media_probes),
            read(&counters.airplay_probes),
            read(&counters.keyboard_subscriptions),
            read(&counters.keyboard_focuses),
            read(&counters.keyboard_messages),
            read(&counters.keyboard_edits),
            read(&counters.keyboard_matched),
            read(&counters.keyboard_posted),
            read(&counters.keyboard_composition_updates),
            read(&counters.keyboard_suggestions),
            failed(KeyboardEditError::Envelope),
            failed(KeyboardEditError::Archive),
            failed(KeyboardEditError::Operation),
            failed(KeyboardEditError::Target),
            failed(KeyboardEditError::Output),
            failed(KeyboardEditError::NoEdit),
            read(&counters.keyboard_session_edits),
            read(&counters.keyboard_scope_rejections),
            read(&counters.native_skips),
            read(&counters.back_presses),
            read(&counters.double_clicks),
            read(&counters.triple_clicks),
            read(&counters.right_clicks),
        )
    }

    pub(crate) fn register_verified(
        &self,
        controller: [u8; 32],
        number: u64,
        role: watch::Sender<Role>,
    ) {
        let mut remotes = self.remotes.lock().unwrap();
        if *self.suspended.borrow() {
            role.send_replace(Role::Retired);
            return;
        }
        let sockets = remotes.entry(controller).or_default();
        if sockets.len() >= MAX_VERIFIED_PER_PHONE {
            // Never displace the live remote to make room for a preflight.
            if let Some(index) = sockets
                .iter()
                .position(|s| *s.role.borrow() != Role::Active)
            {
                sockets
                    .remove(index)
                    .unwrap()
                    .role
                    .send_replace(Role::Retired);
            }
        }
        sockets.push_back(VerifiedConnection { number, role });
    }

    pub(crate) fn claim_remote(
        &self,
        controller: [u8; 32],
        number: u64,
        explicit_start: bool,
    ) -> bool {
        let mut remotes = self.remotes.lock().unwrap();
        let Some(sockets) = remotes.get_mut(&controller) else {
            return false;
        };
        let Some(index) = sockets.iter().position(|s| s.number == number) else {
            return false;
        };
        if *sockets[index].role.borrow() == Role::Active {
            return true;
        }
        if let Some(active) = sockets.iter().find(|s| *s.role.borrow() == Role::Active) {
            // A delayed button or touch must never steal a live session.
            if !explicit_start {
                return false;
            }
            active.role.send_replace(Role::Parked);
            self.diagnostics
                .replaced_connections
                .fetch_add(1, Ordering::Relaxed);
        }
        let current = sockets.remove(index).unwrap();
        current.role.send_replace(Role::Active);
        sockets.push_back(current);
        true
    }

    pub(crate) fn mark_remote_closed(&self, controller: [u8; 32], number: u64) {
        let remotes = self.remotes.lock().unwrap();
        if let Some(socket) = remotes
            .get(&controller)
            .and_then(|sockets| sockets.iter().find(|s| s.number == number))
        {
            socket.role.send_replace(Role::Parked);
        }
    }

    pub(crate) fn release_remote(&self, controller: [u8; 32], number: u64) {
        let mut remotes = self.remotes.lock().unwrap();
        if let Some(sockets) = remotes.get_mut(&controller) {
            sockets.retain(|s| s.number != number);
            if sockets.is_empty() {
                remotes.remove(&controller);
            }
        }
    }

    pub fn enable_pairing_on_request(&self) {
        self.pairing.lock().unwrap().next_automatic = Some(Instant::now());
    }

    pub fn enable_pairing(&self) -> u32 {
        let mut pairing = self.pairing.lock().unwrap();
        let now = Instant::now();
        if let Some(window) = pairing
            .window
            .as_mut()
            .filter(|window| now < window.expires && window.attempts > 0)
        {
            window.show_code = false;
            return window.pin;
        }
        pairing.open(now, false)
    }

    pub fn pairing_code(&self) -> Option<u32> {
        self.pairing
            .lock()
            .unwrap()
            .window
            .as_ref()
            .filter(|window| Instant::now() < window.expires)
            .map(|window| window.pin)
    }

    pub fn take_requested_code(&self) -> Option<u32> {
        let mut pairing = self.pairing.lock().unwrap();
        let window = pairing.window.as_mut()?;
        if Instant::now() < window.expires && std::mem::take(&mut window.show_code) {
            return Some(window.pin);
        }
        None
    }

    pub fn connection_status(&self) -> &'static str {
        let pairing = self.pairing.lock().unwrap();
        if pairing.remotes_with_input > 0 {
            "iPhone input received"
        } else if pairing.connected_remotes > 0 {
            "iPhone remote connected"
        } else {
            pairing.status
        }
    }

    pub fn set_companion_suspended(&self, suspended: bool) {
        let mut remotes = self.remotes.lock().unwrap();
        let changed = self.suspended.send_if_modified(|current| {
            if *current == suspended {
                return false;
            }
            if !suspended {
                self.set_connection_status("Waiting for iPhone");
            }
            *current = suspended;
            true
        });
        if changed && suspended {
            // Revoke queued work before a rapid wake can admit fresh sockets.
            // Socket tasks may still be waiting to observe the power change.
            for socket in remotes.values().flatten() {
                socket.role.send_replace(Role::Retired);
            }
            remotes.clear();
        }
    }

    pub(crate) fn set_connection_status(&self, status: &'static str) {
        self.pairing.lock().unwrap().status = status;
    }

    pub(crate) fn remote_started(&self) {
        self.pairing.lock().unwrap().connected_remotes += 1;
    }

    pub(crate) fn remote_received_input(&self) {
        self.pairing.lock().unwrap().remotes_with_input += 1;
    }

    pub(crate) fn remote_stopped(&self, received_input: bool) {
        let mut pairing = self.pairing.lock().unwrap();
        pairing.connected_remotes -= 1;
        if received_input {
            pairing.remotes_with_input -= 1;
        }
    }

    pub(crate) fn begin_pairing(&self) -> Option<(u32, u64)> {
        let mut pairing = self.pairing.lock().unwrap();
        let now = Instant::now();
        if pairing
            .window
            .as_ref()
            .is_none_or(|window| now >= window.expires)
        {
            if !pairing.next_automatic.is_some_and(|next| now >= next) {
                pairing.status = "iPhone requested pairing · choose Pair iPhone";
                return None;
            }
            pairing.open(now, true);
        }
        let window = pairing.window.as_mut().unwrap();
        if window.attempts == 0 {
            pairing.status = "Pairing attempts used · choose Pair iPhone";
            return None;
        }
        window.attempts -= 1;
        Some((window.pin, window.generation))
    }

    pub(crate) fn trust(&self, generation: u64, id: &[u8], key: [u8; 32]) -> Result<()> {
        let mut pairing = self.pairing.lock().unwrap();
        if !pairing.window.as_ref().is_some_and(|window| {
            window.generation == generation && Instant::now() < window.expires
        }) {
            return Err(Error::Protocol("pairing window closed".into()));
        }
        write_private(&self.controller_file(id), &key)?;
        pairing.window = None;
        pairing.status = "iPhone paired";
        Ok(())
    }

    pub(crate) fn controller_key(&self, id: &[u8]) -> Result<VerifyingKey> {
        let key: [u8; 32] = fs::read(self.controller_file(id))
            .map_err(|_| Error::Protocol("controller is not paired".into()))?
            .try_into()
            .map_err(|_| Error::Protocol("invalid stored controller key".into()))?;
        VerifyingKey::from_bytes(&key).map_err(|_| Error::Protocol("invalid controller key".into()))
    }

    pub fn forget_phones(&self) -> Result<usize> {
        let mut count = 0;
        for entry in fs::read_dir(&self.path)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry.file_name().to_string_lossy().starts_with("phone-")
            {
                fs::remove_file(entry.path())?;
                count += 1;
            }
        }
        Ok(count)
    }

    fn controller_file(&self, id: &[u8]) -> PathBuf {
        self.path
            .join(format!("phone-{}.pub", hex::encode(Sha256::digest(id))))
    }
}

impl Pairing {
    fn open(&mut self, now: Instant, show_code: bool) -> u32 {
        let pin = OsRng.gen_range(1000..=9999);
        self.window = Some(PairingWindow {
            generation: OsRng.next_u64(),
            pin,
            expires: now + PAIRING_WINDOW,
            attempts: if show_code { 3 } else { 8 },
            show_code,
        });
        if self.next_automatic.is_some() {
            self.next_automatic = Some(now + AUTOMATIC_PAIRING_COOLDOWN);
        }
        self.status = "Waiting for the pairing code";
        pin
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temporary = path.with_extension("pending");
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrading_keeps_player_buttons_but_requires_opt_in_for_the_guide_layout() {
        let settings: RemoteControls = serde_json::from_str(
            r#"{"scroll_percent":25,"jellyfin":{"guide":true,"subtitles":true,"skip_intro":true}}"#,
        )
        .unwrap();
        assert_eq!(settings.scroll_percent, 25);
        assert!(!settings.jellyfin.guide);
        assert_eq!(
            settings.pointer_acceleration,
            RemoteControls::default().pointer_acceleration
        );
        assert!(settings.jellyfin.subtitles && settings.jellyfin.skip_intro);
    }

    #[test]
    fn controls_preserve_preferences_and_reject_invalid_widths() {
        let directory = tempfile::tempdir().unwrap();
        let state = PairingState::open(directory.path()).unwrap();
        let mut settings = state.controls();
        assert_eq!(settings.jellyfin, JellyfinButtons::default());
        settings.jellyfin.guide = true;
        settings.pointer_acceleration = PointerAcceleration::Fast;
        for width in [0, 15, 20, 25] {
            settings.scroll_percent = width;
            state.save_controls(settings).unwrap();
            let x = 4.0 * f64::from(100 - width);
            assert!(!settings.in_scroll_strip(x - 0.01, 400.0));
            assert_eq!(settings.in_scroll_strip(x, 400.0), width != 0);
            assert_eq!(settings.in_scroll_strip(400.0, 400.0), width != 0);
        }
        assert!(state
            .save_controls(RemoteControls {
                scroll_percent: 101,
                ..settings
            })
            .is_err());
        assert_eq!(state.controls(), settings);
        drop(state);
        let state = PairingState::open(directory.path()).unwrap();
        assert_eq!(state.controls(), settings);
        state.pause_buttons(1, JellyfinButtons::default());
        assert_eq!(state.controls(), settings);
        state.pause_buttons(1, settings.jellyfin);
        assert_eq!(state.controls().jellyfin, JellyfinButtons::default());
        assert_eq!(state.controls().scroll_percent, 25);
    }

    #[test]
    fn rapid_sleep_and_wake_revoke_queued_input_before_the_socket_tasks_run() {
        let directory = tempfile::tempdir().unwrap();
        let state = PairingState::open(directory.path()).unwrap();
        let phone = [7; 32];
        let register = |number| {
            let role = watch::channel(Role::Ready).0;
            state.register_verified(phone, number, role.clone());
            role
        };
        let first = register(1);
        assert!(state.claim_remote(phone, 1, true));
        let preflight = register(2);
        state.set_companion_suspended(true);
        let late = register(3);
        state.set_companion_suspended(false);
        for role in [first, preflight, late] {
            assert_eq!(*role.borrow(), Role::Retired);
        }
        assert!(!state.claim_remote(phone, 1, true));
        let fresh = register(4);
        assert!(state.claim_remote(phone, 4, true));
        assert_eq!(*fresh.borrow(), Role::Active);
    }

    #[test]
    fn background_connection_status_does_not_hide_live_remote_input() {
        let directory = tempfile::tempdir().unwrap();
        let state = PairingState::open(directory.path()).unwrap();
        state.remote_started();
        state.remote_received_input();
        state.remote_started();
        state.set_connection_status("iPhone verified · waiting for Remote session");
        assert_eq!(state.connection_status(), "iPhone input received");

        state.remote_stopped(true);
        assert_eq!(state.connection_status(), "iPhone remote connected");

        state.set_connection_status("iPhone remote disconnected");
        state.remote_stopped(false);
        assert_eq!(state.connection_status(), "iPhone remote disconnected");
    }
}
