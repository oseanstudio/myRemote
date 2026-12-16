use std::ffi::{c_char, c_void, CString};
use std::io;
use std::net::Ipv4Addr;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU16, Ordering};
use std::sync::{mpsc, Arc, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use myremote::DiscoveryRecord;

// dns_sd.h: include peer-to-peer and AWDL on the default interface set.
const INCLUDE_PEERS: u32 = 0x20000 | 0x100000;
type PeerRoute = (DiscoveryRecord, Weak<AtomicU16>);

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
    stop: Arc<AtomicBool>,
    retry: RetryDiscovery,
    routes: mpsc::Sender<Vec<PeerRoute>>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Clone, Default)]
pub struct RetryDiscovery(Arc<AtomicBool>);

impl RetryDiscovery {
    pub fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Bonjour {
    pub fn start(
        name: &str,
        ip: Option<Ipv4Addr>,
        records: Vec<DiscoveryRecord>,
        expect_routes: bool,
    ) -> io::Result<Self> {
        let interface = interface_index(ip)?;
        let name = CString::new(name)?;
        let state: Arc<[AtomicI32]> = (0..records.len())
            .map(|_| AtomicI32::new(PENDING))
            .collect();
        let stop = Arc::new(AtomicBool::new(false));
        let retry = RetryDiscovery::default();
        let worker_state = state.clone();
        let worker_stop = stop.clone();
        let worker_retry = retry.clone();
        let (routes, updates) = mpsc::channel();
        if !expect_routes {
            // A LAN-only receiver can advertise immediately.
            let _ = routes.send(Vec::new());
        }
        let thread = thread::Builder::new()
            .name("myremote-bonjour".into())
            .spawn(move || {
                process(
                    interface,
                    &name,
                    &records,
                    &worker_state,
                    &worker_stop,
                    &worker_retry,
                    updates,
                );
            })?;
        Ok(Self {
            state,
            stop,
            retry,
            routes,
            thread: Some(thread),
        })
    }

    // Only the current transport gets a Bonjour advertisement. The regular
    // listener stays bound for cached LAN addresses and immediate fallback.
    pub fn set_peer_routes(&self, routes: Vec<PeerRoute>) {
        let _ = self.routes.send(routes);
    }

    pub fn retry_handle(&self) -> RetryDiscovery {
        self.retry.clone()
    }

    pub fn status(&self) -> Status {
        let codes: Vec<_> = self
            .state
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
        self.stop.store(true, Ordering::Relaxed);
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
    record: &'a DiscoveryRecord,
    peer: Option<PeerRoute>,
    peer_port: u16,
    status: &'a AtomicI32,
    registration: Option<Registration>,
    // The callback address must stay stable until the registration is deallocated.
    reply: Box<AtomicI32>,
    reply_due: Instant,
    retry_at: Instant,
    retry_delay: Duration,
}

impl Service<'_> {
    fn refresh_route(&mut self, now: Instant) {
        let port = self
            .peer
            .as_ref()
            .and_then(|(_, port)| port.upgrade())
            .map_or(0, |port| port.load(Ordering::Acquire));
        if port == self.peer_port {
            return;
        }
        self.peer_port = port;
        self.registration = None;
        self.status.store(PENDING, Ordering::Relaxed);
        self.retry_at = now;
        self.retry_delay = RETRY_MIN;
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

fn initial_routes(updates: &mpsc::Receiver<Vec<PeerRoute>>, stop: &AtomicBool) -> Vec<PeerRoute> {
    let budget = Duration::from_millis(250);
    let deadline = Instant::now() + budget;
    let routes = updates.recv_timeout(budget).unwrap_or_default();
    while Instant::now() < deadline
        && !stop.load(Ordering::Relaxed)
        && routes.iter().any(|(_, port)| {
            port.upgrade()
                .is_some_and(|value| value.load(Ordering::Acquire) == 0)
        })
    {
        thread::sleep(Duration::from_millis(2));
    }
    routes
}

fn process(
    interface: u32,
    name: &CString,
    records: &[DiscoveryRecord],
    state: &[AtomicI32],
    stop: &AtomicBool,
    retry: &RetryDiscovery,
    updates: mpsc::Receiver<Vec<PeerRoute>>,
) {
    let mut services: Vec<_> = records
        .iter()
        .zip(state)
        .map(|(record, status)| Service {
            record,
            peer: None,
            peer_port: 0,
            status,
            registration: None,
            reply: Box::new(AtomicI32::new(PENDING)),
            reply_due: Instant::now(),
            retry_at: Instant::now(),
            retry_delay: RETRY_MIN,
        })
        .collect();
    // Resolve the first route before DNSServiceRegister. Publishing LAN first
    // lets a fast resolver cache that port during Nearby startup. Wait only
    // on the worker thread and keep LAN available if peer startup stalls.
    let mut initial = Some(initial_routes(&updates, stop));
    let mut sockets = Vec::with_capacity(services.len());
    while !stop.load(Ordering::Relaxed) {
        sockets.clear();
        let retry_requested = retry.0.swap(false, Ordering::Relaxed);
        let now = Instant::now();
        if let Some(routes) = initial.take().into_iter().chain(updates.try_iter()).last() {
            for service in &mut services {
                service.peer = routes
                    .iter()
                    .find(|(record, _)| record.service_type == service.record.service_type)
                    .cloned();
            }
        }
        for service in &mut services {
            service.refresh_route(now);
            if retry_requested {
                service.retry_now(now);
            }
            service.expire_pending(now);
            if service.registration.is_none()
                && service.status.load(Ordering::Relaxed) != BAD_PARAM
                && now >= service.retry_at
            {
                service.reply.store(PENDING, Ordering::Relaxed);
                let (record, flags) = match &mut service.peer {
                    Some((peer, _)) if service.peer_port != 0 => {
                        peer.port = service.peer_port;
                        (&*peer, INCLUDE_PEERS)
                    }
                    _ => (service.record, 0),
                };
                match register(interface, flags, name, record, &service.reply) {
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

        // The registration callbacks run synchronously on this thread while we own the refs.
        let ready = unsafe { libc::poll(sockets.as_mut_ptr(), sockets.len() as libc::nfds_t, 125) };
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
    fn bonjour_falls_back_to_lan_until_the_peer_listener_is_ready_again() {
        let record = DiscoveryRecord {
            service_type: "_companion-link._tcp".into(),
            port: 49053,
            txt: vec![],
        };
        let port = Arc::new(AtomicU16::new(49056));
        let status = AtomicI32::new(0);
        let now = Instant::now();
        let mut service = Service {
            record: &record,
            peer: Some((record.clone(), Arc::downgrade(&port))),
            peer_port: 0,
            status: &status,
            registration: None,
            reply: Box::new(AtomicI32::new(PENDING)),
            reply_due: now,
            retry_at: now + RETRY_MAX,
            retry_delay: RETRY_MAX,
        };
        for value in [49056, 0, 49056] {
            port.store(value, Ordering::Release);
            service.refresh_route(now);
            assert_eq!(service.peer_port, value);
            assert_eq!(service.retry_at, now);
            assert_eq!(status.load(Ordering::Relaxed), PENDING);
        }
        drop(port);
        service.refresh_route(now);
        assert_eq!(service.peer_port, 0);
    }
}
