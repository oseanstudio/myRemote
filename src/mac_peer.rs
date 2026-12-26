//! Opt-in peer-to-peer transport using macOS Network.framework.
pub mod diagnostics;

use std::ffi::{c_char, c_void, CString};
use std::io;
use std::ptr::{null, NonNull};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::{Block, RcBlock};
use dispatch2::{DispatchData, DispatchQueue, DispatchRetained};
use myremote::{
    DiscoveryRecord, PeerTarget, PendingConnections, MAX_CONNECTIONS, PEER_AIRPLAY_SERVICE,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};

use crate::mac_bonjour::PeerPort;

type Raw = *mut c_void;
type Configure = Block<dyn Fn(Raw)>;
type ListenerState = Block<dyn Fn(u32, Raw)>;
type NewConnection = Block<dyn Fn(Raw)>;
type Receive = Block<dyn Fn(Raw, Raw, u8, Raw)>;
type SendCompletion = Block<dyn Fn(Raw)>;

const LISTENER_READY: u32 = 2;
const LISTENER_FAILED: u32 = 3;
const LISTENER_CANCELLED: u32 = 4;
const BUFFER: usize = 16 * 1024;
const NEARBY_SUFFIX: &str = " · Nearby";

fn nearby_instance(prefix: &str, name: &str) -> String {
    let mut end = name.len().min(63 - NEARBY_SUFFIX.len() - prefix.len());
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!("{prefix}{}{NEARBY_SUFFIX}", &name[..end])
}

fn peer_airplay_instance(name: &str, record: &DiscoveryRecord) -> io::Result<CString> {
    // Match the device-ID-prefixed service instance used for peer AirPlay discovery.
    let id = record
        .txt
        .iter()
        .find(|(key, _)| key == "deviceid")
        .map(|(_, value)| value.replace(':', ""))
        .filter(|value| value.len() == 12 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| io::Error::other("Missing Nearby AirPlay device identifier"))?;
    Ok(CString::new(nearby_instance(&format!("{id}@"), name))?)
}

#[link(name = "Network", kind = "framework")]
unsafe extern "C" {
    static _nw_parameters_configure_protocol_disable: *mut Configure;
    static _nw_content_context_default_stream: Raw;
    fn nw_retain(object: Raw) -> Raw;
    fn nw_release(object: Raw);
    fn nw_parameters_create_secure_tcp(tls: *mut Configure, tcp: *mut Configure) -> Raw;
    fn nw_parameters_set_include_peer_to_peer(parameters: Raw, enabled: bool);
    fn nw_parameters_set_local_only(parameters: Raw, enabled: bool);
    fn nw_tcp_options_set_no_delay(options: Raw, enabled: bool);
    fn nw_tcp_options_set_enable_keepalive(options: Raw, enabled: bool);
    fn nw_tcp_options_set_keepalive_idle_time(options: Raw, seconds: u32);
    fn nw_tcp_options_set_keepalive_interval(options: Raw, seconds: u32);
    fn nw_tcp_options_set_keepalive_count(options: Raw, count: u32);
    fn nw_advertise_descriptor_create_bonjour_service(
        name: *const c_char,
        service: *const c_char,
        domain: *const c_char,
    ) -> Raw;
    fn nw_advertise_descriptor_set_txt_record(descriptor: Raw, txt: *const c_void, len: usize);
    fn nw_listener_create_with_port(port: *const c_char, parameters: Raw) -> Raw;
    fn nw_listener_get_port(listener: Raw) -> u16;
    fn nw_listener_set_queue(listener: Raw, queue: &DispatchQueue);
    fn nw_listener_set_advertise_descriptor(listener: Raw, descriptor: Raw);
    fn nw_listener_set_state_changed_handler(listener: Raw, handler: *mut ListenerState);
    fn nw_listener_set_new_connection_handler(listener: Raw, handler: *mut NewConnection);
    fn nw_listener_start(listener: Raw);
    fn nw_listener_cancel(listener: Raw);
    fn nw_connection_set_queue(connection: Raw, queue: &DispatchQueue);
    fn nw_connection_start(connection: Raw);
    fn nw_connection_cancel(connection: Raw);
    fn nw_connection_receive(connection: Raw, min: u32, max: u32, handler: *mut Receive);
    fn nw_connection_send(
        connection: Raw,
        content: *const DispatchData,
        context: Raw,
        complete: bool,
        completion: *mut SendCompletion,
    );
    fn nw_error_get_error_code(error: Raw) -> i32;
}

struct NetworkObject(NonNull<c_void>);

// Network objects are retained independently of the dispatch queue. The framework
// synchronizes their lifetime and serializes callbacks on their specified queue.
unsafe impl Send for NetworkObject {}
unsafe impl Sync for NetworkObject {}

impl NetworkObject {
    fn from_owned(raw: Raw) -> io::Result<Self> {
        NonNull::new(raw)
            .map(Self)
            .ok_or_else(|| io::Error::other("macOS could not create a nearby network object"))
    }

    fn raw(&self) -> Raw {
        self.0.as_ptr()
    }
}

impl Drop for NetworkObject {
    fn drop(&mut self) {
        unsafe { nw_release(self.raw()) };
    }
}

pub struct Nearby {
    listeners: Vec<Listener>,
    queue: DispatchRetained<DispatchQueue>,
    target: Arc<PeerTarget>,
}

impl Nearby {
    pub fn start(runtime: &Handle, target: Arc<PeerTarget>) -> io::Result<Self> {
        let queue = DispatchQueue::new("com.oseanstudio.myremote.nearby", None);
        let listeners = target
            .records()
            .into_iter()
            .map(|record| Listener::start(runtime, queue.clone(), target.clone(), record))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Self {
            listeners,
            queue,
            target,
        })
    }

    pub fn publish(&self, bonjour: &crate::mac_bonjour::Bonjour) {
        bonjour.set_peer_routes(
            self.target
                .records()
                .into_iter()
                .zip(&self.listeners)
                .filter(|(record, _)| record.service_type != PEER_AIRPLAY_SERVICE)
                .map(|(record, listener)| (record, Arc::downgrade(&listener.port)))
                .collect(),
        );
    }

    fn ports(&self) -> Option<Vec<u16>> {
        self.listeners
            .iter()
            .map(|listener| {
                (listener.state.load(Ordering::Acquire) == LISTENER_READY)
                    .then(|| listener.port.get())
                    .filter(|port| *port != 0)
            })
            .collect()
    }

    pub fn unavailable(&self) -> bool {
        self.listeners.iter().any(Listener::failed)
    }

    pub fn repair(&mut self, runtime: &Handle) {
        // Network.framework recovers waiting listeners itself. Terminal failures
        // require a new listener, but other services may have active clients.
        for (listener, record) in self.listeners.iter_mut().zip(self.target.records()) {
            if listener.failed() {
                match Listener::start(runtime, self.queue.clone(), self.target.clone(), record) {
                    Ok(replacement) => *listener = replacement,
                    Err(error) => tracing::warn!("Could not restart Nearby service: {error}"),
                }
            }
        }
    }

    pub async fn wait_for_ports(&self) -> io::Result<Vec<u16>> {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let Some(ports) = self.ports() {
                    return Ok(ports);
                }
                if self.unavailable() {
                    return Err(io::Error::other("A nearby listener failed to start"));
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Waiting for nearby listeners"))?
    }
}

struct Listener {
    native: Arc<NetworkObject>,
    state: Arc<AtomicU32>,
    port: Arc<PeerPort>,
    task: JoinHandle<()>,
}

impl Listener {
    fn failed(&self) -> bool {
        self.task.is_finished()
            || matches!(
                self.state.load(Ordering::Acquire),
                LISTENER_FAILED | LISTENER_CANCELLED
            )
    }

    fn start(
        runtime: &Handle,
        queue: DispatchRetained<DispatchQueue>,
        target: Arc<PeerTarget>,
        record: DiscoveryRecord,
    ) -> io::Result<Self> {
        let configure_tcp = RcBlock::new(|options: Raw| unsafe {
            nw_tcp_options_set_no_delay(options, true);
            nw_tcp_options_set_enable_keepalive(options, true);
            nw_tcp_options_set_keepalive_idle_time(options, 10);
            nw_tcp_options_set_keepalive_interval(options, 2);
            nw_tcp_options_set_keepalive_count(options, 3);
        });

        // Companion applies its existing encrypted session protocol over this TCP stream.
        let parameters = NetworkObject::from_owned(unsafe {
            nw_parameters_create_secure_tcp(
                _nw_parameters_configure_protocol_disable,
                RcBlock::as_ptr(&configure_tcp),
            )
        })?;
        unsafe {
            nw_parameters_set_include_peer_to_peer(parameters.raw(), true);
            nw_parameters_set_local_only(parameters.raw(), true);
        }
        // Keep the same destination across app restarts, even when the phone
        // still has a cached service record. Allow a second receiver for tests.
        let preferred = match record.service_type.as_str() {
            "_mediaremotetv._tcp" => 49055,
            "_companion-link._tcp" => 49056,
            "_airplay._tcp" => 49057,
            _ => 49058,
        };
        let port_name = if std::net::TcpListener::bind(("::", preferred)).is_ok() {
            CString::new(preferred.to_string())?
        } else {
            CString::new("0")?
        };
        let native = Arc::new(NetworkObject::from_owned(unsafe {
            nw_listener_create_with_port(port_name.as_ptr(), parameters.raw())
        })?);
        let (incoming, accepted) = mpsc::channel(MAX_CONNECTIONS);
        let state = Arc::new(AtomicU32::new(0));
        let port = Arc::new(PeerPort::default());
        let state_notice = {
            let state = state.clone();
            let port = port.clone();
            let native = Arc::downgrade(&native);
            let service = record.service_type.clone();
            RcBlock::new(move |next: u32, error: Raw| {
                port.set(if next == LISTENER_READY {
                    native.upgrade().map_or(0, |listener| unsafe {
                        nw_listener_get_port(listener.raw())
                    })
                } else {
                    0
                });
                if !error.is_null() {
                    tracing::debug!(
                        "Nearby {service} listener state {next}: macOS error {}",
                        unsafe { nw_error_get_error_code(error) }
                    );
                }
                state.store(next, Ordering::Release);
            })
        };
        let new_connection = RcBlock::new(move |raw: Raw| {
            // The callback borrows this connection. Retain it before handing it to Tokio.
            if let Ok(object) = NetworkObject::from_owned(unsafe { nw_retain(raw) }) {
                let _ = incoming.try_send(Connection(object));
            }
        });
        // Network.framework retains the queue, descriptor and copies each handler.
        // The descriptor copies its TXT bytes before returning.
        unsafe {
            nw_listener_set_queue(native.raw(), &queue);
            // Only the peer-specific service needs its own descriptor. Shared
            // services are registered once by the native Bonjour worker.
            if record.service_type == PEER_AIRPLAY_SERVICE {
                let name = peer_airplay_instance(target.name(), &record)?;
                let service = CString::new(record.service_type.as_str())?;
                let txt = crate::mac_bonjour::txt_record(&record.txt)?;
                let descriptor =
                    NetworkObject::from_owned(nw_advertise_descriptor_create_bonjour_service(
                        name.as_ptr(),
                        service.as_ptr(),
                        null(),
                    ))?;
                nw_advertise_descriptor_set_txt_record(
                    descriptor.raw(),
                    txt.as_ptr().cast(),
                    txt.len(),
                );
                nw_listener_set_advertise_descriptor(native.raw(), descriptor.raw());
            }
            nw_listener_set_state_changed_handler(native.raw(), RcBlock::as_ptr(&state_notice));
            nw_listener_set_new_connection_handler(native.raw(), RcBlock::as_ptr(&new_connection));
            nw_listener_start(native.raw());
        }
        let task = runtime.spawn(serve(
            accepted,
            queue,
            target,
            record.service_type,
            port.clone(),
        ));
        Ok(Self {
            native,
            state,
            port,
            task,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        unsafe { nw_listener_cancel(self.native.raw()) };
        self.task.abort();
    }
}

async fn serve(
    mut accepted: mpsc::Receiver<Connection>,
    queue: DispatchRetained<DispatchQueue>,
    target: Arc<PeerTarget>,
    service: String,
    port: Arc<PeerPort>,
) {
    let mut clients = JoinSet::new();
    let mut pending = PendingConnections::default();
    loop {
        tokio::select! {
            biased;
            Some(_) = clients.join_next(), if !clients.is_empty() => {}
            connection = accepted.recv(), if clients.len() <= MAX_CONNECTIONS => {
                let Some(connection) = connection else { break };
                let Some(displaced) = pending.admit(clients.len()) else { continue };
                let service = service.clone();
                let target = target.clone();
                let port = port.get();
                unsafe {
                    nw_connection_set_queue(connection.0.raw(), &queue);
                    nw_connection_start(connection.0.raw());
                }
                clients.spawn(async move {
                    let (transport, receiver) = tokio::io::duplex(BUFFER);
                    tokio::join!(connection.transfer(transport), target.serve(&service, receiver, port, displaced));
                });
            }
        }
    }
}

struct Connection(NetworkObject);

// Each Network.framework send or receive completes once. RcBlock requires
// an Fn, and cancellation may deliver that completion after the await ends.
fn completion<T: Send>() -> (impl Fn(T) + Send + Sync, oneshot::Receiver<T>) {
    let (sender, response) = oneshot::channel();
    let slot = Mutex::new(Some(sender));
    let deliver = move |result| {
        let sender = slot.lock().ok().and_then(|mut pending| pending.take());
        if let Some(sender) = sender {
            let _ = sender.send(result);
        }
    };
    (deliver, response)
}

impl Connection {
    async fn transfer(self, stream: DuplexStream) {
        let (mut outgoing, mut incoming) = tokio::io::split(stream);
        let send = async {
            let mut bytes = [0; BUFFER];
            loop {
                let count = outgoing.read(&mut bytes).await?;
                if count == 0 {
                    return self.send(None).await;
                }
                self.send(Some(&bytes[..count])).await?;
            }
        };
        let receive = async {
            loop {
                let (bytes, complete) = self.receive().await?;
                incoming.write_all(&bytes).await?;
                if complete {
                    return incoming.shutdown().await;
                }
            }
        };
        tokio::pin!(send);
        let result = tokio::select! {
            result = &mut send => result,
            result = receive => match result {
                Ok(()) => send.await,
                Err(error) => Err(error),
            },
        };
        if let Err(error) = result {
            tracing::debug!("Nearby connection closed: {error}");
        }
    }

    async fn receive(&self) -> io::Result<(Vec<u8>, bool)> {
        let (complete, response) = completion();
        {
            let handler = RcBlock::new(
                move |data: Raw, _context: Raw, final_chunk: u8, error: Raw| {
                    let result = network_result(error).map(|()| {
                        // The dispatch data is borrowed for this callback only.
                        let bytes = unsafe { data.cast::<DispatchData>().as_ref() }
                            .map_or_else(Vec::new, DispatchData::to_vec);
                        (bytes, final_chunk != 0)
                    });
                    complete(result);
                },
            );
            unsafe {
                nw_connection_receive(self.0.raw(), 1, BUFFER as u32, RcBlock::as_ptr(&handler));
            }
        }
        response.await.map_err(|_| closed())?
    }

    async fn send(&self, bytes: Option<&[u8]>) -> io::Result<()> {
        let (complete, response) = completion();
        {
            let data = bytes.map(DispatchData::from_bytes);
            let handler = RcBlock::new(move |error: Raw| {
                complete(network_result(error));
            });
            unsafe {
                nw_connection_send(
                    self.0.raw(),
                    data.as_deref()
                        .map_or(null(), |data| data as *const DispatchData),
                    _nw_content_context_default_stream,
                    data.is_none(),
                    RcBlock::as_ptr(&handler),
                );
            }
        }
        tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Nearby send stalled"))?
            .map_err(|_| closed())?
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        unsafe { nw_connection_cancel(self.0.raw()) };
    }
}

fn network_result(error: Raw) -> io::Result<()> {
    if error.is_null() {
        Ok(())
    } else {
        let code = unsafe { nw_error_get_error_code(error) };
        Err(io::Error::other(format!("macOS network error {code}")))
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "nearby connection closed")
}

#[cfg(test)]
mod tests {
    use super::completion;
    #[tokio::test]
    async fn one_completion_per_network_operation_even_after_cancel() {
        let (deliver, result) = completion();
        deliver(1);
        deliver(2);
        assert_eq!(result.await.unwrap(), 1);
        let (deliver, result) = completion();
        drop(result);
        deliver(3);
        let (deliver, result) = completion::<()>();
        drop(deliver);
        assert!(result.await.is_err());
    }
}
