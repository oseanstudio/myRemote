use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use mdns_sd::{DaemonEvent, IfKind, IfPredicate, ServiceDaemon, ServiceInfo};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{timeout, timeout_at, Instant};
use tracing::{debug, warn};

use crate::pairing::{Role, PAIRING_WINDOW};
use crate::session::{CompanionSession, Endpoint, DEVICE_MODEL, SOURCE_VERSION};
use crate::{Error, FrameType, PairingState, RemoteInput, Result, TrackpadMode};

const MAX_FRAME_SIZE: usize = 64 * 1024;
pub const MAX_CONNECTIONS: usize = 32;
const COMPANION_FLAGS: u32 = 0x36782;
#[cfg(target_os = "macos")]
const COMPANION_AWDL_CONNECT: u32 = 0x800;
pub const TAILNET_PORTS: [u16; 3] = [49152, 49153, 49154];
#[cfg(target_os = "macos")]
pub const PEER_AIRPLAY_SERVICE: &str = "_airplay-p2p._tcp";

pub struct Receiver {
    mdns: Option<(ServiceDaemon, Vec<String>)>,
    listeners: Vec<JoinHandle<()>>,
    pub ports: [u16; 3],
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DiscoveryRecord {
    pub service_type: String,
    pub port: u16,
    pub txt: Vec<(String, String)>,
}

#[cfg(target_os = "macos")]
pub struct PeerTarget {
    name: Arc<str>,
    pairing: Arc<PairingState>,
    mode: TrackpadMode,
    input: Arc<dyn RemoteInput>,
}

#[cfg(target_os = "macos")]
impl PeerTarget {
    pub fn new(
        name: String,
        pairing: Arc<PairingState>,
        mode: TrackpadMode,
        input: Arc<dyn RemoteInput>,
    ) -> Self {
        Self {
            name: name.into(),
            pairing,
            mode,
            input,
        }
    }

    pub fn records(&self) -> [DiscoveryRecord; 4] {
        // Rapport's AWDL browser requires the connect flag on _companion-link._tcp.
        let [media, mut companion, airplay] = discovery_records(
            &self.name,
            &self.pairing,
            [0; 3],
            COMPANION_FLAGS | COMPANION_AWDL_CONNECT,
        );
        companion.txt.push(("rpNm".into(), self.name.to_string()));
        // Both AirPlay discovery records use the same pairing identity and capabilities.
        let peer_airplay = DiscoveryRecord {
            service_type: PEER_AIRPLAY_SERVICE.to_owned(),
            port: airplay.port,
            txt: airplay.txt.clone(),
        };
        [media, companion, airplay, peer_airplay]
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub async fn serve(
        &self,
        service: &str,
        stream: tokio::io::DuplexStream,
        port: u16,
        displaced: oneshot::Receiver<()>,
    ) {
        match service {
            "_companion-link._tcp" => {
                let (reader, writer) = tokio::io::split(stream);
                if let Err(error) = run_session(
                    (reader, writer),
                    Some(displaced),
                    self.input.clone(),
                    self.pairing.clone(),
                    self.name.clone(),
                    self.mode,
                    Endpoint::Nearby(port),
                )
                .await
                {
                    debug!("Nearby Companion connection ended: {error}");
                }
            }
            "_airplay._tcp" | PEER_AIRPLAY_SERVICE => {
                respond_to_discovery(stream, true, &self.pairing, &self.name).await;
            }
            "_mediaremotetv._tcp" => {
                respond_to_discovery(stream, false, &self.pairing, &self.name).await
            }
            _ => {}
        }
    }
}

impl Receiver {
    pub async fn start(
        name: String,
        ip: impl Into<Option<Ipv4Addr>>,
        pairing: Arc<PairingState>,
        mode: TrackpadMode,
        input: Arc<dyn RemoteInput>,
    ) -> Result<Self> {
        let ip = ip.into();
        let (mut receiver, records) = Self::listen(
            name.clone(),
            ip.unwrap_or(Ipv4Addr::UNSPECIFIED).into(),
            pairing.clone(),
            mode,
            input,
        )
        .await?;
        let device_id = hex::encode(pairing.mac);
        let host = format!("myremote-{device_id}.local.");
        let result = receiver.advertise(&name, &host, ip, &records);
        if let Err(error) = result {
            receiver.stop().await;
            return Err(error);
        }
        Ok(receiver)
    }

    pub fn advertise(
        &mut self,
        name: &str,
        host: &str,
        ip: impl Into<Option<Ipv4Addr>>,
        records: &[DiscoveryRecord],
    ) -> Result<()> {
        let ip = ip.into().filter(|ip| !ip.is_unspecified());
        let mdns = ServiceDaemon::new().map_err(mdns_error)?;
        // Keep the handle available for cleanup even if registration is interrupted.
        self.mdns = Some((mdns.clone(), Vec::new()));
        let events = mdns.monitor().map_err(mdns_error)?;
        mdns.set_ip_check_interval(1).map_err(mdns_error)?;
        mdns.disable_interface(IfKind::All).map_err(mdns_error)?;
        mdns.enable_interface(IfKind::Predicate(IfPredicate::new(
            move |interface| match interface.ip() {
                IpAddr::V4(address) => {
                    ip.map_or_else(|| is_lan_candidate(address), |ip| ip == address)
                }
                IpAddr::V6(_) => false,
            },
        )))
        .map_err(mdns_error)?;
        let (_, services) = self.mdns.as_mut().unwrap();
        for record in records {
            let txt: Vec<_> = record
                .txt
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            let info = ServiceInfo::new(
                &format!("{}.local.", record.service_type),
                name,
                host,
                ip.map(|ip| ip.to_string()).unwrap_or_default(),
                record.port,
                &txt[..],
            )
            .map_err(mdns_error)?;
            // The daemon updates these addresses and announces on newly available
            // interfaces, even when we opened the listener before a network was up.
            let info = if ip.is_none() {
                info.enable_addr_auto()
            } else {
                info
            };
            services.push(info.get_fullname().to_owned());
            mdns.register(info).map_err(mdns_error)?;
        }

        self.listeners.push(tokio::spawn(async move {
            while let Ok(event) = events.recv_async().await {
                match event {
                    DaemonEvent::Error(error) => warn!("Bonjour: {error}"),
                    DaemonEvent::Announce(service, interface) => {
                        debug!("Bonjour announced {service} on {interface}");
                    }
                    DaemonEvent::NameChange(change) => {
                        debug!("Bonjour renamed a record: {change:?}")
                    }
                    DaemonEvent::IpAdd(ip) => debug!("Bonjour added interface address {ip}"),
                    DaemonEvent::IpDel(ip) => debug!("Bonjour removed interface address {ip}"),
                    _ => {}
                }
            }
        }));
        Ok(())
    }

    /// Forward the advertised endpoints without decoding or modifying Companion traffic.
    pub async fn relay(
        ip: IpAddr,
        remote: Ipv4Addr,
        records: &mut [DiscoveryRecord],
    ) -> Result<Self> {
        let mut sockets = Vec::with_capacity(records.len());
        for record in records {
            let destination = SocketAddr::new(remote.into(), record.port);
            let listener = bind(ip, 0).await?;
            record.port = listener.local_addr()?.port();
            sockets.push((listener, destination));
        }
        Ok(Self {
            mdns: None,
            listeners: sockets
                .into_iter()
                .map(|(listener, target)| tokio::spawn(relay_endpoint(listener, target)))
                .collect(),
            ports: [0; 3],
        })
    }

    /// Start the TCP endpoints so the caller can publish them through platform Bonjour.
    pub async fn listen(
        name: String,
        ip: IpAddr,
        pairing: Arc<PairingState>,
        mode: TrackpadMode,
        input: Arc<dyn RemoteInput>,
    ) -> Result<(Self, Vec<DiscoveryRecord>)> {
        Self::listen_endpoints(name, ip, pairing, mode, input, false).await
    }

    pub async fn listen_tailnet(
        name: String,
        ip: Ipv4Addr,
        pairing: Arc<PairingState>,
        mode: TrackpadMode,
        input: Arc<dyn RemoteInput>,
    ) -> Result<(Self, Vec<DiscoveryRecord>)> {
        Self::listen_endpoints(name, ip.into(), pairing, mode, input, true).await
    }

    async fn listen_endpoints(
        name: String,
        ip: IpAddr,
        pairing: Arc<PairingState>,
        mode: TrackpadMode,
        input: Arc<dyn RemoteInput>,
        fixed_ports: bool,
    ) -> Result<(Self, Vec<DiscoveryRecord>)> {
        let (mrp, companion, airplay) = if fixed_ports {
            (
                TcpListener::bind((ip, TAILNET_PORTS[0])).await?,
                TcpListener::bind((ip, TAILNET_PORTS[1])).await?,
                TcpListener::bind((ip, TAILNET_PORTS[2])).await?,
            )
        } else {
            // Keep the dedicated Tailscale ports available when listening on all interfaces.
            (
                bind(ip, 49052).await?,
                bind(ip, 49053).await?,
                bind(ip, 49054).await?,
            )
        };
        let ports = [
            mrp.local_addr()?.port(),
            companion.local_addr()?.port(),
            airplay.local_addr()?.port(),
        ];
        let records = discovery_records(&name, &pairing, ports, COMPANION_FLAGS);
        let name: Arc<str> = name.into();
        let listeners = vec![
            tokio::spawn(discovery_endpoint(
                mrp,
                false,
                pairing.clone(),
                name.clone(),
            )),
            tokio::spawn(discovery_endpoint(
                airplay,
                true,
                pairing.clone(),
                name.clone(),
            )),
            tokio::spawn(companion_endpoint(
                companion,
                (!fixed_ports).then_some(ports[1]),
                name,
                pairing,
                mode,
                input,
            )),
        ];
        Ok((
            Self {
                mdns: None,
                listeners,
                ports,
            },
            records.into(),
        ))
    }

    pub async fn stop(mut self) {
        for listener in &self.listeners {
            listener.abort();
        }
        for listener in self.listeners.drain(..) {
            let _ = listener.await;
        }
        if let Some((mdns, services)) = self.mdns.take() {
            unregister(&mdns, services);
            if let Ok(done) = mdns.shutdown() {
                let _ = timeout(Duration::from_secs(2), done.recv_async()).await;
            }
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        for listener in &self.listeners {
            listener.abort();
        }
        if let Some((mdns, services)) = self.mdns.take() {
            unregister(&mdns, services);
            let _ = mdns.shutdown();
        }
    }
}

fn unregister(mdns: &ServiceDaemon, services: Vec<String>) {
    for service in services {
        let _ = mdns.unregister(&service);
    }
}

pub fn detect_local_ip() -> Result<Ipv4Addr> {
    // UDP connect selects an interface without sending a packet.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    if socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).is_ok() {
        if let IpAddr::V4(ip) = socket.local_addr()?.ip() {
            if is_lan_candidate(ip) {
                return Ok(ip);
            }
        }
    }
    if_addrs::get_if_addrs()?
        .into_iter()
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(ip) if is_lan_candidate(ip) => Some(ip),
            _ => None,
        })
        .min_by_key(|ip| (!ip.is_private(), ip.is_link_local()))
        .ok_or_else(|| Error::Protocol("No active local-network IPv4 address found.".into()))
}

fn is_lan_candidate(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    !ip.is_loopback() && !ip.is_unspecified() && (first != 100 || !(64..128).contains(&second))
}

async fn bind(ip: IpAddr, preferred: u16) -> io::Result<TcpListener> {
    let bind_port = |port| async move {
        if ip.is_ipv6() && ip.is_unspecified() {
            let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
            socket.set_only_v6(false)?;
            #[cfg(unix)]
            socket.set_reuse_address(true)?;
            socket.set_nonblocking(true)?;
            socket.bind(&SocketAddr::new(ip, port).into())?;
            socket.listen(128)?;
            TcpListener::from_std(socket.into())
        } else {
            TcpListener::bind((ip, port)).await
        }
    };
    match bind_port(preferred).await {
        Err(err) if err.kind() == io::ErrorKind::AddrInUse && preferred != 0 => bind_port(0).await,
        result => result,
    }
}

fn discovery_records(
    name: &str,
    identity: &PairingState,
    [media_port, companion_port, airplay_port]: [u16; 3],
    companion_flags: u32,
) -> [DiscoveryRecord; 3] {
    let mac = identity.mac.map(|byte| format!("{byte:02X}")).join(":");
    let unique = identity.identifier.replace('-', "");
    let mac_id = mac.replace(':', "");
    let alias = |label: &str, bytes| {
        let hash = Sha256::new()
            .chain_update(label)
            .chain_update(identity.identifier.as_bytes())
            .finalize();
        hex::encode_upper(&hash[..bytes])
    };
    let airplay_id = alias("airplay-identity:", 8);
    let rp_hn = alias("rpHN:", 6);
    let rp_ad = alias("rpAD:", 6);
    let rp_hi = alias("rpHI:", 6);
    let airplay_key = hex::encode(identity.signing_key.verifying_key().as_bytes());
    let companion_flags = format!("0x{companion_flags:X}");
    let mrp = [
        ("Name", name),
        ("UniqueIdentifier", unique.as_str()),
        ("SystemBuildVersion", "22K160"),
        ("LocalAirPlayReceiverPairingIdentity", airplay_id.as_str()),
        ("ModelName", "Apple TV"),
        ("AllowPairing", "YES"),
    ];
    let companion = [
        ("rpMac", "1"),
        ("rpHA", mac_id.as_str()),
        ("rpHN", rp_hn.as_str()),
        ("rpVr", SOURCE_VERSION),
        ("rpMd", DEVICE_MODEL),
        ("rpFl", companion_flags.as_str()),
        ("rpAD", rp_ad.as_str()),
        ("rpHI", rp_hi.as_str()),
        ("rpBA", mac.as_str()),
    ];
    let airplay = [
        ("deviceid", mac.as_str()),
        ("features", "0x5A7FFFF7,0x1E"),
        ("flags", "0x44"),
        ("model", DEVICE_MODEL),
        ("srcvers", SOURCE_VERSION),
        ("vv", "2"),
        ("pi", identity.identifier.as_str()),
        ("pk", airplay_key.as_str()),
        ("name", name),
    ];
    [
        ("_mediaremotetv._tcp", &mrp[..], media_port),
        ("_companion-link._tcp", &companion[..], companion_port),
        ("_airplay._tcp", &airplay[..], airplay_port),
    ]
    .map(|(service_type, txt, port)| DiscoveryRecord {
        service_type: service_type.to_owned(),
        port,
        txt: txt
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect(),
    })
}

fn mdns_error(error: mdns_sd::Error) -> Error {
    Error::Mdns(error.to_string())
}

async fn relay_endpoint(listener: TcpListener, destination: SocketAddr) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            (mut local, _) = accept(&listener), if clients.len() < MAX_CONNECTIONS => {
                clients.spawn(async move {
                    if let Ok(Ok(mut remote)) = timeout(Duration::from_secs(5), TcpStream::connect(destination)).await {
                        let _ = configure_tcp(&local);
                        let _ = configure_tcp(&remote);
                        let _ = tokio::io::copy_bidirectional(&mut local, &mut remote).await;
                    }
                });
            }
        }
    }
}

async fn discovery_endpoint(
    listener: TcpListener,
    airplay: bool,
    pairing: Arc<PairingState>,
    name: Arc<str>,
) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            (stream, _) = accept(&listener), if clients.len() < MAX_CONNECTIONS => {
                let pairing = pairing.clone();
                let name = name.clone();
                clients.spawn(async move {
                    respond_to_discovery(stream, airplay, &pairing, &name).await;
                });
            }
        }
    }
}

async fn respond_to_discovery(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    airplay: bool,
    pairing: &PairingState,
    name: &str,
) {
    let probes = if airplay {
        &pairing.diagnostics.airplay_probes
    } else {
        &pairing.diagnostics.media_probes
    };
    probes.fetch_add(1, Ordering::Relaxed);
    // Discovery exposes public metadata only. Input and pairing always require Companion.
    let _ = timeout(Duration::from_secs(3), async {
        if airplay {
            crate::discovery::airplay(stream, pairing, name).await
        } else {
            crate::discovery::media_remote(stream, pairing, name).await
        }
    })
    .await;
}

async fn companion_endpoint(
    listener: TcpListener,
    advertised_port: Option<u16>,
    name: Arc<str>,
    pairing: Arc<PairingState>,
    mode: TrackpadMode,
    input: Arc<dyn RemoteInput>,
) {
    let mut clients = JoinSet::new();
    let mut pending = PendingConnections::default();
    loop {
        tokio::select! {
            biased;
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            (stream, peer) = accept(&listener), if clients.len() <= MAX_CONNECTIONS => {
                let Some(displaced) = pending.admit(clients.len()) else { continue };
                let (name, pairing, input) = (name.clone(), pairing.clone(), input.clone());
                clients.spawn(async move {
                    let result = match configure_tcp(&stream) {
                        Ok(()) => run_session(stream.into_split(), Some(displaced), input, pairing, name, mode, Endpoint::Direct(advertised_port)).await,
                        Err(error) => Err(error.into()),
                    };
                    if let Err(error) = result {
                        debug!("Companion connection from {peer} ended: {error}");
                    }
                });
            }
        }
    }
}

/// Bound speculative opens on both TCP transports. Under pressure the oldest
/// socket that hasn't started pairing or verification yields to a new connection.
#[derive(Default)]
pub struct PendingConnections(VecDeque<oneshot::Sender<()>>);

impl PendingConnections {
    pub fn admit(&mut self, active: usize) -> Option<oneshot::Receiver<()>> {
        self.0.retain(|sender| !sender.is_closed());
        if active >= MAX_CONNECTIONS {
            while self.0.pop_front()?.send(()).is_err() {}
        }
        let (cancel, displaced) = oneshot::channel();
        self.0.push_back(cancel);
        Some(displaced)
    }
}

async fn accept(listener: &TcpListener) -> (TcpStream, SocketAddr) {
    loop {
        match listener.accept().await {
            Ok(connection) => return connection,
            Err(error) => {
                // An aborted connection or a transient system error can fail accept
                // even though the listener is still usable.
                debug!("TCP accept failed on {:?}: {error}", listener.local_addr());
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

fn configure_tcp(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    // Preserve idle connections and retire a dead route after three missed probes.
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(10))
        .with_interval(Duration::from_secs(2))
        .with_retries(3);
    if let Err(error) = SockRef::from(stream).set_tcp_keepalive(&keepalive) {
        debug!("TCP keepalive configuration failed: {error}");
    }
    Ok(())
}

async fn run_session(
    (reader, writer): (
        impl AsyncRead + Unpin,
        impl AsyncWrite + Send + Sync + Unpin + 'static,
    ),
    displaced: Option<oneshot::Receiver<()>>,
    input: Arc<dyn RemoteInput>,
    pairing: Arc<PairingState>,
    name: Arc<str>,
    mode: TrackpadMode,
    endpoint: Endpoint,
) -> Result<()> {
    let mut suspended = pairing.suspended.subscribe();
    if *suspended.borrow_and_update() {
        return Ok(());
    }
    let mut reader = BufReader::with_capacity(16 * 1024, reader);
    let (mut session, changes) =
        CompanionSession::new(writer, input, pairing, name, mode, endpoint);
    let result = tokio::select! {
        biased;
        // The desktop can close idle or active sockets before its network goes to sleep.
        _ = suspended.changed() => Ok(()),
        result = read_session(&mut reader, &mut session, displaced, changes) => result,
    };
    if let Err(error) = &result {
        session.report_disconnect(error);
    }
    result
}

// Waiting for the first byte is idle time. The frame budget starts there,
// even if TCP delivers the other three header bytes in a later segment.
async fn read_frame(
    reader: &mut (impl AsyncRead + Unpin),
    data: &mut Vec<u8>,
    idle_deadline: Instant,
    auth_deadline: Option<Instant>,
) -> Result<([u8; 4], Instant)> {
    let cap = |limit: Instant| auth_deadline.map_or(limit, |end| end.min(limit));
    let mut header = [0; 4];
    header[0] = timeout_at(cap(idle_deadline), reader.read_u8())
        .await
        .map_err(io::Error::from)??;
    let deadline = cap(Instant::now() + Duration::from_secs(5));
    timeout_at(deadline, async {
        reader.read_exact(&mut header[1..]).await?;
        let size = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        if size > MAX_FRAME_SIZE {
            return Err(Error::Protocol("Companion frame too large".into()));
        }
        data.resize(size, 0);
        reader.read_exact(data).await?;
        // Tokio polls a ready read first, even after a timeout. Check the
        // completed frame before dispatch if the task was busy elsewhere.
        if Instant::now() >= deadline {
            return Err(io::Error::from(io::ErrorKind::TimedOut).into());
        }
        Ok((header, deadline))
    })
    .await
    .map_err(io::Error::from)?
}

async fn read_session(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    session: &mut CompanionSession,
    mut displaced: Option<oneshot::Receiver<()>>,
    mut changes: tokio::sync::watch::Receiver<Role>,
) -> Result<()> {
    let auth_deadline = Instant::now() + PAIRING_WINDOW + Duration::from_secs(15);
    let mut media_poll = tokio::time::interval(Duration::from_secs(1));
    media_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut media_probes = JoinSet::new();
    let mut data = Vec::new();
    loop {
        let header_deadline = session
            .idle_limit()
            .map_or(auth_deadline, |limit| Instant::now() + limit);
        let auth_limit = (!session.is_verified()).then_some(auth_deadline);
        let (header, frame_deadline) = {
            // Keep handovers responsive during both header and body reads.
            let read = read_frame(reader, &mut data, header_deadline, auth_limit);
            tokio::pin!(read);
            loop {
                let touch_deadline = session.touch_deadline();
                let seek_deadline = session.seek_deadline();
                let focus_deadline = session.keyboard_deadline();
                tokio::select! {
                    biased;
                    _ = async { displaced.as_mut().unwrap().await }, if displaced.is_some() => {
                        return Ok(());
                    }
                    // Preserve a partial frame and the independent encryption
                    // counters when Remote moves to another verified socket.
                    _ = changes.changed() => {
                        let role = *changes.borrow_and_update();
                        match role {
                            Role::Parked => {
                                session.park();
                                media_probes = JoinSet::new();
                            }
                            Role::Retired => return Ok(()),
                            _ => {}
                        }
                    },
                    // A buffered move or lift takes precedence over a local hold timer.
                    result = &mut read => break result?,
                    _ = tokio::time::sleep_until(touch_deadline.unwrap_or(header_deadline)), if touch_deadline.is_some() => {
                        session.touch_timer();
                    }
                    _ = tokio::time::sleep_until(seek_deadline.unwrap_or(header_deadline)), if seek_deadline.is_some() => {
                        session.repeat_seek();
                    }
                    _ = tokio::time::sleep_until(focus_deadline.unwrap_or(header_deadline)), if focus_deadline.is_some() => {
                        session.queue_keyboard_probe();
                    }
                    focus = session.keyboard_probe_result(), if session.has_keyboard_probe() => {
                        timeout(Duration::from_secs(5), session.publish_keyboard_focus(focus))
                            .await
                            .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))??;
                    }
                    _ = media_poll.tick(), if session.watches_playback() && media_probes.is_empty() => {
                        // The browser's accessibility tree may be slow to answer.
                        session.queue_playback_probe(&mut media_probes);
                    }
                    Some(result) = media_probes.join_next(), if !media_probes.is_empty() => {
                        timeout(Duration::from_secs(5), session.update_playback(result.ok().flatten()))
                            .await
                            .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))??;
                    }
                }
            }
        };
        if let Some(mut cancel) = displaced.take_if(|_| {
            matches!(
                FrameType::from_u8(header[0]),
                Some(FrameType::PsStart | FrameType::PvStart)
            )
        }) {
            // Keepalives are still speculative. Resolve a race between
            // starting authentication and admitting a new connection.
            cancel.close();
            if cancel.try_recv().is_ok() {
                return Ok(());
            }
        }
        timeout_at(
            frame_deadline,
            session.handle_frame(header[0], &data, &header),
        )
        .await
        .map_err(io::Error::from)??;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opack::{self, Value};
    use crate::tlv::{self, tags};
    use std::collections::BTreeMap;
    use tokio::io::AsyncWriteExt;

    struct NoInput;

    impl RemoteInput for NoInput {
        fn button(&self, _: &str) {
            panic!("input must require verification");
        }

        fn move_pointer(&self, _: f64, _: f64) {
            panic!("input must require verification");
        }

        fn click(&self) {
            panic!("input must require verification");
        }
    }

    fn pairing_request() -> Vec<u8> {
        let request = opack::pack(&Value::dict(vec![Value::kv(
            "_pd",
            Value::Bytes(tlv::write(&[(tags::SEQ_NO, &[1])])),
        )]));
        let mut packet = vec![FrameType::PsStart as u8, 0, 0, request.len() as u8];
        packet.extend(request);
        packet
    }

    async fn pair_setup_reply(stream: &mut TcpStream) -> BTreeMap<u8, Vec<u8>> {
        stream.write_all(&pairing_request()).await.unwrap();
        timeout(Duration::from_secs(3), async {
            let mut header = [0; 4];
            stream.read_exact(&mut header).await.unwrap();
            assert_eq!(header[0], FrameType::PsNext as u8);
            let mut bytes =
                vec![0; u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize];
            stream.read_exact(&mut bytes).await.unwrap();
            let (reply, _) = opack::unpack(&bytes).unwrap();
            tlv::read(reply.get("_pd").and_then(Value::as_bytes).unwrap())
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_frame_arriving_just_before_idle_expiry_has_time_to_finish() {
        let start = Instant::now();
        let idle = start + Duration::from_millis(2);
        let frame = |auth| async move {
            let mut bytes = &[1, 0, 0, 0][..];
            read_frame(&mut bytes, &mut Vec::new(), idle, auth).await
        };
        let (_, deadline) = frame(None).await.unwrap();
        assert!(deadline >= start + Duration::from_secs(5));
        let cap = start + Duration::from_secs(1);
        assert_eq!(frame(Some(cap)).await.unwrap().1, cap);
        assert!(
            matches!(frame(Some(start)).await, Err(Error::Io(e)) if e.kind() == io::ErrorKind::TimedOut)
        );
    }

    #[tokio::test]
    async fn a_late_buffered_body_cannot_bypass_the_authentication_limit() {
        let (mut phone, mut reader) = tokio::io::duplex(8);
        phone.write_all(&[1, 0, 0, 1]).await.unwrap();
        let mut data = Vec::new();
        let limit = Instant::now() + Duration::from_millis(25);
        let frame = read_frame(&mut reader, &mut data, limit, Some(limit));
        tokio::pin!(frame);
        tokio::select! {
            biased;
            _ = &mut frame => panic!("frame should still need one byte"),
            _ = std::future::ready(()) => {}
        }
        // Another branch kept the connection busy until the body was late.
        tokio::time::sleep_until(limit).await;
        phone.write_u8(0).await.unwrap();
        assert!(matches!(frame.await, Err(Error::Io(e)) if e.kind() == io::ErrorKind::TimedOut));
    }

    #[tokio::test]
    async fn speculative_keepalives_yield_to_a_new_connection_but_pairing_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(PairingState::open(directory.path()).unwrap());
        state.enable_pairing();
        let mut pending = PendingConnections::default();
        // A one-frame pipe proves a full NoOp was consumed before admission.
        let (mut client, stream) = tokio::io::duplex(4);
        let task = tokio::spawn(run_session(
            tokio::io::split(stream),
            pending.admit(0),
            Arc::new(NoInput),
            state.clone(),
            "test".into(),
            TrackpadMode::Mouse,
            Endpoint::Direct(None),
        ));
        timeout(Duration::from_secs(3), async {
            client.write_all(&[1, 0, 0, 0, 1, 0, 0, 0]).await.unwrap();
            let ticket = pending
                .admit(MAX_CONNECTIONS)
                .expect("NoOp reserved a slot");
            task.await.unwrap().unwrap();

            let (mut client, stream) = tokio::io::duplex(4096);
            let task = tokio::spawn(run_session(
                tokio::io::split(stream),
                Some(ticket),
                Arc::new(NoInput),
                state,
                "test".into(),
                TrackpadMode::Mouse,
                Endpoint::Direct(None),
            ));
            client.write_all(&pairing_request()).await.unwrap();
            assert_eq!(client.read_u8().await.unwrap(), FrameType::PsNext as u8);
            assert!(pending.admit(MAX_CONNECTIONS).is_none());
            drop(client);
            let _ = task.await.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sleep_closes_existing_sessions_and_the_same_listener_accepts_after_wake() {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(PairingState::open(directory.path()).unwrap());
        let (receiver, _) = Receiver::listen(
            "myRemote test".to_owned(),
            Ipv4Addr::LOCALHOST.into(),
            state.clone(),
            TrackpadMode::Mouse,
            Arc::new(NoInput),
        )
        .await
        .unwrap();
        let address = (Ipv4Addr::LOCALHOST, receiver.ports[1]);
        let pin = state.enable_pairing();
        let mut existing = TcpStream::connect(address).await.unwrap();
        assert!(pair_setup_reply(&mut existing)
            .await
            .contains_key(&tags::SALT));

        assert!(state
            .connection_report()
            .contains("Socket opened · direct listener"));
        state.set_companion_suspended(true);
        let mut during_sleep = TcpStream::connect(address).await.unwrap();
        for stream in [&mut existing, &mut during_sleep] {
            assert_eq!(
                timeout(Duration::from_secs(3), stream.read(&mut [0]))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        }

        state.set_companion_suspended(false);
        assert_eq!(state.pairing_code(), Some(pin));
        let mut after_wake = TcpStream::connect(address).await.unwrap();
        assert!(pair_setup_reply(&mut after_wake)
            .await
            .contains_key(&tags::SALT));

        receiver.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dual_stack_listener_reuses_its_port_after_closing_a_connection() {
        use std::net::Ipv6Addr;

        let wildcard = Ipv6Addr::UNSPECIFIED.into();
        let listener = bind(wildcard, 0).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut phone = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        server.shutdown().await.unwrap();
        assert_eq!(phone.read(&mut [0]).await.unwrap(), 0);
        phone.shutdown().await.unwrap();
        assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
        drop(server);
        drop(listener);

        let restarted = bind(wildcard, port).await.unwrap();
        assert_eq!(restarted.local_addr().unwrap().port(), port);
    }

    #[tokio::test]
    async fn first_pairing_connection_shows_a_local_code_only_with_the_menu_enabled() {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(PairingState::open(directory.path()).unwrap());
        let (receiver, _) = Receiver::listen(
            "myRemote test".to_owned(),
            Ipv4Addr::LOCALHOST.into(),
            state.clone(),
            TrackpadMode::Mouse,
            Arc::new(NoInput),
        )
        .await
        .unwrap();

        for menu_enabled in [false, true] {
            if menu_enabled {
                state.enable_pairing_on_request();
            }
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, receiver.ports[1]))
                .await
                .unwrap();
            let reply = pair_setup_reply(&mut stream).await;
            assert_eq!(reply[&tags::SEQ_NO], [2]);
            if menu_enabled {
                assert!(reply.contains_key(&tags::SALT));
                assert!(reply.contains_key(&tags::PUBLIC_KEY));
                assert!(!reply.contains_key(&tags::ERROR));
                let pin = state.take_requested_code().unwrap();
                assert!((1000..=9999).contains(&pin));
                assert_eq!(state.take_requested_code(), None);
                assert_eq!(state.enable_pairing(), pin);
            } else {
                assert_eq!(reply[&tags::ERROR], [6]);
                assert_eq!(state.take_requested_code(), None);
            }
        }

        receiver.stop().await;
    }
}
