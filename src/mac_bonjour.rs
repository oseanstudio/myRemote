use std::ffi::{c_char, c_void, CString};
use std::io::{self, Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, Ordering};
use std::sync::{mpsc, Arc, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use myremote::DiscoveryRecord;

// A conflicting peer record must never create another picker name.
const NO_AUTO_RENAME: u32 = 0x8;
type PeerRoute = (DiscoveryRecord, Weak<PeerPort>);

const PENDING: i32 = i32::MAX;
const BAD_PARAM: i32 = -65540;
const POLICY_DENIED: i32 = -65570;
const SERVICE_UNAVAILABLE: i32 = -65563;
const DEFUNCT_CONNECTION: i32 = -65569;
const RETRY_MIN: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
const PERMISSION_RETRY: Duration = Duration::from_secs(15);
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(10);
type ServiceRef = *mut c_void;
type RegisterCallback = unsafe extern "C" fn(
    ServiceRef,
    u32,
    i32,
    *const c_char,
    *const c_char,
    *const c_char,
    *mut c_void,
);

// macOS exports DNS-SD through libSystem. The separate dns_sd library is not in the SDK.
#[link(name = "System")]
unsafe extern "C" {
    fn DNSServiceRegister(
        reference: *mut ServiceRef,
        flags: u32,
        interface: u32,
        name: *const c_char,
        service_type: *const c_char,
        domain: *const c_char,
        host: *const c_char,
        port: u16,
        txt_length: u16,
        txt: *const c_void,
        callback: Option<RegisterCallback>,
        context: *mut c_void,
    ) -> i32;
    fn DNSServiceRefSockFD(reference: ServiceRef) -> libc::c_int;
    fn DNSServiceProcessResult(reference: ServiceRef) -> i32;
    fn DNSServiceRefDeallocate(reference: ServiceRef);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Starting,
    Reconnecting,
    Ready,
    LocalNetworkPermission,
    Failed,
}

pub struct Bonjour {
    state: Arc<[AtomicI32]>,
    lan_count: usize,
    nearby_enabled: AtomicBool,
    retry: RetryDiscovery,
    routes: mpsc::Sender<Vec<PeerRoute>>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
pub struct PeerPort {
    value: AtomicU16,
    changed: OnceLock<RetryDiscovery>,
}

impl PeerPort {
    pub fn get(&self) -> u16 {
        self.value.load(Ordering::Acquire)
    }

    pub fn set(&self, port: u16) {
        if self.value.swap(port, Ordering::Release) != port {
            if let Some(signal) = self.changed.get() {
                signal.wake();
            }
        }
    }
}

struct Signals {
    stop: AtomicBool,
    retry: AtomicBool,
    writer: UnixStream,
}

#[derive(Clone)]
pub struct RetryDiscovery(Arc<Signals>);

impl RetryDiscovery {
    fn new() -> io::Result<(Self, UnixStream)> {
        let (writer, reader) = UnixStream::pair()?;
        writer.set_nonblocking(true)?;
        reader.set_nonblocking(true)?;
        let signals = Signals {
            stop: AtomicBool::new(false),
            retry: AtomicBool::new(false),
            writer,
        };
        Ok((Self(Arc::new(signals)), reader))
    }

    pub fn request(&self) {
        self.0.retry.store(true, Ordering::Release);
        self.wake();
    }

    fn wake(&self) {
        // The flags, route channel and listener ports carry the state. A full
        // nonblocking pipe already guarantees that poll will wake up.
        let _ = (&self.0.writer).write_all(&[1]);
    }
}

impl Bonjour {
    pub fn start(
        name: &str,
        ip: Option<Ipv4Addr>,
        records: Vec<DiscoveryRecord>,
        allow_nearby: bool,
    ) -> io::Result<Self> {
        let interface = interface_index(ip)?;
        let name = CString::new(name)?;
        let lan_count = records.len();
        let count = if allow_nearby {
            2 * lan_count
        } else {
            lan_count
        };
        let state: Arc<[AtomicI32]> = (0..count).map(|_| AtomicI32::new(PENDING)).collect();
        let (retry, reader) = RetryDiscovery::new()?;
        let worker_state = state.clone();
        let signals = retry.0.clone();
        let (routes, updates) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("myremote-bonjour".into())
            .spawn(move || {
                process(
                    interface,
                    &name,
                    &records,
                    &worker_state,
                    &signals,
                    reader,
                    updates,
                );
            })?;
        Ok(Self {
            state,
            lan_count,
            nearby_enabled: AtomicBool::new(false),
            retry,
            routes,
            thread: Some(thread),
        })
    }

    // Nearby listeners can start, fail and recover without touching LAN records.
    pub fn set_peer_routes(&self, routes: Vec<PeerRoute>) {
        self.nearby_enabled
            .store(!routes.is_empty(), Ordering::Relaxed);
        // Subscribe before sending. Earlier port changes are already visible
        // when the worker reads the routes, later changes wake it directly.
        for (_, port) in &routes {
            if let Some(port) = port.upgrade() {
                port.changed.get_or_init(|| self.retry.clone());
            }
        }
        let _ = self.routes.send(routes);
        self.retry.wake();
    }

    pub fn retry_handle(&self) -> RetryDiscovery {
        self.retry.clone()
    }

    pub fn status(&self) -> Status {
        Self::registration_status(&self.state[..self.lan_count])
    }

    pub fn nearby_status(&self) -> Option<Status> {
        self.nearby_enabled
            .load(Ordering::Relaxed)
            .then(|| Self::registration_status(&self.state[self.lan_count..]))
    }

    fn registration_status(state: &[AtomicI32]) -> Status {
        let codes: Vec<_> = state
            .iter()
            .map(|code| code.load(Ordering::Relaxed))
            .collect();
        if codes.contains(&POLICY_DENIED) {
            Status::LocalNetworkPermission
        } else if codes.iter().any(|&code| daemon_disconnected(code)) {
            Status::Reconnecting
        } else if codes.iter().any(|&code| code != PENDING && code != 0) {
            Status::Failed
        } else if codes.contains(&PENDING) {
            Status::Starting
        } else {
            Status::Ready
        }
    }
}

impl Drop for Bonjour {
    fn drop(&mut self) {
        self.retry.0.stop.store(true, Ordering::Release);
        self.retry.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn interface_index(ip: Option<Ipv4Addr>) -> io::Result<u32> {
    let Some(ip) = ip else { return Ok(0) };
    if ip.is_loopback() {
        return Ok(u32::MAX); // kDNSServiceInterfaceIndexLocalOnly
    }
    let interface = if_addrs::get_if_addrs()?
        .into_iter()
        .find(|address| address.ip() == ip)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "The selected address is no longer available.",
            )
        })?;
    let name = CString::new(interface.name)?;
    let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if index == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(index)
    }
}

struct Registration(ServiceRef);

impl Drop for Registration {
    fn drop(&mut self) {
        unsafe { DNSServiceRefDeallocate(self.0) };
    }
}

struct Service<'a> {
    record: DiscoveryRecord,
    interface: u32,
    peer_port: Option<Weak<PeerPort>>,
    status: &'a AtomicI32,
    registration: Option<Registration>,
    // The callback address must stay stable until the registration is deallocated.
    reply: Box<AtomicI32>,
    reply_due: Instant,
    retry_at: Instant,
    retry_delay: Duration,
}

impl<'a> Service<'a> {
    fn new(record: DiscoveryRecord, interface: u32, status: &'a AtomicI32) -> Self {
        let now = Instant::now();
        Self {
            record,
            interface,
            peer_port: None,
            status,
            registration: None,
            reply: Box::new(AtomicI32::new(PENDING)),
            reply_due: now,
            retry_at: now,
            retry_delay: RETRY_MIN,
        }
    }

    fn refresh_peer(&mut self, interface: u32, now: Instant) {
        let Some(source) = &self.peer_port else {
            return;
        };
        let port = source.upgrade().map_or(0, |port| port.get());
        if (interface, port) == (self.interface, self.record.port) {
            return;
        }
        self.interface = interface;
        self.record.port = port;
        self.registration = None;
        self.status.store(PENDING, Ordering::Relaxed);
        self.retry_at = now;
        self.retry_delay = RETRY_MIN;
    }

    fn route_available(&self) -> bool {
        // Index zero means "all regular interfaces", never use it for a missing peer.
        self.peer_port.is_none() || (self.interface != 0 && self.record.port != 0)
    }

    fn deadline(&self) -> Option<Instant> {
        if self.registration.is_some() {
            return (self.reply.load(Ordering::Relaxed) == PENDING).then_some(self.reply_due);
        }
        (self.route_available() && self.status.load(Ordering::Relaxed) != BAD_PARAM)
            .then_some(self.retry_at)
    }

    fn retry_now(&mut self, now: Instant) {
        if matches!(self.status.load(Ordering::Relaxed), 0 | BAD_PARAM) {
            return;
        }
        self.registration = None;
        self.retry_at = now;
        self.retry_delay = RETRY_MIN;
    }

    fn expire_pending(&mut self, now: Instant) {
        if self.registration.is_some()
            && self.reply.load(Ordering::Relaxed) == PENDING
            && now >= self.reply_due
        {
            tracing::debug!(
                "No Bonjour registration reply for {}",
                self.record.service_type
            );
            let status = self.status.load(Ordering::Relaxed);
            self.failed(if status == POLICY_DENIED {
                POLICY_DENIED
            } else {
                SERVICE_UNAVAILABLE
            });
        }
    }

    fn failed(&mut self, code: i32) {
        self.status.store(code, Ordering::Relaxed);
        self.registration = None;
        let delay = if code == POLICY_DENIED {
            // Keep the status visible and recover when Local Network access is granted.
            PERMISSION_RETRY
        } else {
            let delay = self.retry_delay;
            self.retry_delay = (delay * 2).min(RETRY_MAX);
            delay
        };
        self.retry_at = Instant::now() + delay;
    }
}

fn set_peers<'a>(
    services: &mut Vec<Service<'a>>,
    lan_count: usize,
    peer_state: &'a [AtomicI32],
    routes: Vec<PeerRoute>,
) {
    services.truncate(lan_count + routes.len());
    for status in peer_state.iter().skip(routes.len()) {
        status.store(PENDING, Ordering::Relaxed);
    }
    for (i, ((record, port), status)) in routes.into_iter().zip(peer_state).enumerate() {
        let index = lan_count + i;
        if let Some(service) = services.get_mut(index) {
            if service.record.service_type == record.service_type
                && service.record.txt == record.txt
            {
                // A replacement listener can reuse its predecessor's port.
                // Always follow the new source. refresh_peer handles moves.
                service.peer_port = Some(port);
                continue;
            }
        }
        status.store(PENDING, Ordering::Relaxed);
        let mut service = Service::new(record, 0, status);
        service.peer_port = Some(port);
        if let Some(current) = services.get_mut(index) {
            *current = service;
        } else {
            services.push(service);
        }
    }
}

fn poll_timeout(deadline: Option<Instant>, now: Instant) -> i32 {
    deadline.map_or(-1, |at| {
        let ns = at.saturating_duration_since(now).as_nanos();
        ns.div_ceil(1_000_000).min(i32::MAX as u128) as i32
    })
}

fn process(
    interface: u32,
    name: &CString,
    records: &[DiscoveryRecord],
    state: &[AtomicI32],
    signals: &Signals,
    mut reader: UnixStream,
    updates: mpsc::Receiver<Vec<PeerRoute>>,
) {
    // Register immediately with the system's normal LAN hostname and ports.
    // Including AWDL on these records would also publish the peer hostname,
    // port and connect flag on Wi-Fi, even for phones on the same LAN.
    let (lan_state, peer_state) = state.split_at(records.len());
    let mut services: Vec<_> = records
        .iter()
        .cloned()
        .zip(lan_state)
        .map(|(record, status)| Service::new(record, interface, status))
        .collect();
    let mut sockets = Vec::with_capacity(state.len() + 1);
    let mut peer_interface = 0;
    let mut check_interface = Instant::now();
    while !signals.stop.load(Ordering::Acquire) {
        sockets.clear();
        let retry_requested = signals.retry.swap(false, Ordering::AcqRel);
        let now = Instant::now();
        if let Some(routes) = updates.try_iter().last() {
            set_peers(&mut services, records.len(), peer_state, routes);
            check_interface = now;
        }
        let has_peer = services.len() > records.len();
        if has_peer && (retry_requested || now >= check_interface) {
            peer_interface = unsafe { libc::if_nametoindex(c"awdl0".as_ptr()) };
            check_interface = now + Duration::from_secs(2);
        }
        for service in &mut services {
            service.refresh_peer(peer_interface, now);
            if retry_requested {
                service.retry_now(now);
            }
            service.expire_pending(now);
            if service.registration.is_none()
                && service.deadline().is_some_and(|deadline| now >= deadline)
            {
                service.reply.store(PENDING, Ordering::Relaxed);
                let flags = if service.peer_port.is_some() {
                    NO_AUTO_RENAME
                } else {
                    0
                };
                match register(
                    service.interface,
                    flags,
                    name,
                    &service.record,
                    &service.reply,
                ) {
                    Ok(registration) => {
                        service.registration = Some(registration);
                        service.reply_due = Instant::now() + REGISTRATION_TIMEOUT;
                    }
                    Err(code) => {
                        tracing::debug!(
                            "Bonjour rejected {} with error {code}",
                            service.record.service_type
                        );
                        service.failed(code);
                    }
                }
            }
            let fd = service
                .registration
                .as_ref()
                .map_or(-1, |registration| unsafe {
                    DNSServiceRefSockFD(registration.0)
                });
            if fd < 0 && service.registration.is_some() {
                service.failed(SERVICE_UNAVAILABLE);
            }
            sockets.push(libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        // Healthy LAN registrations have no timer. Nearby still checks for
        // replacement of awdl0 even if the native listeners stay ready.
        let deadline = services
            .iter()
            .filter_map(Service::deadline)
            .chain(has_peer.then_some(check_interface))
            .min();
        sockets.push(libc::pollfd {
            fd: reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        let wait = poll_timeout(deadline, Instant::now());
        let ready =
            unsafe { libc::poll(sockets.as_mut_ptr(), sockets.len() as libc::nfds_t, wait) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            for service in &mut services {
                if service.registration.is_some() {
                    service.failed(SERVICE_UNAVAILABLE);
                }
            }
            continue;
        }
        if sockets[services.len()].revents & libc::POLLIN != 0 {
            let _ = reader.read(&mut [0; 256]);
            check_interface = Instant::now();
        }
        // The registration callbacks run synchronously on this thread while we own the refs.
        for (socket, service) in sockets.iter().zip(&mut services) {
            let Some(registration) = &service.registration else {
                continue;
            };
            let error = if socket.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                SERVICE_UNAVAILABLE
            } else if socket.revents & libc::POLLIN != 0 {
                unsafe { DNSServiceProcessResult(registration.0) }
            } else {
                continue;
            };
            if error != 0 {
                service.failed(error);
            } else {
                match service.reply.load(Ordering::Relaxed) {
                    0 => {
                        service.status.store(0, Ordering::Relaxed);
                        service.retry_delay = RETRY_MIN;
                    }
                    PENDING => {}
                    code => service.failed(code),
                }
            }
        }
    }
}

fn daemon_disconnected(code: i32) -> bool {
    matches!(code, SERVICE_UNAVAILABLE | DEFUNCT_CONNECTION)
}

fn register(
    interface: u32,
    flags: u32,
    name: &CString,
    record: &DiscoveryRecord,
    reply: &AtomicI32,
) -> Result<Registration, i32> {
    let service_type = CString::new(record.service_type.as_str()).map_err(|_| BAD_PARAM)?;
    let txt = txt_record(&record.txt).map_err(|_| BAD_PARAM)?;
    let mut reference = null_mut();
    // Local domain, system hostname, network byte order for the service port.
    // The service owns reply and keeps it alive until after DNSServiceRefDeallocate.
    let code = unsafe {
        DNSServiceRegister(
            &mut reference,
            flags,
            interface,
            name.as_ptr(),
            service_type.as_ptr(),
            c"local.".as_ptr(),
            null(),
            record.port.to_be(),
            u16::try_from(txt.len()).map_err(|_| BAD_PARAM)?,
            txt.as_ptr().cast(),
            Some(registered),
            (reply as *const AtomicI32).cast_mut().cast(),
        )
    };
    if code == 0 {
        Ok(Registration(reference))
    } else {
        Err(code)
    }
}

pub fn txt_record(entries: &[(String, String)]) -> io::Result<Vec<u8>> {
    let mut txt = Vec::new();
    for (key, value) in entries {
        let len = u8::try_from(key.len() + 1 + value.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "Bonjour TXT entry is too long")
        })?;
        txt.push(len);
        txt.extend_from_slice(key.as_bytes());
        txt.push(b'=');
        txt.extend_from_slice(value.as_bytes());
    }
    Ok(txt)
}

unsafe extern "C" fn registered(
    _reference: ServiceRef,
    _flags: u32,
    code: i32,
    _name: *const c_char,
    _service_type: *const c_char,
    _domain: *const c_char,
    context: *mut c_void,
) {
    // DNSServiceProcessResult invokes this with the AtomicI32 passed during registration.
    unsafe { &*context.cast::<AtomicI32>() }.store(code, Ordering::Relaxed);
    if code != 0 {
        tracing::debug!("Bonjour callback returned error {code}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_repair_keeps_other_services_ready_and_tracks_replacement_ports() {
        let record = DiscoveryRecord {
            service_type: "_companion-link._tcp".into(),
            port: 0,
            txt: vec![],
        };
        let lan = AtomicI32::new(0);
        let status = [AtomicI32::new(PENDING), AtomicI32::new(PENDING)];
        let mut services = vec![Service::new(record.clone(), 0, &lan)];
        let route = |port: &Arc<PeerPort>| vec![(record.clone(), Arc::downgrade(port))];
        let now = Instant::now();
        let old = Arc::new(PeerPort::default());
        old.set(49056);
        set_peers(&mut services, 1, &status, route(&old));
        services[1].refresh_peer(16, now);
        status[0].store(0, Ordering::Relaxed);

        // An unrelated AirPlay listener failed. Companion is still live.
        set_peers(&mut services, 1, &status, route(&old));
        assert_eq!(status[0].load(Ordering::Relaxed), 0);
        let replacement = Arc::new(PeerPort::default());
        replacement.set(49056);
        set_peers(&mut services, 1, &status, route(&replacement));
        drop(old);
        services[1].refresh_peer(16, now);
        assert_eq!(status[0].load(Ordering::Relaxed), 0);
        assert_eq!(services[1].record.port, 49056);
        replacement.set(49060);
        services[1].refresh_peer(16, now);
        assert_eq!(status[0].load(Ordering::Relaxed), PENDING);
        assert_eq!(services[1].record.port, 49060);

        status[0].store(0, Ordering::Relaxed);
        let mut changed = route(&replacement);
        changed.extend(route(&replacement));
        changed[1].0.service_type = "_airplay._tcp".into();
        set_peers(&mut services, 1, &status, changed.clone());
        status[1].store(0, Ordering::Relaxed);
        changed[0].0.txt.push(("rpFl".into(), "changed".into()));
        set_peers(&mut services, 1, &status, changed);
        assert_eq!(status[1].load(Ordering::Relaxed), 0);
        assert_eq!(status[0].load(Ordering::Relaxed), PENDING);
        status[0].store(0, Ordering::Relaxed);
        set_peers(&mut services, 1, &status, vec![]);
        assert_eq!(status[0].load(Ordering::Relaxed), PENDING);
        assert_eq!(services.len(), 1);
        assert_eq!(lan.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn idle_poll_waits_for_a_listener_change_or_explicit_retry() {
        let now = Instant::now();
        assert_eq!(poll_timeout(None, now), -1);
        assert_eq!(poll_timeout(Some(now), now), 0);
        assert_eq!(poll_timeout(Some(now + Duration::from_nanos(1)), now), 1);
        assert_eq!(poll_timeout(Some(now + RETRY_MIN), now), 250);
        assert_eq!(poll_timeout(Some(now + PERMISSION_RETRY), now), 15_000);
        let (signal, mut reader) = RetryDiscovery::new().unwrap();
        let port = PeerPort::default();
        port.set(49056);
        port.changed.get_or_init(|| signal.clone());
        assert_eq!(port.get(), 49056);
        port.set(49056);
        assert_eq!(
            reader.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        port.set(0);
        reader.read_exact(&mut [0]).unwrap();
        port.set(49057);
        reader.read_exact(&mut [0]).unwrap();
        assert!(!signal.0.retry.load(Ordering::Acquire));
        signal.request();
        reader.read_exact(&mut [0]).unwrap();
        assert!(signal.0.retry.load(Ordering::Acquire));
    }

    #[test]
    fn retry_and_shutdown_interrupt_the_worker_without_a_timer() {
        // No registrations or interfaces to refresh, so only the wake socket
        // can release the blocking poll. Bound the join if signaling regresses.
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let bonjour = Bonjour::start("test", Some(Ipv4Addr::LOCALHOST), vec![], false).unwrap();
            let retry = bonjour.retry_handle();
            for _ in 0..3 {
                retry.request();
                while retry.0.retry.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            drop(bonjour);
            done.send(()).unwrap();
        });
        finished.recv_timeout(Duration::from_secs(3)).unwrap();
    }

    #[test]
    fn nearby_never_replaces_lan_even_when_awdl_or_its_listener_restarts() {
        let record = DiscoveryRecord {
            service_type: "_companion-link._tcp".into(),
            port: 49053,
            txt: vec![],
        };
        let port = Arc::new(PeerPort::default());
        let lan_status = AtomicI32::new(0);
        let peer_status = AtomicI32::new(PENDING);
        let mut lan = Service::new(record.clone(), 0, &lan_status);
        let mut peer = Service::new(record, 0, &peer_status);
        peer.peer_port = Some(Arc::downgrade(&port));
        let now = Instant::now();
        for (index, value) in [
            (0, 49056),
            (16, 49056),
            (16, 0),
            (16, 49056),
            (0, 49056),
            (18, 49056),
        ] {
            port.set(value);
            lan.refresh_peer(index, now);
            peer.refresh_peer(index, now);
            assert!(lan.route_available());
            assert_eq!((lan.interface, lan.record.port), (0, 49053));
            assert_eq!(lan_status.load(Ordering::Relaxed), 0);
            assert_eq!(peer.route_available(), index != 0 && value != 0);
            assert_eq!(peer.deadline(), peer.route_available().then_some(now));
            assert_eq!((peer.interface, peer.record.port), (index, value));
            assert_eq!(peer.retry_at, now);
        }
        drop(port);
        peer.refresh_peer(18, now);
        assert!(!peer.route_available());
    }
}
