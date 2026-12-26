//! Companion Link session: pairing, verification and the encrypted control
//! channel, including legacy Rapport and TVRemoteCore input messages.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use ed25519_dalek::{Signature, Signer, VerifyingKey};
use rand::rngs::OsRng;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info};
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret};

use crate::crypto::{hkdf_expand, CompanionCipher};
use crate::delegate::{RemoteInput, TrackpadMode};
use crate::error::{Error, Result};
use crate::opack::{self, Value};
use crate::pairing::{PairingState, PointerAcceleration, Role};
use crate::remote_keyboard::{KeyboardField, KeyboardInput, KeyboardSession};
use crate::remote_media;
use crate::srp::SrpServer;
use crate::tlv::{self, tags};
use crate::{FrameType, JellyfinButtons, PlaybackAction, PlaybackState, VideoSource};

pub const DEVICE_MODEL: &str = "AppleTV14,1";
pub(crate) const SOURCE_VERSION: &str = "715.2";
const REMOTE_SERVICE: &str = "com.apple.tvremoteservices";
const DEFAULT_TOUCH_SIZE: f64 = 1000.0;
const EDGE_SLOP: f64 = 12.0; // normalized touch units
const VERTICAL_BIAS: f64 = 1.6;
const BUTTON_DISCONNECT_WINDOW: Duration = Duration::from_secs(5);
const SWIPE_MIN_DISTANCE: f64 = 150.0; // touchpad units; the surface is 1000x1000
const TAP_MAX_DISTANCE: f64 = 60.0; // below this a touch sequence counts as a tap
const MULTI_TAP_WINDOW: Duration = Duration::from_millis(500);
const SELECT_ECHO_WINDOW: Duration = Duration::from_millis(90);
const RIGHT_CLICK_HOLD: Duration = Duration::from_millis(500);
const RIGHT_CLICK_MOVE_DISTANCE: f64 = 40.0;
const DRAG_HOLD: Duration = Duration::from_millis(160);
const DRAG_IDLE_LIMIT: Duration = Duration::from_secs(10);

struct PendingVerification {
    shared: [u8; 32],
    client_public: [u8; 32],
    server_public: [u8; 32],
}

// A direct ToggleCaptions request can carry a desired state, while
// MediaControlCommand uses an enum. Repeated explicit requests are idempotent.
fn caption_action(content: &Value) -> Option<PlaybackAction> {
    if let Some(value) = content.get("CaptionsEnabled") {
        return match value {
            Value::Bool(enabled) => Some(PlaybackAction::SetCaptions(*enabled)),
            _ => value
                .as_int()
                .filter(|n| *n <= 1)
                .map(|n| PlaybackAction::SetCaptions(n != 0)),
        };
    }
    let setting = content
        .get("MediaCaptionSetting")
        .or_else(|| content.get("_cse"))?;
    if let Value::Bool(enabled) = setting {
        return Some(PlaybackAction::SetCaptions(*enabled));
    }
    match setting.as_int()? {
        2 => Some(PlaybackAction::SetCaptions(true)),
        3 => Some(PlaybackAction::SetCaptions(false)),
        4 => Some(PlaybackAction::ToggleCaptions),
        _ => None,
    }
}

fn hid_command_name(command: u64) -> Option<&'static str> {
    Some(match command {
        1 => "up",
        2 => "down",
        3 => "left",
        4 => "right",
        5 => "menu",
        6 => "select",
        7 => "home",
        8 => "volume_up",
        9 => "volume_down",
        10 => "siri",
        11 => "screensaver",
        12 => "sleep",
        13 => "wake",
        14 => "play_pause",
        17 => "guide",
        // iOS 26/27 repurposes the old PageUp/PageDown wire codes for the
        // Control Center remote's Mute and Power buttons.
        18 => "mute",
        19 => "power",
        _ => return None,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TouchPhase {
    Began,
    Moved,
    Ended,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EdgeGesture {
    Pending,
    Scroll,
    Pointer,
}

impl EdgeGesture {
    // Decide once, after the initial wobble. Neither a sideways drift nor
    // crossing the strip boundary can change an established gesture.
    fn resolve(self, dx: f64, dy: f64, inside: bool) -> Self {
        if self != Self::Pending || dx.abs().max(dy.abs()) < EDGE_SLOP {
            return self;
        }
        if inside && dy.abs() >= VERTICAL_BIAS * dx.abs() {
            Self::Scroll
        } else {
            Self::Pointer
        }
    }
}

struct Swipe {
    acceleration: PointerAcceleration,
    last: TapTime,
    velocity: f64,
}

impl Swipe {
    fn move_pointer(
        &mut self,
        input: &dyn RemoteInput,
        delta: (f64, f64),
        surface: (f64, f64),
        time: TapTime,
    ) {
        let extra = self.extra_span(delta, surface, time);
        input.move_pointer_accelerated(delta.0, delta.1, extra);
    }

    // Return extra desktop spans per raw unit. Use the phone clock so
    // receiving several touch frames together doesn't create a speed spike.
    fn extra_span(&mut self, delta: (f64, f64), surface: (f64, f64), time: TapTime) -> f64 {
        let (threshold, peak, travel) = match self.acceleration {
            PointerAcceleration::Off => return 0.0,
            // Keep ordinary motion near 1:1. Start boosting at roughly one
            // touch surface per second and reserve full gain for a flick.
            PointerAcceleration::Adaptive => (0.95, 3.8, 0.46),
            PointerAcceleration::Fast => (0.45, 2.4, 2.0),
        };
        let (dx, dy) = delta;
        let length = dx.hypot(dy);
        let distance = (dx / surface.0).hypot(dy / surface.1);
        let elapsed = time.elapsed_since(self.last).as_secs_f64();
        self.last = time;
        if length == 0.0 || elapsed > 0.3 {
            self.velocity = 0.0;
            return 0.0;
        }

        // Smooth jitter over about one frame. Release the boost immediately
        // on a slow correction and never carry it into the next contact.
        let dt = elapsed.max(0.008);
        let speed = distance / dt;
        let weight = dt / (0.015 + dt);
        self.velocity += (speed - self.velocity) * weight;
        self.velocity = self.velocity.min(speed * 1.2);
        let t = ((self.velocity - threshold) / (peak - threshold)).clamp(0.0, 1.0);
        let ramp = t * t * (3.0 - 2.0 * t);
        travel * ramp * distance / length
    }
}

struct ActiveTouch {
    swipe: Swipe,
    origin: (f64, f64),
    last: (f64, f64),
    started: TapTime,
    updated: Instant,
    distance: f64,
    click_count: u8,
    drag_attempted: bool,
    dragging: bool,
    right_clicked: bool,
    edge: Option<EdgeGesture>,
}

impl ActiveTouch {
    fn can_right_click(&self) -> bool {
        self.click_count == 1 && !self.right_clicked && self.distance < RIGHT_CLICK_MOVE_DISTANCE
    }

    fn drag_pending(&self) -> bool {
        self.click_count == 2 && !self.drag_attempted && !self.dragging && !self.right_clicked
    }

    fn start_drag(&mut self, input: &dyn RemoteInput) {
        self.drag_attempted = true;
        self.dragging = input.start_drag();
        if self.dragging && self.last != self.origin {
            input.move_drag(self.last.0 - self.origin.0, self.last.1 - self.origin.1);
        }
    }
}

#[derive(Clone, Copy)]
struct TapTime {
    received: Instant,
    phone_ns: Option<u64>,
}

impl TapTime {
    fn elapsed_since(self, previous: Self) -> Duration {
        if let (Some(previous), Some(current)) = (previous.phone_ns, self.phone_ns) {
            if let Some(elapsed) = current.checked_sub(previous).filter(|elapsed| *elapsed > 0) {
                return Duration::from_nanos(elapsed);
            }
        }
        self.received.saturating_duration_since(previous.received)
    }

    fn follows(self, previous: Self, within: Duration) -> bool {
        self.elapsed_since(previous) < within
    }
}

struct Click {
    time: TapTime,
    sources: u8,
    count: u8,
}

enum SelectPress {
    Down { started: Instant, count: u8 },
    Dragging(Instant),
    Consumed,
}

fn select_hold(count: u8) -> Option<Duration> {
    match count {
        1 => Some(RIGHT_CLICK_HOLD),
        2 => Some(DRAG_HOLD),
        _ => None,
    }
}

struct SeekHold {
    action: PlaybackAction,
    next: Instant,
    expires: Instant,
    active: Arc<()>,
}

const MEDIA_LIFETIME: Duration = Duration::from_secs(2);
type VolumeSlot = Arc<Mutex<Option<(f64, Instant)>>>;

enum MediaCommand {
    Button(&'static str),
    ReadVolume(tokio::sync::oneshot::Sender<Option<f64>>),
    SetVolume(VolumeSlot),
    Playback(VideoSource, PlaybackAction),
}

struct QueuedMediaCommand {
    command: MediaCommand,
    expires: Instant,
    seek: Option<Weak<()>>,
}

fn can_deliver(role: &watch::Sender<Role>) -> bool {
    matches!(*role.borrow(), Role::Ready | Role::Active)
}

struct MediaCommands {
    pending_volume: Option<VolumeSlot>,
    sender: mpsc::Sender<QueuedMediaCommand>,
    worker: tokio::task::JoinHandle<()>,
}

impl MediaCommands {
    fn start(
        input: Arc<dyn RemoteInput>,
        pairing: Weak<PairingState>,
        socket: u64,
        role: watch::Sender<Role>,
    ) -> Self {
        let (sender, mut receiver) = mpsc::channel::<QueuedMediaCommand>(16);
        // Only this session owns the sender. A new session on the same
        // active socket gets a different queue, even before abort is polled.
        let lifetime = sender.downgrade();
        let worker = tokio::spawn(async move {
            // A browser can stall in Accessibility calls. Run these in order
            // on a separate lane so a slow action cannot hold up input frames.
            let mut work = JoinSet::new();
            while let Some(command) = receiver.recv().await {
                let input = input.clone();
                let pairing = pairing.clone();
                let role = role.clone();
                let lifetime = lifetime.clone();
                work.spawn_blocking(move || {
                    if !can_deliver(&role) || lifetime.strong_count() == 0 {
                        return;
                    }
                    match command.command {
                        MediaCommand::SetVolume(pending) => {
                            // Consume even an expired slot so a later update
                            // cannot be coalesced into a discarded command.
                            let update = pending.lock().unwrap().take();
                            if let Some((level, until)) = update {
                                if Instant::now() < until {
                                    input.set_volume(level);
                                }
                            }
                        }
                        _ if Instant::now() >= command.expires
                            || command
                                .seek
                                .as_ref()
                                .is_some_and(|hold| hold.strong_count() == 0) => {}
                        MediaCommand::Button(button) => input.button(button),
                        MediaCommand::ReadVolume(reply) => {
                            if !reply.is_closed() {
                                let _ = reply.send(input.volume());
                            }
                        }
                        MediaCommand::Playback(source, action) if input.playback_enabled() => {
                            let applied = input.playback_action(source, action);
                            if matches!(
                                action,
                                PlaybackAction::SetCaptions(_) | PlaybackAction::ToggleCaptions
                            ) {
                                if let Some(pairing) = pairing.upgrade() {
                                    pairing.milestone(
                                        socket,
                                        if applied {
                                            "Subtitle action sent to player"
                                        } else {
                                            "Subtitle control unavailable"
                                        },
                                    );
                                }
                            }
                        }
                        MediaCommand::Playback(..) => {}
                    }
                });
                let _ = work.join_next().await;
            }
        });
        Self {
            sender,
            worker,
            pending_volume: None,
        }
    }
}

impl Drop for MediaCommands {
    fn drop(&mut self) {
        self.worker.abort();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RemoteState {
    Waiting,
    Connected,
    ReceivingInput,
    Closed,
}

#[derive(Clone, Copy)]
enum KeyboardEditScope {
    FirstField,
    Field([u8; 16]),
}

/// One Companion connection's state machine.
pub(crate) struct CompanionSession {
    writer: Box<dyn AsyncWrite + Send + Sync + Unpin>,
    input: Arc<dyn RemoteInput>,
    pairing: Arc<PairingState>,
    device_name: Arc<str>,
    advertised_port: Option<u16>,
    mode: TrackpadMode,
    setup: Option<(SrpServer, u64)>,
    setup_proved: bool,
    pending_verify: Option<PendingVerification>,
    cipher: Option<CompanionCipher>,
    connection_number: u64,
    accepted_at: Instant,
    verified_at: Option<Instant>,
    controller: Option<[u8; 32]>,
    role: watch::Sender<Role>,
    remote: RemoteState,
    background_probe: bool,
    remote_session_id: u32,
    client_session_id: Option<u32>,
    keyboard_subscribed: bool,
    keyboard_probes: JoinSet<Option<u64>>,
    next_keyboard_probe: Instant,
    keyboard: Option<KeyboardSession>,
    keyboard_edit_scope: Option<KeyboardEditScope>,
    focus_missing: bool,
    playback: Option<PlaybackState>,
    advertised: Option<PlaybackState>,
    guide_requested: bool,
    user_interacted: bool,
    button_offer: Option<(Instant, JellyfinButtons)>,
    media_commands: Option<MediaCommands>,
    seek_hold: Option<SeekHold>,
    next_event_id: u32,
    touch_width: f64,
    touch_height: f64,
    touch: Option<ActiveTouch>,
    select_pressed: Option<SelectPress>,
    last_click: Option<Click>,
    suppress_select_until: Option<Instant>,
    volume: f64,
    muted: bool,
}

pub(crate) enum Endpoint {
    Direct(Option<u16>),
    #[cfg(target_os = "macos")]
    Nearby(u16),
}

impl CompanionSession {
    pub(crate) fn new(
        writer: impl AsyncWrite + Send + Sync + Unpin + 'static,
        input: Arc<dyn RemoteInput>,
        pairing: Arc<PairingState>,
        device_name: Arc<str>,
        mode: TrackpadMode,
        endpoint: Endpoint,
    ) -> (Self, watch::Receiver<Role>) {
        let connection_number = pairing
            .diagnostics
            .connections
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        let (advertised_port, stage) = match endpoint {
            Endpoint::Direct(port) => (port, "Socket opened · direct listener"),
            #[cfg(target_os = "macos")]
            Endpoint::Nearby(port) => (
                (port != 0).then_some(port),
                "Socket opened · Nearby listener",
            ),
        };
        pairing.milestone(connection_number, stage);
        let (role, changes) = watch::channel(Role::Ready);
        let session = Self {
            writer: Box::new(writer),
            input,
            pairing,
            device_name,
            advertised_port,
            mode,
            setup: None,
            setup_proved: false,
            pending_verify: None,
            cipher: None,
            connection_number,
            accepted_at: Instant::now(),
            verified_at: None,
            controller: None,
            role,
            remote: RemoteState::Waiting,
            background_probe: false,
            remote_session_id: 0,
            client_session_id: None,
            keyboard_subscribed: false,
            keyboard_probes: JoinSet::new(),
            next_keyboard_probe: Instant::now(),
            keyboard: None,
            keyboard_edit_scope: None,
            focus_missing: false,
            playback: None,
            advertised: None,
            guide_requested: false,
            user_interacted: false,
            button_offer: None,
            media_commands: None,
            seek_hold: None,
            next_event_id: 0x8000_0000 | rand::random::<u32>(),
            touch_width: DEFAULT_TOUCH_SIZE,
            touch_height: DEFAULT_TOUCH_SIZE,
            touch: None,
            select_pressed: None,
            last_click: None,
            suppress_select_until: None,
            volume: 0.5,
            muted: false,
        };
        (session, changes)
    }

    pub(crate) fn is_verified(&self) -> bool {
        self.cipher.is_some()
    }

    fn remote_started(&self) -> bool {
        matches!(
            self.remote,
            RemoteState::Connected | RemoteState::ReceivingInput
        )
    }

    pub(crate) fn idle_limit(&self) -> Option<Duration> {
        // The transaction ID is chosen by the phone and can change on
        // resume. All authenticated sockets have the same bounded lifetime.
        if self.is_verified() {
            Some(Duration::from_secs(3600))
        } else if self.setup.is_none() {
            Some(Duration::from_secs(15))
        } else {
            None
        }
    }

    pub(crate) fn report_disconnect(&self, error: &Error) {
        let diagnostics = &self.pairing.diagnostics;
        match error {
            Error::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                diagnostics.read_timeouts.fetch_add(1, Ordering::Relaxed);
                if !self.is_verified() {
                    diagnostics
                        .preverify_timeouts
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            Error::Io(_) => {}
            _ => {
                diagnostics.protocol_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        if !self.is_verified()
            || self.background_probe && self.remote == RemoteState::Waiting
            || *self.role.borrow() == Role::Parked
            || self.remote == RemoteState::Closed
        {
            return;
        }
        let status = match error {
            Error::Crypto(_) => "iPhone session lost encryption",
            Error::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                "iPhone connection timed out"
            }
            Error::Io(_) if self.remote != RemoteState::Waiting => "iPhone remote disconnected",
            Error::Io(_) => "iPhone disconnected before opening Remote",
            _ => "iPhone session ended on a protocol error",
        };
        self.pairing.milestone(self.connection_number, status);
        self.pairing.set_connection_status(status);
    }

    async fn write_raw(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.write_all(bytes).await?;
        Ok(())
    }

    async fn send_frame(&mut self, frame_type: FrameType, payload: &[u8]) -> Result<()> {
        let mut out = Vec::with_capacity(4 + payload.len());
        out.push(frame_type as u8);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(payload);
        self.write_raw(&out).await
    }

    async fn send_opack(&mut self, frame_type: FrameType, data: &Value) -> Result<()> {
        let payload = opack::pack(data);
        self.send_frame(frame_type, &payload).await
    }

    // Only group replies that are ready together. Each still has its own
    // authenticated header and counter. Never wait for another request.
    async fn send_messages(&mut self, messages: &[Value]) -> Result<()> {
        let cipher = self
            .cipher
            .as_mut()
            .ok_or_else(|| Error::Protocol("encryption is not enabled".into()))?;
        let mut out = Vec::new();
        for message in messages {
            let plain = opack::pack(message);
            let start = out.len();
            out.reserve(4 + plain.len() + 16);
            out.push(FrameType::EOpack as u8);
            out.extend_from_slice(&((plain.len() + 16) as u32).to_be_bytes()[1..]);
            let encrypted = cipher.encrypt(&plain, Some(&out[start..]), None)?;
            out.extend_from_slice(&encrypted);
        }
        self.write_raw(&out).await
    }

    fn response(xid: Option<&Value>, content: Option<Value>, result_type: Option<u64>) -> Value {
        let mut response = Vec::with_capacity(4);
        response.push(Value::kv(
            "_c",
            content.unwrap_or_else(|| Value::dict(vec![])),
        ));
        response.push(Value::kv("_t", Value::Int(3)));
        if let Some(result_type) = result_type {
            response.push(Value::kv("_rT", Value::Int(result_type)));
        }
        if let Some(xid) = xid {
            response.push(Value::kv("_x", xid.clone()));
        }
        Value::Dict(response)
    }

    async fn send_response(
        &mut self,
        xid: Option<&Value>,
        content: Option<Value>,
        result_type: Option<u64>,
    ) -> Result<()> {
        self.send_messages(&[Self::response(xid, content, result_type)])
            .await
    }

    fn event(&mut self, identifier: &str, xid: Option<&Value>, content: Option<Value>) -> Value {
        let xid = xid.cloned().unwrap_or_else(|| {
            let id = self.next_event_id;
            self.next_event_id = self.next_event_id.wrapping_add(1) | 0x8000_0000;
            Value::Int(u64::from(id))
        });
        Value::dict(vec![
            Value::kv("_i", Value::str(identifier)),
            Value::kv("_t", Value::Int(1)),
            Value::kv("_c", content.unwrap_or_else(|| Value::dict(vec![]))),
            Value::kv("_x", xid),
        ])
    }

    async fn send_event(
        &mut self,
        identifier: &str,
        xid: Option<&Value>,
        content: Option<Value>,
    ) -> Result<()> {
        let event = self.event(identifier, xid, content);
        self.send_messages(&[event]).await
    }

    pub(crate) async fn handle_frame(
        &mut self,
        frame_id: u8,
        payload: &[u8],
        header: &[u8],
    ) -> Result<()> {
        let frame = FrameType::from_u8(frame_id);
        if let Some(cipher) = self.cipher.as_mut() {
            if payload.is_empty() {
                return Ok(());
            }
            let payload = cipher.decrypt(payload, Some(header), None)?;
            // Non-control frames still use a nonce on the encrypted transport.
            if matches!(
                frame,
                Some(FrameType::UOpack | FrameType::EOpack | FrameType::POpack)
            ) {
                match opack::unpack(&payload) {
                    Ok((message, _)) => self.handle_control(&message).await?,
                    Err(error) => {
                        self.pairing
                            .diagnostics
                            .protocol_errors
                            .fetch_add(1, Ordering::Relaxed);
                        self.pairing
                            .milestone(self.connection_number, "Unrecognized message");
                        debug!("Skipping undecodable encrypted Companion message: {error}")
                    }
                }
            } else {
                debug!("Ignoring encrypted Companion frame {frame_id:#04x}");
            }
            return Ok(());
        }
        let frame = frame.ok_or_else(|| Error::Protocol("unknown Companion frame type".into()))?;
        if frame == FrameType::EOpack {
            return Err(Error::Protocol("verify before sending input".into()));
        }
        if !matches!(
            frame,
            FrameType::PsStart | FrameType::PsNext | FrameType::PvStart | FrameType::PvNext
        ) {
            return Ok(());
        }
        let (message, _) = opack::unpack(payload)?;
        let pairing = tlv::read(field(&message, "_pd")?);
        match (frame, pairing.get(&tags::SEQ_NO).map(Vec::as_slice)) {
            (FrameType::PsStart, Some([1])) => self.pair_setup_m1().await,
            (FrameType::PsNext, Some([3])) => self.pair_setup_m3(&pairing).await,
            (FrameType::PsNext, Some([5])) => self.pair_setup_m5(&pairing).await,
            (FrameType::PvStart, Some([1])) => self.pair_verify_m1(&pairing).await,
            (FrameType::PvNext, Some([3])) => self.pair_verify_m3(&pairing).await,
            _ => Err(Error::Protocol("unexpected pairing step".into())),
        }
    }

    async fn auth_reply(&mut self, frame: FrameType, entries: &[(u8, &[u8])]) -> Result<()> {
        self.send_opack(
            frame,
            &Value::dict(vec![Value::kv("_pd", Value::Bytes(tlv::write(entries)))]),
        )
        .await
    }

    async fn pair_setup_m1(&mut self) -> Result<()> {
        self.setup = None;
        self.setup_proved = false;
        let Some((pin, generation)) = self.pairing.begin_pairing() else {
            return self
                .auth_reply(
                    FrameType::PsNext,
                    &[(tags::SEQ_NO, &[2]), (tags::ERROR, &[6])],
                )
                .await;
        };
        let srp = SrpServer::new(pin, &rand::random::<[u8; 32]>());
        let reply = tlv::write(&[
            (tags::SEQ_NO, &[2]),
            (tags::SALT, srp.salt()),
            (tags::PUBLIC_KEY, &srp.public_key()),
            (27, &[1]),
        ]);
        self.setup = Some((srp, generation));
        self.send_opack(
            FrameType::PsNext,
            &Value::dict(vec![
                Value::kv("_pd", Value::Bytes(reply)),
                Value::kv("_pwTy", Value::Int(1)),
            ]),
        )
        .await
    }

    async fn pair_setup_m3(&mut self, data: &Tlv) -> Result<()> {
        let (mut srp, generation) = self
            .setup
            .take()
            .filter(|_| !self.setup_proved)
            .ok_or_else(|| Error::Protocol("pair setup was not started".into()))?;
        let public_key = tlv_field(data, tags::PUBLIC_KEY)?;
        if public_key.len() > 384 {
            return Err(Error::Protocol("invalid SRP public key".into()));
        }
        srp.process(public_key)?;
        if !srp.verify_proof(tlv_field(data, tags::PROOF)?) {
            self.pairing.set_connection_status("Pairing code rejected");
            return self
                .auth_reply(
                    FrameType::PsNext,
                    &[(tags::SEQ_NO, &[4]), (tags::ERROR, &[2])],
                )
                .await;
        }
        let proof = srp.key_proof_hash()?;
        self.setup = Some((srp, generation));
        self.setup_proved = true;
        self.auth_reply(
            FrameType::PsNext,
            &[(tags::SEQ_NO, &[4]), (tags::PROOF, &proof)],
        )
        .await
    }

    async fn pair_setup_m5(&mut self, data: &Tlv) -> Result<()> {
        let (srp, generation) = self
            .setup
            .take()
            .filter(|_| self.setup_proved)
            .ok_or_else(|| Error::Protocol("PIN proof is required".into()))?;
        let shared = srp.session_key()?;
        let key = hkdf_expand("Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info", shared);
        let mut cipher = CompanionCipher::new(&key, &key, 8)?;
        let controller = tlv::read(&cipher.decrypt(
            tlv_field(data, tags::ENCRYPTED_DATA)?,
            None,
            Some(b"PS-Msg05"),
        )?);
        let id = controller_id(&controller)?;
        let public: [u8; 32] = tlv_field(&controller, tags::PUBLIC_KEY)?
            .try_into()
            .map_err(|_| Error::Protocol("invalid controller public key".into()))?;
        let signing_key = VerifyingKey::from_bytes(&public)
            .map_err(|_| Error::Protocol("invalid controller public key".into()))?;
        let controller_x = hkdf_expand(
            "Pair-Setup-Controller-Sign-Salt",
            "Pair-Setup-Controller-Sign-Info",
            shared,
        );
        check_signature(
            &signing_key,
            &controller,
            &[&controller_x, id, &public].concat(),
        )?;

        let accessory_x = hkdf_expand(
            "Pair-Setup-Accessory-Sign-Salt",
            "Pair-Setup-Accessory-Sign-Info",
            shared,
        );
        let server_id = self.pairing.identifier.as_bytes();
        let server_public = self.pairing.signing_key.verifying_key().to_bytes();
        let signature = self
            .pairing
            .signing_key
            .sign(&[&accessory_x[..], server_id, &server_public].concat());
        let extra = Value::dict(vec![
            Value::kv(
                "altIRK",
                Value::Bytes(
                    hkdf_expand("myRemote", "altIRK", self.pairing.signing_key.as_bytes())[..16]
                        .to_vec(),
                ),
            ),
            Value::kv("accountID", Value::str(&self.pairing.identifier)),
            Value::kv("model", Value::str(DEVICE_MODEL)),
            Value::kv("wifiMAC", Value::Bytes(self.pairing.mac.to_vec())),
            Value::kv("name", Value::str(&self.device_name)),
            Value::kv("mac", Value::Bytes(self.pairing.mac.to_vec())),
        ]);
        let reply = tlv::write(&[
            (tags::IDENTIFIER, server_id),
            (tags::PUBLIC_KEY, &server_public),
            (tags::SIGNATURE, &signature.to_bytes()),
            (17, &opack::pack(&extra)),
        ]);
        let encrypted = cipher.encrypt(&reply, None, Some(b"PS-Msg06"))?;
        self.pairing.trust(generation, id, public)?;
        self.auth_reply(
            FrameType::PsNext,
            &[(tags::SEQ_NO, &[6]), (tags::ENCRYPTED_DATA, &encrypted)],
        )
        .await?;
        info!("Phone paired. Pairing window closed.");
        Ok(())
    }

    async fn pair_verify_m1(&mut self, data: &Tlv) -> Result<()> {
        let client_public: [u8; 32] = tlv_field(data, tags::PUBLIC_KEY)?
            .try_into()
            .map_err(|_| Error::Protocol("invalid X25519 public key".into()))?;
        let secret = StaticSecret::random_from_rng(OsRng);
        let server_public = X25519PublicKey::from(&secret).to_bytes();
        let shared = secret.diffie_hellman(&X25519PublicKey::from(client_public));
        if !shared.was_contributory() {
            return Err(Error::Protocol("invalid X25519 exchange".into()));
        }
        let shared = shared.to_bytes();
        let server_id = self.pairing.identifier.as_bytes();
        let signature = self
            .pairing
            .signing_key
            .sign(&[&server_public[..], server_id, &client_public].concat());
        let reply = tlv::write(&[
            (tags::IDENTIFIER, server_id),
            (tags::SIGNATURE, &signature.to_bytes()),
        ]);
        let encrypted = verification_cipher(&shared)?.encrypt(&reply, None, Some(b"PV-Msg02"))?;
        self.pending_verify = Some(PendingVerification {
            shared,
            client_public,
            server_public,
        });
        self.auth_reply(
            FrameType::PvNext,
            &[
                (tags::SEQ_NO, &[2]),
                (tags::PUBLIC_KEY, &server_public),
                (tags::ENCRYPTED_DATA, &encrypted),
            ],
        )
        .await
    }

    async fn pair_verify_m3(&mut self, data: &Tlv) -> Result<()> {
        let pending = self
            .pending_verify
            .take()
            .ok_or_else(|| Error::Protocol("verify was not started".into()))?;
        let controller = tlv::read(&verification_cipher(&pending.shared)?.decrypt(
            tlv_field(data, tags::ENCRYPTED_DATA)?,
            None,
            Some(b"PV-Msg03"),
        )?);
        let id = controller_id(&controller)?;
        let verified = self.pairing.controller_key(id).and_then(|key| {
            check_signature(
                &key,
                &controller,
                &[&pending.client_public[..], id, &pending.server_public].concat(),
            )
        });
        if verified.is_err() {
            self.pairing
                .diagnostics
                .verification_rejections
                .fetch_add(1, Ordering::Relaxed);
            self.pairing
                .set_connection_status("iPhone credentials were rejected · pair again");
            return self
                .auth_reply(
                    FrameType::PvNext,
                    &[(tags::SEQ_NO, &[4]), (tags::ERROR, &[2])],
                )
                .await;
        }
        let session_id = Sha256::new()
            .chain_update(self.pairing.identifier.as_bytes())
            .chain_update(id)
            .finalize();
        // Renew the same logical session for this authenticated controller, using fresh
        // encryption keys for each connection.
        self.remote_session_id = u32::from_le_bytes(session_id[..4].try_into().unwrap()).max(1);
        self.auth_reply(FrameType::PvNext, &[(tags::SEQ_NO, &[4])])
            .await?;
        self.cipher = Some(CompanionCipher::new(
            &hkdf_expand("", "ServerEncrypt-main", &pending.shared),
            &hkdf_expand("", "ClientEncrypt-main", &pending.shared),
            12,
        )?);
        let controller = session_id.into();
        self.register_controller(controller);
        self.pairing.milestone(self.connection_number, "Verified");
        self.verified_at = Some(Instant::now());
        *self.pairing.diagnostics.last_verify_ms.lock().unwrap() =
            Some(self.accepted_at.elapsed().as_millis());
        self.pairing
            .diagnostics
            .verified_connections
            .fetch_add(1, Ordering::Relaxed);
        self.pairing
            .set_connection_status("iPhone verified · waiting for Remote session");
        Ok(())
    }

    fn register_controller(&mut self, controller: [u8; 32]) {
        self.controller = Some(controller);
        self.pairing
            .register_verified(controller, self.connection_number, self.role.clone());
    }

    fn is_other_session(&self, content: &Value) -> bool {
        if content
            .get("_srvT")
            .and_then(Value::as_str)
            .is_some_and(|name| name != REMOTE_SERVICE)
        {
            return true;
        }
        // Rapport combines the receiver and controller's 32-bit session IDs.
        // Ignore a late stop from an older UI on the same encrypted socket.
        let Some(id) = content.get("_sid").and_then(Value::as_int) else {
            return false;
        };
        let receiver = (id >> 32) as u32;
        receiver != 0
            && (receiver != self.remote_session_id
                || self
                    .client_session_id
                    .is_some_and(|client| client != id as u32))
    }

    async fn handle_control(&mut self, data: &Value) -> Result<()> {
        let is_event = match data.get("_t").and_then(Value::as_int) {
            Some(1) => true,
            Some(2) => false,
            _ => return Ok(()),
        };
        let identifier = data
            .get("_i")
            .and_then(Value::as_str)
            .or_else(|| data.get("model").and_then(Value::as_str));
        let result_type = match identifier {
            Some("_systemInfo" | "SystemInfo" | "_sessionStart" | "_sessionStop") => None,
            Some("FetchLaunchableApplicationsEvent") => Some(2),
            _ => Some(0),
        };
        let xid = data.get("_x").filter(|id| id.as_int().is_some());
        let content = data.get("_c").unwrap_or(&Value::Null);

        let role = *self.role.borrow();
        if role == Role::Retired {
            return Ok(());
        }
        if role == Role::Parked {
            if self.remote_started() {
                self.park();
            }
            if matches!(
                identifier,
                Some("_tiC" | "_mcc" | "MediaControlCommand" | "ToggleCaptions")
            ) {
                if !is_event {
                    self.send_response(xid, None, result_type).await?;
                }
                return Ok(());
            }
        }
        match identifier {
            Some("_sessionStart") => {
                if content
                    .get("_srvT")
                    .is_none_or(|service| service.as_str() == Some(REMOTE_SERVICE))
                {
                    if !self.claim_remote(true) {
                        return Ok(());
                    }
                    let next = content
                        .get("_sid")
                        .and_then(Value::as_int)
                        .and_then(|id| u32::try_from(id).ok());
                    if matches!((self.client_session_id, next), (Some(old), Some(new)) if old != new)
                    {
                        // Keep the subscription, but retire the previous UI's
                        // field UUID, composition, gestures and held buttons.
                        let had_focus = self.keyboard.is_some();
                        self.reset_input();
                        if had_focus {
                            self.send_event("_tiStopped", None, None).await?;
                        }
                        self.pairing
                            .milestone(self.connection_number, "Remote session changed");
                    }
                    self.client_session_id = next.or(self.client_session_id);
                    self.start_remote();
                    self.reset_buttons();
                }
                self.send_response(
                    xid,
                    Some(Value::dict(vec![Value::kv(
                        "_sid",
                        Value::Int(self.remote_session_id.into()),
                    )])),
                    result_type,
                )
                .await?;
            }
            Some("TVRCSessionStart") => {
                if !self.claim_remote(true) {
                    return Ok(());
                }
                self.start_remote();
                self.reset_buttons();
                let version = content
                    .get("ProtocolVersionKey")
                    .and_then(Value::as_str)
                    .unwrap_or("1.2");
                let content =
                    Value::dict(vec![Value::kv("ProtocolVersionKey", Value::str(version))]);
                let response = Self::response(xid, Some(content), result_type);
                let [status, flags] = self.media_events(None);
                self.send_messages(&[response, status, flags]).await?;
                if self.playback.is_some() {
                    self.send_now_playing().await?;
                }
            }
            Some("_sessionStop" | "TVRCSessionStop" | "_touchStop" | "HIDTouchStop") => {
                if identifier == Some("_sessionStop") && self.is_other_session(content) {
                    if !is_event {
                        self.send_response(xid, None, result_type).await?;
                    }
                    return Ok(());
                }
                self.clear_touch();
                if matches!(identifier, Some("_sessionStop" | "TVRCSessionStop")) {
                    // Closing the TVRC UI leaves the Rapport RTI subscription
                    // available when the same verified connection reopens.
                    if identifier == Some("_sessionStop") {
                        self.client_session_id = None;
                        self.keyboard_subscribed = false;
                    }
                    let had_focus = self.keyboard.is_some();
                    self.park();
                    if had_focus {
                        self.send_event("_tiStopped", None, None).await?;
                    }
                    if let Some(controller) = self.controller {
                        self.pairing
                            .mark_remote_closed(controller, self.connection_number);
                    }
                    self.pairing.set_connection_status("iPhone remote closed");
                }
                self.send_response(xid, None, result_type).await?;
            }
            Some("_touchStart" | "HIDTouchStart") => {
                let (key, width, height) = if identifier == Some("HIDTouchStart") {
                    ("Identifier", "Width", "Height")
                } else {
                    ("_i", "_width", "_height")
                };
                self.clear_touch();
                let size = |key| {
                    content
                        .get(key)
                        .and_then(Value::as_float)
                        .filter(|value| (1.0..=4000.0).contains(value))
                        .unwrap_or(DEFAULT_TOUCH_SIZE)
                };
                self.touch_width = size(width);
                self.touch_height = size(height);
                self.send_response(
                    xid,
                    Some(Value::dict(vec![Value::kv(key, Value::Int(1))])),
                    result_type,
                )
                .await?;
            }
            Some("_hidC" | "HIDCommand") => {
                if !is_event {
                    self.send_response(xid, None, result_type).await?;
                }
                self.handle_hid_command(content, xid, identifier == Some("HIDCommand"))
                    .await?;
            }
            Some("_hidT" | "HIDTouch") => {
                let modern = identifier == Some("HIDTouch");
                self.handle_touch(content, modern);
                if !is_event {
                    self.send_response(xid, None, result_type).await?;
                }
            }
            Some("_interest") => {
                // Rapport also sends subscriptions as events, which have no reply.
                if !is_event {
                    self.send_response(xid, None, result_type).await?;
                }
                if let Some(Value::Array(events)) = content.get("_regEvents") {
                    for event in events.iter().filter_map(Value::as_str) {
                        match event {
                            "MediaControlStatus" => {
                                self.send_event(event, None, Some(self.media_flags()))
                                    .await?
                            }
                            "_iMC" => {
                                self.send_event(event, None, Some(self.legacy_media_flags()))
                                    .await?
                            }
                            "SupportedActions" => self.guide_requested = true,
                            "NowPlayingInfo" => self.send_now_playing().await?,
                            "SystemStatus" | "TVSystemStatus" => {
                                self.send_event(event, None, Some(awake())).await?
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some("_systemInfo" | "SystemInfo") => {
                // Rapport uses the high XID bit for background system-info probes.
                self.background_probe = self.remote == RemoteState::Waiting
                    && xid
                        .and_then(Value::as_int)
                        .is_some_and(|xid| xid & 0x8000_0000 != 0);
                let messages = [
                    Self::response(xid, Some(self.system_info()), result_type),
                    self.event("SystemStatus", None, Some(awake())),
                    self.event("TVSystemStatus", None, Some(awake())),
                ];
                self.send_messages(&messages).await?;
                self.pairing
                    .milestone(self.connection_number, "Device info sent");
            }
            Some("FetchAttentionState") => {
                self.send_response(xid, Some(awake()), result_type).await?
            }
            Some("FetchSupportedActionsEvent") => {
                self.guide_requested = true;
                if !is_event && xid.is_some() {
                    self.send_response(xid, None, result_type).await?;
                }
                // An earlier request is fulfilled by the next player poll
                // after interaction. Never send a negative capability at startup.
                if self.advertised.is_some_and(|p| p.library_available) {
                    self.send_guide(true).await?;
                }
            }
            Some("FetchMediaControlStatus") => {
                self.send_response(xid, Some(self.media_flags()), result_type)
                    .await?
            }
            Some("FetchCurrentNowPlayingInfoEvent") => {
                if !is_event {
                    self.send_response(xid, None, result_type).await?;
                }
                self.send_media_state(None).await?;
                self.send_now_playing().await?;
            }
            Some("MediaControlCommand" | "_mcc") => {
                self.handle_media_control(
                    xid,
                    content,
                    is_event,
                    identifier == Some("MediaControlCommand"),
                )
                .await?
            }
            Some("ToggleCaptions") => {
                let action = caption_action(content).unwrap_or(PlaybackAction::ToggleCaptions);
                self.queue_playback_action(action, None);
                if !is_event {
                    self.send_response(xid, None, result_type).await?;
                }
            }
            Some("_tiStart") => {
                self.pairing
                    .diagnostics
                    .keyboard_subscriptions
                    .fetch_add(1, Ordering::Relaxed);
                self.keyboard_subscribed = true;
                if !is_event {
                    if self.watches_keyboard_focus() {
                        self.queue_keyboard_probe();
                        // Return the field inline when available. A slow Accessibility
                        // query can finish after the reply and publish its normal event.
                        if let Ok(focus) = tokio::time::timeout(
                            Duration::from_millis(15),
                            self.keyboard_probe_result(),
                        )
                        .await
                        {
                            self.update_keyboard(focus);
                            self.focus_missing = false;
                        }
                    }
                    let payload = self.keyboard.as_ref().map(KeyboardSession::focus_payload);
                    if payload.is_some() {
                        self.pairing
                            .diagnostics
                            .keyboard_focuses
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    self.send_response(xid, payload, result_type).await?;
                }
                self.keyboard_edit_scope = Some(
                    self.keyboard
                        .as_ref()
                        .map_or(KeyboardEditScope::FirstField, |keyboard| {
                            KeyboardEditScope::Field(keyboard.id)
                        }),
                );
            }
            Some("_tiStop") => {
                self.keyboard_subscribed = false;
                self.keyboard_probes = JoinSet::new();
                self.next_keyboard_probe = Instant::now();
                self.keyboard_edit_scope = None;
                self.update_keyboard(None);
                if !is_event {
                    self.send_response(xid, None, result_type).await?;
                }
            }
            Some("_tiC") => {
                self.type_text(content, data).await;
                if !is_event {
                    self.send_response(xid, None, result_type).await?;
                }
            }
            Some("FetchLaunchableApplicationsEvent") => {
                self.send_response(
                    xid,
                    Some(Value::dict(vec![
                        Value::kv("AppCountKey", Value::Int(0)),
                        Value::kv("AppInfos", Value::dict(vec![])),
                    ])),
                    result_type,
                )
                .await?;
            }
            // Keep FetchUpNextInfoEvent on the 2.19 empty reply path.
            _ if xid.is_some() && !is_event => self.send_response(xid, None, result_type).await?,
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn watches_keyboard_focus(&self) -> bool {
        self.keyboard_subscribed
            && self.remote != RemoteState::Closed
            && self.input.keyboard_enabled()
    }

    pub(crate) fn watches_playback(&self) -> bool {
        self.remote_started() && (self.playback.is_some() || self.input.playback_enabled())
    }

    pub(crate) fn queue_playback_probe(&self, probes: &mut JoinSet<Option<PlaybackState>>) {
        let input = self.input.clone();
        probes.spawn_blocking(move || {
            if input.playback_enabled() {
                input.playback_state()
            } else {
                None
            }
        });
    }

    pub(crate) async fn update_playback(&mut self, next: Option<PlaybackState>) -> Result<()> {
        let next = next.filter(|_| self.watches_playback() && self.input.playback_enabled());
        self.playback = next;
        let selected = self.pairing.controls().jellyfin;
        let mut buttons = if self.user_interacted && *self.role.borrow() == Role::Active {
            selected
        } else {
            JellyfinButtons::default()
        };
        buttons.guide &= self.guide_requested;
        let next = remote_media::advertised(next, buttons);
        let previous = std::mem::replace(&mut self.advertised, next);
        if previous != next {
            if previous.map(|old| old.source) != next.map(|new| new.source) {
                self.seek_hold = None;
            }
            let guide = next.is_some_and(|p| p.library_available);
            let had_guide = previous.is_some_and(|p| p.library_available);
            let added_intro = next.is_some_and(|p| p.intro_available)
                && !previous.is_some_and(|p| p.intro_available);
            let has_subtitles =
                |p: PlaybackState| p.source == VideoSource::Jellyfin && p.captions.is_some();
            if (guide && !had_guide)
                || added_intro
                || (next.is_some_and(has_subtitles) && !previous.is_some_and(has_subtitles))
            {
                self.button_offer = Some((Instant::now(), selected));
                self.pairing
                    .milestone(self.connection_number, "Jellyfin buttons offered");
            }
            if guide != had_guide {
                self.send_guide(guide).await?;
            }
            let player = match next.map(|state| state.source) {
                Some(VideoSource::Jellyfin) => 1,
                Some(VideoSource::YouTube) => 2,
                None => 0,
            };
            self.send_media_state(None).await?;
            self.send_now_playing().await?;
            if player != 0 {
                self.pairing
                    .diagnostics
                    .player
                    .store(player, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    fn queue_media_command(&mut self, command: MediaCommand, seek: Option<Weak<()>>) -> bool {
        let expires = Instant::now()
            + if seek.is_some() {
                Duration::from_millis(500)
            } else {
                MEDIA_LIFETIME
            };
        let queue = self.media_commands.get_or_insert_with(|| {
            MediaCommands::start(
                self.input.clone(),
                Arc::downgrade(&self.pairing),
                self.connection_number,
                self.role.clone(),
            )
        });
        let is_input = !matches!(command, MediaCommand::ReadVolume(_));
        let next_volume = match &command {
            MediaCommand::SetVolume(pending) => Some(pending.clone()),
            _ => None,
        };
        // Under sustained stalls, bound the pending work and avoid replaying
        // old presses once the browser starts responding again.
        if queue
            .sender
            .try_send(QueuedMediaCommand {
                command,
                expires,
                seek,
            })
            .is_err()
        {
            return false;
        }
        queue.pending_volume = next_volume;
        if is_input && self.remote_started() {
            self.record_input();
        }
        true
    }

    fn queue_volume(&mut self, level: f64) -> bool {
        let update = (level, Instant::now() + MEDIA_LIFETIME);
        // A fast slider can outrun the OS mixer. Replace only an unconsumed
        // adjacent value, never a value before a read, a mute or another key.
        if let Some(slot) = self
            .media_commands
            .as_ref()
            .and_then(|queue| queue.pending_volume.as_ref())
        {
            if let Some(pending) = slot.lock().unwrap().as_mut() {
                *pending = update;
                return true;
            }
        }
        self.queue_media_command(
            MediaCommand::SetVolume(Arc::new(Mutex::new(Some(update)))),
            None,
        )
    }

    fn queue_playback_action(&mut self, action: PlaybackAction, seek: Option<Weak<()>>) {
        if matches!(
            action,
            PlaybackAction::SetCaptions(_) | PlaybackAction::ToggleCaptions
        ) {
            self.pairing.milestone(
                self.connection_number,
                if self.playback.is_some() {
                    "Subtitle request received"
                } else {
                    "Subtitle request without an active player"
                },
            );
        }
        let Some(playback) = self.playback else {
            return;
        };
        self.queue_media_command(MediaCommand::Playback(playback.source, action), seek);
    }

    pub(crate) fn seek_deadline(&self) -> Option<Instant> {
        self.seek_hold
            .as_ref()
            .map(|hold| hold.next.min(hold.expires))
    }

    pub(crate) fn repeat_seek(&mut self) {
        let now = Instant::now();
        let Some(hold) = &mut self.seek_hold else {
            return;
        };
        if now >= hold.expires || !self.input.playback_enabled() {
            self.seek_hold = None;
            return;
        }
        hold.next = now + Duration::from_millis(500);
        let action = hold.action;
        let seek = Arc::downgrade(&hold.active);
        self.queue_playback_action(action, Some(seek));
    }

    fn update_keyboard(&mut self, focus: Option<u64>) {
        if self.keyboard.as_ref().map(|keyboard| keyboard.field) != focus {
            let controller = self
                .controller
                .expect("keyboard is only available after verification");
            let mut fields = self.pairing.keyboard_fields.lock().unwrap();
            if let Some(old) = self.keyboard.take() {
                fields.remove(&(controller, old.id));
            }
            self.keyboard = focus.map(KeyboardSession::new);
            if let Some(keyboard) = &self.keyboard {
                fields.insert(
                    (controller, keyboard.id),
                    (self.role.clone(), KeyboardField::new(keyboard.field)),
                );
            }
        }
    }

    pub(crate) fn keyboard_deadline(&self) -> Option<Instant> {
        (self.watches_keyboard_focus() && !self.has_keyboard_probe())
            .then_some(self.next_keyboard_probe)
    }

    pub(crate) fn queue_keyboard_probe(&mut self) {
        if self.keyboard_probes.is_empty() {
            // An inline _tiStart query counts as the first focus check.
            self.next_keyboard_probe = Instant::now() + Duration::from_millis(250);
            let input = self.input.clone();
            self.keyboard_probes
                .spawn_blocking(move || input.focused_text_field());
        }
    }

    pub(crate) fn has_keyboard_probe(&self) -> bool {
        !self.keyboard_probes.is_empty()
    }

    pub(crate) async fn keyboard_probe_result(&mut self) -> Option<u64> {
        self.keyboard_probes.join_next().await?.ok().flatten()
    }

    pub(crate) async fn publish_keyboard_focus(&mut self, focus: Option<u64>) -> Result<()> {
        if !self.watches_keyboard_focus() {
            return Ok(());
        }
        // A busy app can miss one Accessibility query. Keep the session UUID
        // through that gap so a valid edit can still target the same field.
        if focus.is_none() && self.keyboard.is_some() && !self.focus_missing {
            self.focus_missing = true;
            return Ok(());
        }
        self.focus_missing = false;
        if self.keyboard.as_ref().map(|keyboard| keyboard.field) != focus {
            if self.keyboard.is_some() {
                self.send_event("_tiStopped", None, None).await?;
            }
            self.update_keyboard(focus);
            if let Some(keyboard) = &self.keyboard {
                let payload = keyboard.focus_payload();
                self.send_event("_tiStarted", None, Some(payload)).await?;
                if matches!(
                    self.keyboard_edit_scope,
                    Some(KeyboardEditScope::FirstField)
                ) {
                    self.keyboard_edit_scope = self
                        .keyboard
                        .as_ref()
                        .map(|field| KeyboardEditScope::Field(field.id));
                }
                self.pairing
                    .diagnostics
                    .keyboard_focuses
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    async fn type_text(&mut self, content: &Value, message: &Value) {
        let diagnostics = &self.pairing.diagnostics;
        diagnostics
            .keyboard_messages
            .fetch_add(1, Ordering::Relaxed);
        let version = content
            .get("_tiV")
            .or_else(|| message.get("_tiV"))
            .and_then(Value::as_int);
        *diagnostics.keyboard_version.lock().unwrap() = version;
        let edit = match KeyboardSession::text_edit(content, message, version) {
            Ok(edit) => edit,
            Err(error) => {
                diagnostics.keyboard_failures[error as usize].fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        diagnostics.keyboard_edits.fetch_add(1, Ordering::Relaxed);
        if edit.marked.is_some() {
            diagnostics
                .keyboard_composition_updates
                .fetch_add(1, Ordering::Relaxed);
        }
        if edit.suggestion.is_some() {
            diagnostics
                .keyboard_suggestions
                .fetch_add(1, Ordering::Relaxed);
        }
        let target = match edit.target {
            Some(target) => target,
            None => {
                // Only the connection that started the keyboard can supply a
                // target implicitly. Keep the original offer even after focus
                // changes: a delayed edit cannot fall through to another field.
                diagnostics
                    .keyboard_session_edits
                    .fetch_add(1, Ordering::Relaxed);
                let Some(target) = self.keyboard.as_ref().map(|keyboard| keyboard.id).filter(|id| {
                    matches!(self.keyboard_edit_scope, Some(KeyboardEditScope::Field(armed)) if armed == *id)
                }) else {
                    diagnostics.keyboard_scope_rejections.fetch_add(1, Ordering::Relaxed);
                    return;
                };
                target
            }
        };
        let controller = self
            .controller
            .expect("keyboard is only available after verification");
        // A separate connection can name a field from the same pairing if it
        // supplies the UUID explicitly.
        let pairing = self.pairing.clone();
        let input = self.input.clone();
        let sender = self.role.clone();
        let applied = tokio::task::spawn_blocking(move || {
            let (field, keystrokes) = {
                let mut fields = pairing.keyboard_fields.lock().unwrap();
                let Some((owner, field)) = fields.get_mut(&(controller, target)) else {
                    return false;
                };
                // A handover changes roles before the old task can run park().
                if !can_deliver(&sender) || !can_deliver(owner) {
                    return false;
                }
                pairing
                    .diagnostics
                    .keyboard_matched
                    .fetch_add(1, Ordering::Relaxed);
                let Some(keystrokes) = field.apply(edit) else {
                    return false;
                };
                (field.id, keystrokes)
            };
            match keystrokes {
                KeyboardInput::Clear => input.clear_text(field),
                KeyboardInput::Suggestion(suggestion, following) => {
                    input.accept_suggestion(field, &suggestion.typed, &suggestion.word, &following)
                }
                KeyboardInput::Text {
                    backspaces,
                    deletes,
                    text,
                } => input.type_text(field, backspaces, deletes, &text),
            }
        })
        .await
        .unwrap_or(false);
        if applied {
            diagnostics.keyboard_posted.fetch_add(1, Ordering::Relaxed);
            if self.remote_started() {
                self.record_input();
            }
        }
    }

    fn system_info(&self) -> Value {
        let mac = self.pairing.mac.map(|byte| format!("{byte:02X}")).join(":");
        let mut fields = vec![
            Value::kv("_sf", Value::Int(65536)),
            Value::kv("_cf", Value::Int(512)),
            Value::kv("_i", Value::str(&hex::encode_upper(self.pairing.mac))),
            Value::kv("_pubID", Value::str(&mac)),
            Value::kv("_spID", Value::str(&self.pairing.identifier)),
            // This is the UUID advertised as UniqueIdentifier in the MediaRemote TXT record.
            Value::kv("_mrID", Value::str(&self.pairing.identifier)),
            Value::kv("_stA", Value::Array(vec![Value::str(REMOTE_SERVICE)])),
            Value::kv("_sv", Value::str(SOURCE_VERSION)),
            Value::kv("model", Value::str(DEVICE_MODEL)),
            Value::kv("name", Value::str(&self.device_name)),
        ];
        // A relay has its own advertised LAN port, which the backend cannot
        // know. On the direct LAN connection, report the actual receiver port.
        if let Some(port) = self.advertised_port {
            fields.push(Value::kv("_lP", Value::Int(u64::from(port))));
        }
        Value::dict(fields)
    }

    async fn handle_hid_command(
        &mut self,
        content: &Value,
        xid: Option<&Value>,
        modern: bool,
    ) -> Result<()> {
        let (command_key, state_key) = if modern {
            ("HIDCommand", "HIDButtonState")
        } else {
            ("_hidC", "_hBtS")
        };
        let Some(button) = content
            .get(command_key)
            .and_then(Value::as_int)
            .and_then(hid_command_name)
        else {
            return Ok(());
        };
        // These TV system actions have no desktop binding. A background
        // wake notification alone must not take ownership of Remote.
        let state = content.get(state_key).and_then(Value::as_int);
        if matches!(button, "siri" | "screensaver" | "sleep" | "wake" | "power") {
            if state == Some(2) && *self.role.borrow() == Role::Active {
                self.input.button(button);
            }
            return Ok(());
        }
        match state {
            Some(1) if button == "select" && self.mode == TrackpadMode::Mouse => {
                if self.touch.is_none() && self.claim_remote(false) {
                    let started = Instant::now();
                    let count = self.click_count(TapTime {
                        received: started,
                        phone_ns: None,
                    });
                    self.select_pressed
                        .get_or_insert(SelectPress::Down { started, count });
                    self.record_input();
                }
                return Ok(());
            }
            Some(2) if self.claim_remote(false) => {}
            _ => return Ok(()),
        }
        self.user_interacted = true;
        self.record_input();
        if button == "menu" {
            self.pairing
                .diagnostics
                .back_presses
                .fetch_add(1, Ordering::Relaxed);
        }
        if button == "select" {
            let now = Instant::now();
            let press = self.select_pressed.take();
            if self.mode == TrackpadMode::Direction || self.touch.is_none() {
                let time = TapTime {
                    received: now,
                    phone_ns: None,
                };
                match press {
                    Some(SelectPress::Consumed) => self.suppress_click_echo(now),
                    Some(SelectPress::Dragging(_)) => {
                        self.input.end_drag();
                        self.suppress_click_echo(now);
                    }
                    Some(SelectPress::Down { started, count: 1 })
                        if now - started >= RIGHT_CLICK_HOLD =>
                    {
                        self.right_click();
                        self.suppress_click_echo(now);
                    }
                    Some(SelectPress::Down { count, .. }) => self.select(None, time, Some(count)),
                    None => self.select(None, time, None),
                }
            }
        } else if button == "guide"
            && self
                .playback
                .is_some_and(|p| p.source == VideoSource::Jellyfin)
        {
            if self.playback.is_some_and(|p| p.library_available) {
                self.queue_playback_action(PlaybackAction::OpenLibrary, None);
            }
        } else if matches!(button, "volume_up" | "volume_down" | "mute")
            || matches!(button, "play_pause" | "home") && self.input.playback_enabled()
        {
            if !self.queue_media_command(MediaCommand::Button(button), None) {
                return Ok(());
            }
        } else {
            self.input.button(button);
        }
        match button {
            "volume_up" | "volume_down" => {
                let step = if button == "volume_up" {
                    1.0 / 16.0
                } else {
                    -1.0 / 16.0
                };
                self.volume = (self.volume + step).clamp(0.0, 1.0);
                self.muted = false;
                self.send_media_state(xid).await?;
            }
            "mute" => {
                self.muted = !self.muted;
                self.send_media_state(xid).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn send_media_state(&mut self, xid: Option<&Value>) -> Result<()> {
        let events = self.media_events(xid);
        self.send_messages(&events).await
    }

    fn media_events(&mut self, xid: Option<&Value>) -> [Value; 2] {
        let status = Value::dict(vec![
            Value::kv(
                "MediaControlFlags",
                Value::Int(remote_media::flags(self.advertised)),
            ),
            Value::kv("Muted", Value::Bool(self.muted)),
        ]);
        [
            self.event("MediaControlStatus", xid, Some(status)),
            self.event("_iMC", xid, Some(self.legacy_media_flags())),
        ]
    }

    fn reset_buttons(&mut self) {
        self.user_interacted = false;
        self.button_offer = None;
        self.advertised = remote_media::advertised(self.playback, JellyfinButtons::default());
    }

    async fn send_guide(&mut self, available: bool) -> Result<()> {
        let content = Value::dict(vec![Value::kv("GuideSupportedKey", Value::Bool(available))]);
        self.send_event("SupportedActions", None, Some(content))
            .await
    }

    fn media_flags(&self) -> Value {
        Value::dict(vec![Value::kv(
            "MediaControlFlags",
            Value::Int(remote_media::flags(self.advertised)),
        )])
    }

    fn legacy_media_flags(&self) -> Value {
        Value::dict(vec![Value::kv(
            "_mcF",
            Value::Int(remote_media::flags(self.advertised)),
        )])
    }

    async fn send_now_playing(&mut self) -> Result<()> {
        self.send_event(
            "NowPlayingInfo",
            None,
            Some(remote_media::now_playing(self.advertised)),
        )
        .await
    }

    async fn handle_media_control(
        &mut self,
        xid: Option<&Value>,
        content: &Value,
        is_event: bool,
        modern: bool,
    ) -> Result<()> {
        let volume_key = if modern { "MessageKeyVolume" } else { "_vol" };
        let command = content
            .get("MediaControlCommand")
            .or_else(|| content.get("_mcc"))
            .and_then(Value::as_int);
        let response = match command {
            Some(1 | 2) => {
                let action = if command == Some(1) {
                    PlaybackAction::Play
                } else {
                    PlaybackAction::Pause
                };
                self.queue_playback_action(action, None);
                None
            }
            Some(3)
                if self
                    .playback
                    .is_some_and(|p| p.source == VideoSource::Jellyfin && p.intro_available) =>
            {
                self.queue_playback_action(PlaybackAction::SkipIntro, None);
                None
            }
            Some(5) if !is_event => {
                let (reply, result) = tokio::sync::oneshot::channel();
                self.queue_media_command(MediaCommand::ReadVolume(reply), None);
                let volume = tokio::time::timeout(Duration::from_millis(100), result)
                    .await
                    .ok()
                    .and_then(|result| result.ok())
                    .flatten()
                    .unwrap_or(if self.muted { 0.0 } else { self.volume });
                Some(Value::dict(vec![Value::kv(
                    volume_key,
                    Value::Double(volume),
                )]))
            }
            Some(6) => {
                if let Some(volume) = content
                    .get(volume_key)
                    .or_else(|| content.get("_vol"))
                    .and_then(Value::as_float)
                    .filter(|v| v.is_finite())
                {
                    let volume = volume.clamp(0.0, 1.0);
                    if self.queue_volume(volume) {
                        self.volume = volume;
                        self.muted = false;
                    }
                }
                None
            }
            Some(7) => {
                if let Some(seconds) = content
                    .get("_skpS")
                    .or_else(|| content.get("MessageKeySkipSeconds"))
                    .and_then(Value::as_float)
                    .filter(|seconds| seconds.is_finite() && *seconds != 0.0)
                {
                    self.pairing
                        .diagnostics
                        .native_skips
                        .fetch_add(1, Ordering::Relaxed);
                    let action = if seconds > 0.0 {
                        PlaybackAction::SkipForward
                    } else {
                        PlaybackAction::SkipBackward
                    };
                    self.queue_playback_action(action, None);
                }
                None
            }
            Some(8 | 10) if self.playback.is_some() => {
                let action = if command == Some(8) {
                    PlaybackAction::SkipForward
                } else {
                    PlaybackAction::SkipBackward
                };
                let now = Instant::now();
                self.seek_hold = Some(SeekHold {
                    action,
                    next: now + Duration::from_millis(500),
                    expires: now + Duration::from_secs(8),
                    active: Arc::new(()),
                });
                self.queue_playback_action(action, None);
                None
            }
            Some(9 | 11) => {
                self.seek_hold = None;
                None
            }
            Some(12) => Some(Value::dict(vec![Value::kv(
                "_cse",
                Value::Bool(
                    self.advertised
                        .and_then(|state| state.captions)
                        .unwrap_or(false),
                ),
            )])),
            Some(13) => {
                if let Some(action) = caption_action(content) {
                    self.queue_playback_action(action, None);
                }
                None
            }
            _ => None,
        };
        if !is_event {
            self.send_response(xid, response, Some(0)).await?;
        }
        Ok(())
    }

    fn record_input(&mut self) {
        self.start_remote();
        if self.remote == RemoteState::Connected {
            self.pairing
                .milestone(self.connection_number, "First input");
            self.pairing.remote_received_input();
            self.remote = RemoteState::ReceivingInput;
        }
    }

    fn claim_remote(&self, explicit_start: bool) -> bool {
        if *self.role.borrow() == Role::Active {
            return true;
        }
        self.pairing.claim_remote(
            self.controller.expect("encrypted connection was verified"),
            self.connection_number,
            explicit_start,
        )
    }

    // Keep the cipher and its nonces intact. A parked socket cannot keep
    // dragging, seek in the background or retain a live keyboard field.
    pub(crate) fn park(&mut self) {
        self.reset_input();
        self.playback = None;
        self.reset_buttons();
        self.stop_remote();
        self.remote = RemoteState::Closed;
    }

    fn reset_input(&mut self) {
        self.keyboard_probes = JoinSet::new();
        self.next_keyboard_probe = Instant::now();
        self.keyboard_edit_scope = None;
        self.focus_missing = false;
        self.update_keyboard(None);
        self.clear_touch();
        self.seek_hold = None;
        self.media_commands = None;
        self.last_click = None;
        self.suppress_select_until = None;
    }

    fn start_remote(&mut self) {
        if !self.remote_started() {
            if let Some(verified_at) = self.verified_at.take() {
                *self.pairing.diagnostics.last_open_ms.lock().unwrap() =
                    Some(verified_at.elapsed().as_millis());
            } else {
                self.pairing
                    .diagnostics
                    .warm_reopens
                    .fetch_add(1, Ordering::Relaxed);
            }
            self.pairing
                .milestone(self.connection_number, "Remote started");
            self.pairing.remote_started();
            self.remote = RemoteState::Connected;
        }
    }

    fn stop_remote(&mut self) {
        if self.remote_started() {
            self.pairing
                .remote_stopped(self.remote == RemoteState::ReceivingInput);
            self.pairing
                .milestone(self.connection_number, "Remote stopped");
            self.remote = RemoteState::Closed;
        }
    }

    fn select(&mut self, touch_started: Option<Instant>, time: TapTime, count: Option<u8>) {
        let from_touch = touch_started.is_some();
        let source = if from_touch { 1 } else { 2 };
        if !from_touch
            && self
                .suppress_select_until
                .is_some_and(|until| time.received < until)
        {
            return;
        }
        // A physical tap can arrive as both Touch End and HID Select. Only
        // consume one echo, leaving the next touch or button tap eligible.
        if let Some(last) = &mut self.last_click {
            if last.sources & source == 0
                && !touch_started.is_some_and(|start| start >= last.time.received)
                && time.follows(last.time, SELECT_ECHO_WINDOW)
            {
                last.sources |= source;
                return;
            }
        }
        let count = count.unwrap_or_else(|| self.click_count(time));
        self.last_click = Some(Click {
            time,
            sources: source,
            count,
        });
        match (self.mode, count) {
            (TrackpadMode::Direction, _) => self.input.button("select"),
            (TrackpadMode::Mouse, 3) => {
                self.input.triple_click();
                self.pairing
                    .diagnostics
                    .triple_clicks
                    .fetch_add(1, Ordering::Relaxed);
            }
            (TrackpadMode::Mouse, 2) => {
                self.input.double_click();
                self.pairing
                    .diagnostics
                    .double_clicks
                    .fetch_add(1, Ordering::Relaxed);
            }
            (TrackpadMode::Mouse, _) => self.input.click(),
        }
    }

    fn click_count(&self, time: TapTime) -> u8 {
        self.last_click
            .as_ref()
            .filter(|last| {
                self.mode == TrackpadMode::Mouse
                    && last.count < 3
                    && time.follows(last.time, MULTI_TAP_WINDOW)
            })
            .map_or(1, |last| last.count + 1)
    }

    fn suppress_click_echo(&mut self, now: Instant) {
        self.last_click = None;
        self.suppress_select_until = Some(now + SELECT_ECHO_WINDOW);
    }

    fn right_click(&self) {
        self.input.right_click();
        self.pairing
            .diagnostics
            .right_clicks
            .fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn touch_deadline(&self) -> Option<Instant> {
        match self.select_pressed {
            Some(SelectPress::Down { started, count }) => {
                return select_hold(count).map(|hold| started + hold)
            }
            Some(SelectPress::Dragging(started)) => return Some(started + DRAG_IDLE_LIMIT),
            _ => {}
        }
        let touch = self.touch.as_ref()?;
        if touch.edge.is_some() {
            None
        } else if touch.dragging {
            Some(touch.updated + DRAG_IDLE_LIMIT)
        } else if touch.drag_pending() {
            Some(touch.started.received + DRAG_HOLD)
        } else if self.mode == TrackpadMode::Mouse && touch.can_right_click() {
            Some(touch.started.received + RIGHT_CLICK_HOLD)
        } else {
            None
        }
    }

    pub(crate) fn touch_timer(&mut self) {
        if let Some(SelectPress::Down { count, .. }) = self.select_pressed {
            self.select_pressed = Some(if count == 2 && self.input.start_drag() {
                SelectPress::Dragging(Instant::now())
            } else {
                if count == 1 {
                    self.right_click();
                }
                SelectPress::Consumed
            });
        } else if matches!(self.select_pressed, Some(SelectPress::Dragging(_)))
            || self.touch.as_ref().is_some_and(|touch| touch.dragging)
        {
            self.clear_touch();
        } else if let Some(touch) = &mut self.touch {
            if touch.drag_pending() {
                touch.start_drag(self.input.as_ref());
            } else {
                touch.right_clicked = true;
                self.right_click();
            }
        }
    }

    fn clear_touch(&mut self) {
        let button_drag = matches!(self.select_pressed.take(), Some(SelectPress::Dragging(_)));
        let touch = self.touch.take();
        let dragging = button_drag || touch.as_ref().is_some_and(|touch| touch.dragging);
        if dragging {
            self.input.end_drag();
        }
        if dragging || touch.is_some_and(|touch| touch.edge.is_some()) {
            self.suppress_click_echo(Instant::now());
        }
    }

    fn handle_touch(&mut self, content: &Value, modern: bool) {
        let (phase_key, x_key, y_key) = if modern {
            ("TouchPhase", "CoordinateX", "CoordinateY")
        } else {
            ("_tPh", "_cx", "_cy")
        };
        let phase = match (modern, content.get(phase_key).and_then(Value::as_int)) {
            (_, Some(1)) => TouchPhase::Began,
            (true, Some(2 | 5)) | (false, Some(2 | 3)) => TouchPhase::Moved,
            (true, Some(3)) | (false, Some(4)) => TouchPhase::Ended,
            (true, Some(4)) => TouchPhase::Cancelled,
            _ => return,
        };
        if phase == TouchPhase::Cancelled {
            self.clear_touch();
            return;
        }
        let coordinate = |key| {
            content
                .get(key)
                .and_then(Value::as_float)
                .filter(|value| value.is_finite() && (-4000.0..=4000.0).contains(value))
        };
        let point = coordinate(x_key).zip(coordinate(y_key)).or_else(|| {
            // A lift can omit coordinates. The last reported touch position
            // still determines whether this gesture was a tap or a drag.
            (phase == TouchPhase::Ended)
                .then(|| self.touch.as_ref().map(|touch| touch.last))
                .flatten()
        });
        let Some(point) = point else {
            return;
        };
        // A late move or lift cannot begin a gesture or own the next UI.
        if (phase != TouchPhase::Began && self.touch.is_none()) || !self.claim_remote(false) {
            return;
        }
        self.record_input();
        let (x, y) = point;
        let now = Instant::now();
        let time = TapTime {
            received: now,
            phone_ns: content
                .get(if modern { "Nanoseconds" } else { "_ns" })
                .and_then(Value::as_int)
                .filter(|value| *value != 0),
        };
        match phase {
            TouchPhase::Began => {
                self.user_interacted = true;
                // A touch stream takes over from the Select button so the
                // same physical hold cannot trigger a second right click.
                let press = self.select_pressed.take();
                if self.touch.is_some() {
                    self.clear_touch();
                }
                let dragging = matches!(press, Some(SelectPress::Dragging(_)));
                let right_clicked = matches!(press, Some(SelectPress::Consumed));
                let controls = self.pairing.controls();
                let edge = self.mode == TrackpadMode::Mouse
                    && !dragging
                    && !right_clicked
                    && controls.in_scroll_strip(x, self.touch_width);
                self.touch = Some(ActiveTouch {
                    swipe: Swipe {
                        acceleration: controls.pointer_acceleration,
                        last: time,
                        velocity: 0.0,
                    },
                    origin: point,
                    last: point,
                    started: time,
                    updated: now,
                    distance: 0.0,
                    click_count: self.click_count(time),
                    drag_attempted: false,
                    dragging,
                    right_clicked,
                    edge: edge.then_some(EdgeGesture::Pending),
                });
            }
            TouchPhase::Moved | TouchPhase::Ended => {
                let Some(touch) = &mut self.touch else {
                    return;
                };
                if let Some(edge) = touch.edge {
                    let dx = (x - touch.last.0) * DEFAULT_TOUCH_SIZE / self.touch_width;
                    let dy = (y.clamp(0.0, self.touch_height)
                        - touch.last.1.clamp(0.0, self.touch_height))
                        * DEFAULT_TOUCH_SIZE
                        / self.touch_height;
                    let gesture = edge.resolve(
                        dx,
                        dy,
                        edge == EdgeGesture::Pending
                            && self.pairing.controls().in_scroll_strip(x, self.touch_width),
                    );
                    match gesture {
                        EdgeGesture::Pending => {} // Accumulate motion from the original point.
                        EdgeGesture::Pointer => {
                            if point != touch.last {
                                let (dx, dy) = (x - touch.last.0, y - touch.last.1);
                                touch.swipe.move_pointer(
                                    self.input.as_ref(),
                                    (dx, dy),
                                    (self.touch_width, self.touch_height),
                                    time,
                                );
                            }
                        }
                        EdgeGesture::Scroll => {
                            if edge == EdgeGesture::Pending {
                                self.pairing
                                    .diagnostics
                                    .scroll_gestures
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                            if dy != 0.0 {
                                self.input.scroll_vertical(dy);
                            }
                        }
                    }
                    touch.edge = Some(gesture);
                    if gesture != EdgeGesture::Pending {
                        touch.last = point;
                    }
                    if phase == TouchPhase::Ended {
                        self.clear_touch();
                    }
                    return;
                }
                let dx = x - touch.origin.0;
                let dy = y - touch.origin.1;
                let distance = dx.abs().max(dy.abs());
                touch.distance = touch.distance.max(distance);
                touch.updated = now;
                let elapsed = time.elapsed_since(touch.started);
                let mut previous = touch.last;
                if touch.drag_pending() {
                    if elapsed >= DRAG_HOLD
                        && (phase == TouchPhase::Moved || touch.distance >= TAP_MAX_DISTANCE)
                    {
                        touch.start_drag(self.input.as_ref());
                    } else if touch.distance >= TAP_MAX_DISTANCE {
                        // A quick swipe after a tap is still pointer movement.
                        touch.drag_attempted = true;
                        previous = touch.origin;
                    }
                }
                let right_click = self.mode == TrackpadMode::Mouse
                    && elapsed >= RIGHT_CLICK_HOLD
                    && touch.can_right_click();
                if right_click {
                    touch.right_clicked = true;
                }
                // While the second contact is still deciding between a tap,
                // a hold, and a swipe, keep the cursor on its original target.
                if !touch.drag_pending() && point != previous {
                    let (dx, dy) = (x - previous.0, y - previous.1);
                    if touch.dragging {
                        self.input.move_drag(dx, dy);
                    } else if self.mode == TrackpadMode::Mouse
                        && !touch.right_clicked
                        && (phase == TouchPhase::Moved || touch.distance >= TAP_MAX_DISTANCE)
                    {
                        touch.swipe.move_pointer(
                            self.input.as_ref(),
                            (dx, dy),
                            (self.touch_width, self.touch_height),
                            time,
                        );
                    }
                }
                if phase == TouchPhase::Moved {
                    touch.last = point;
                    if right_click {
                        self.right_click();
                    }
                    return;
                }
                let touch = self.touch.take().unwrap();
                if touch.dragging {
                    self.input.end_drag();
                    self.suppress_click_echo(now);
                } else if touch.right_clicked {
                    if right_click {
                        self.right_click();
                    }
                    self.suppress_click_echo(now);
                } else if touch.distance < TAP_MAX_DISTANCE
                    && !touch.drag_attempted
                    && (self.mode == TrackpadMode::Direction || elapsed < RIGHT_CLICK_HOLD)
                {
                    self.select(Some(touch.started.received), time, Some(touch.click_count));
                } else if self.mode == TrackpadMode::Direction && distance >= SWIPE_MIN_DISTANCE {
                    let button = if dx.abs() > dy.abs() {
                        if dx > 0.0 {
                            "right"
                        } else {
                            "left"
                        }
                    } else if dy > 0.0 {
                        "down"
                    } else {
                        "up"
                    };
                    self.input.button(button);
                } else if self.mode == TrackpadMode::Mouse {
                    self.last_click = None;
                }
            }
            TouchPhase::Cancelled => unreachable!(),
        }
    }
}

impl Drop for CompanionSession {
    fn drop(&mut self) {
        // Blocking workers can still hold a role after an unexpected EOF.
        let previous = self.role.send_replace(Role::Retired);
        // A clean stop clears the offer. A handover parks the old socket.
        // If the active client vanishes just after new buttons, fail closed
        // so the next connection will not immediately repeat the experiment.
        if let Some((sent, selected)) = self.button_offer {
            if sent.elapsed() <= BUTTON_DISCONNECT_WINDOW
                && previous == Role::Active
                && !*self.pairing.suspended.borrow()
            {
                self.pairing.pause_buttons(self.connection_number, selected);
            }
        }
        self.clear_touch();
        self.stop_remote();
        self.pairing
            .milestone(self.connection_number, "Socket closed");
        self.update_keyboard(None);
        if let Some(controller) = self.controller {
            self.pairing
                .release_remote(controller, self.connection_number);
        }
    }
}

type Tlv = std::collections::BTreeMap<u8, Vec<u8>>;

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a [u8]> {
    value
        .get(key)
        .and_then(Value::as_bytes)
        .ok_or_else(|| Error::Protocol(format!("missing {key}")))
}

fn tlv_field(data: &Tlv, tag: u8) -> Result<&[u8]> {
    data.get(&tag)
        .map(Vec::as_slice)
        .ok_or_else(|| Error::Protocol(format!("missing pairing field {tag}")))
}

fn controller_id(data: &Tlv) -> Result<&[u8]> {
    let id = tlv_field(data, tags::IDENTIFIER)?;
    if id.is_empty() || id.len() > 256 {
        return Err(Error::Protocol("invalid controller identifier".into()));
    }
    Ok(id)
}

fn check_signature(key: &VerifyingKey, data: &Tlv, message: &[u8]) -> Result<()> {
    let signature = Signature::from_slice(tlv_field(data, tags::SIGNATURE)?)
        .map_err(|_| Error::Protocol("invalid controller signature".into()))?;
    key.verify_strict(message, &signature)
        .map_err(|_| Error::Protocol("controller signature verification failed".into()))
}

fn verification_cipher(shared: &[u8; 32]) -> Result<CompanionCipher> {
    let key = hkdf_expand(
        "Pair-Verify-Encrypt-Salt",
        "Pair-Verify-Encrypt-Info",
        shared,
    );
    CompanionCipher::new(&key, &key, 8)
}

fn awake() -> Value {
    Value::dict(vec![Value::kv("state", Value::Int(3))])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc as blocking;
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::timeout;

    #[test]
    fn pointer_speed_tracks_phone_time_not_network_packet_spacing() {
        use PointerAcceleration::{Adaptive, Fast, Off};
        let received = Instant::now();
        // All packets reach the Mac at once. Vary only the iPhone times.
        let time = |ms: u64| TapTime {
            received,
            phone_ns: Some((1 + ms) * 1_000_000),
        };
        let replay = |acceleration, duration, frames, span| {
            let mut swipe = Swipe {
                acceleration,
                last: time(0),
                velocity: 0.0,
            };
            let dx = 700.0 / frames as f64;
            (1..=frames)
                .map(|i| {
                    let extra =
                        swipe.extra_span((dx, 0.), (1000., 1000.), time(i * duration / frames));
                    0.8 * dx * (1. + span * extra)
                })
                .sum::<f64>()
        };
        let slow = replay(Adaptive, 2000, 100u64, 5120.);
        let normal = replay(Adaptive, 500, 30, 5120.);
        let fast = replay(Adaptive, 170, 10, 5120.);
        assert!((slow - 560.).abs() < 0.01);
        // A deliberate slow sweep should still have the same sensitivity
        // on a wide desktop. Even a flick should cover well under half of it.
        assert!((replay(Adaptive, 800, 40, 5120.) - slow).abs() < 0.01);
        assert!((600.0..700.0).contains(&normal));
        assert!((1700.0..1900.0).contains(&fast));
        assert!(replay(Adaptive, 100, 6, 5120.) < 1900.0);
        assert!(replay(Adaptive, 170, 10, 1920.) < fast);
        assert!(replay(Fast, 170, 10, 5120.) > 5120.);
        assert_eq!(replay(Off, 170, 10, 5120.), 560.);
        for samples in [1, 5, 20] {
            assert!((replay(Adaptive, 170, samples, 5120.) / fast - 1.).abs() < 0.1);
        }
    }

    #[test]
    fn slow_corrections_and_pauses_drop_the_boost_without_phone_timestamps() {
        let start = Instant::now();
        let time = |ms| TapTime {
            received: start + Duration::from_millis(ms),
            phone_ns: None,
        };
        let mut swipe = Swipe {
            acceleration: PointerAcceleration::Adaptive,
            last: time(0),
            velocity: 0.0,
        };
        let size = (400., 500.);
        assert!(swipe.extra_span((-55., 0.), size, time(16)) > 0.);
        assert_eq!(swipe.extra_span((1., 0.), size, time(32)), 0.);
        assert!(swipe.extra_span((0., 70.), size, time(48)) > 0.);
        assert_eq!(swipe.extra_span((0., 70.), size, time(600)), 0.);
        assert_eq!(swipe.extra_span((0., 0.), size, time(600)), 0.);
    }

    struct SlowPlayback {
        received: mpsc::UnboundedSender<&'static str>,
        resume: Mutex<blocking::Receiver<()>>,
    }

    impl RemoteInput for SlowPlayback {
        fn button(&self, _: &str) {
            self.received.send("button").unwrap();
        }

        fn move_pointer(&self, dx: f64, dy: f64) {
            assert_eq!((dx, dy), (70.0, 0.0));
            self.received.send("pointer").unwrap();
        }

        fn click(&self) {
            self.received.send("click").unwrap();
        }

        fn right_click(&self) {
            self.received.send("right click").unwrap();
        }

        fn playback_enabled(&self) -> bool {
            true
        }

        fn playback_action(&self, _: VideoSource, action: PlaybackAction) -> bool {
            assert_eq!(action, PlaybackAction::SkipForward);
            self.received.send("seek").unwrap();
            self.resume.lock().unwrap().recv().is_ok()
        }
    }

    #[test]
    fn replacing_a_session_discards_media_already_submitted_to_the_blocking_pool() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (received, mut events) = mpsc::unbounded_channel();
            let directory = tempfile::tempdir().unwrap();
            let (mut session, _) = CompanionSession::new(
                tokio::io::sink(),
                Arc::new(SlowPlayback {
                    received,
                    resume: Mutex::new(blocking::channel().1),
                }),
                Arc::new(PairingState::open(directory.path()).unwrap()),
                "test".into(),
                TrackpadMode::Mouse,
                Endpoint::Direct(None),
            );
            session.register_controller([1; 32]);
            assert!(session.claim_remote(true));
            let (release, gate) = blocking::channel();
            let wait = Duration::from_secs(2);
            tokio::task::spawn_blocking(move || gate.recv_timeout(wait).unwrap());
            assert!(session.queue_media_command(MediaCommand::Button("mute"), None));
            let sender = &session.media_commands.as_ref().unwrap().sender;
            timeout(wait, async {
                while sender.capacity() < sender.max_capacity() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            session.reset_input();
            // Keep the async scheduler stopped until the blocking worker
            // drains the previous queue. The socket itself stays active.
            let (done, drained) = blocking::channel();
            tokio::task::spawn_blocking(move || done.send(()).unwrap());
            release.send(()).unwrap();
            drained.recv_timeout(wait).unwrap();
            assert!(
                events.try_recv().is_err(),
                "old media command was delivered"
            );
            assert!(session.queue_media_command(MediaCommand::Button("mute"), None));
            assert_eq!(timeout(wait, events.recv()).await.unwrap(), Some("button"));
        });
    }

    #[tokio::test]
    async fn volume_writes_preserve_the_last_slider_value_and_do_not_block_motion() {
        struct Volume {
            log: mpsc::UnboundedSender<String>,
            resume: Mutex<blocking::Receiver<()>>,
        }
        impl RemoteInput for Volume {
            fn button(&self, name: &str) {
                self.log.send(name.to_owned()).unwrap();
            }
            fn move_pointer(&self, _: f64, _: f64) {
                self.button("motion");
            }
            fn click(&self) {}
            fn playback_enabled(&self) -> bool {
                true
            }
            fn volume(&self) -> Option<f64> {
                self.button("read");
                Some(0.3)
            }
            fn set_volume(&self, value: f64) {
                self.button(&format!("{value}"));
                if value == 0.25 {
                    self.resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(1))
                        .expect("a blocked volume write stalled input");
                }
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let pairing = Arc::new(PairingState::open(directory.path()).unwrap());
        let (resume, gate) = blocking::channel();
        let (log, mut events) = mpsc::unbounded_channel();
        let (mut session, _changes) = CompanionSession::new(
            tokio::io::sink(),
            Arc::new(Volume {
                log,
                resume: Mutex::new(gate),
            }),
            pairing,
            "test".into(),
            TrackpadMode::Mouse,
            Endpoint::Direct(None),
        );
        session.register_controller([1; 32]);
        session.cipher = Some(CompanionCipher::new(&[0; 32], &[0; 32], 12).unwrap());
        let volume = |value| {
            Value::dict(vec![
                Value::kv("_mcc", Value::Int(6)),
                Value::kv("_vol", Value::Double(value)),
            ])
        };
        let read = Value::dict(vec![Value::kv("_mcc", Value::Int(5))]);
        session
            .handle_media_control(None, &read, false, false)
            .await
            .unwrap();
        assert!(!session.remote_started());
        assert_eq!(
            timeout(Duration::from_secs(1), events.recv())
                .await
                .unwrap()
                .as_deref(),
            Some("read")
        );
        session
            .handle_media_control(None, &volume(0.25), true, false)
            .await
            .unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), events.recv())
                .await
                .unwrap()
                .as_deref(),
            Some("0.25")
        );
        assert!(!session.remote_started());
        assert!(!session.watches_playback());
        for n in 0..=100 {
            session
                .handle_media_control(None, &volume(0.5 + f64::from(n) / 400.0), true, false)
                .await
                .unwrap();
        }
        session
            .handle_hid_command(
                &Value::dict(vec![
                    Value::kv("HIDCommand", Value::Int(18)),
                    Value::kv("HIDButtonState", Value::Int(2)),
                ]),
                None,
                true,
            )
            .await
            .unwrap();
        for (phase, x) in [(1, 100), (2, 200)] {
            session.handle_touch(
                &Value::dict(vec![
                    Value::kv("TouchPhase", Value::Int(phase)),
                    Value::kv("CoordinateX", Value::Int(x)),
                    Value::kv("CoordinateY", Value::Int(100)),
                ]),
                true,
            );
        }
        assert!(session.remote_started());
        assert!(session.watches_playback());
        assert_eq!(events.try_recv().unwrap(), "motion");
        resume.send(()).unwrap();
        session
            .handle_media_control(None, &read, true, false)
            .await
            .unwrap();
        session
            .handle_media_control(None, &read, false, false)
            .await
            .unwrap();
        for expected in ["0.75", "mute", "read"] {
            assert_eq!(
                timeout(Duration::from_secs(1), events.recv())
                    .await
                    .unwrap()
                    .as_deref(),
                Some(expected)
            );
        }
        assert!(events.try_recv().is_err());
        // Force an expired slider command without sleeping, and fence it
        // behind a worker-side read to make its completion observable.
        let queue = session.media_commands.as_mut().unwrap();
        let slot = Arc::new(Mutex::new(Some((0.1, Instant::now()))));
        queue.pending_volume = Some(slot.clone());
        queue
            .sender
            .try_send(QueuedMediaCommand {
                command: MediaCommand::SetVolume(slot),
                expires: Instant::now(),
                seek: None,
            })
            .unwrap();
        let (reply, result) = tokio::sync::oneshot::channel();
        queue
            .sender
            .try_send(QueuedMediaCommand {
                command: MediaCommand::ReadVolume(reply),
                expires: Instant::now() + Duration::from_secs(1),
                seek: None,
            })
            .unwrap();
        timeout(Duration::from_secs(1), result)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(events.try_recv().unwrap(), "read");
        session.queue_volume(0.8);
        assert_eq!(
            timeout(Duration::from_secs(1), events.recv())
                .await
                .unwrap()
                .as_deref(),
            Some("0.8")
        );

        // Model a saturated worker. A rejected slider change or mute
        // must not change the fallback reported to Remote.
        let (sender, _stalled) = mpsc::channel(1);
        session.media_commands = Some(MediaCommands {
            pending_volume: None,
            sender,
            worker: tokio::spawn(std::future::pending()),
        });
        session.queue_media_command(MediaCommand::Button("volume_down"), None);
        let previous = (session.volume, session.muted);
        session
            .handle_media_control(None, &volume(0.1), true, false)
            .await
            .unwrap();
        assert_eq!((session.volume, session.muted), previous);
        for button in [18, 8, 9] {
            session
                .handle_hid_command(
                    &Value::dict(vec![
                        Value::kv("HIDCommand", Value::Int(button)),
                        Value::kv("HIDButtonState", Value::Int(2)),
                    ]),
                    None,
                    true,
                )
                .await
                .unwrap();
            assert_eq!((session.volume, session.muted), previous);
        }
    }

    #[tokio::test]
    async fn a_backend_without_text_input_acknowledges_rti_without_polling() {
        struct NoKeyboard;
        impl RemoteInput for NoKeyboard {
            fn button(&self, _: &str) {}
            fn move_pointer(&self, _: f64, _: f64) {}
            fn click(&self) {}
            fn keyboard_enabled(&self) -> bool {
                false
            }
        }
        let directory = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::io::duplex(512);
        let (mut session, _changes) = CompanionSession::new(
            tx,
            Arc::new(NoKeyboard),
            Arc::new(PairingState::open(directory.path()).unwrap()),
            "test".into(),
            TrackpadMode::Mouse,
            Endpoint::Direct(None),
        );
        session.register_controller([1; 32]);
        session.cipher = Some(CompanionCipher::new(&[0; 32], &[0; 32], 12).unwrap());
        session
            .handle_control(&Value::dict(vec![
                Value::kv("_i", Value::str("_tiStart")),
                Value::kv("_t", Value::Int(2)),
                Value::kv("_x", Value::Int(3)),
            ]))
            .await
            .unwrap();
        assert!(session.keyboard_deadline().is_none());
        assert!(!session.has_keyboard_probe());
        use tokio::io::AsyncReadExt;
        assert_eq!(
            timeout(Duration::from_secs(1), rx.read_u8())
                .await
                .unwrap()
                .unwrap(),
            FrameType::EOpack as u8
        );
    }

    #[tokio::test]
    async fn startup_replies_share_a_write_but_keep_independent_frames() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        #[derive(Clone, Default)]
        struct Writes(Arc<Mutex<Vec<Vec<u8>>>>);
        impl AsyncWrite for Writes {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                data: &[u8],
            ) -> Poll<std::io::Result<usize>> {
                self.0.lock().unwrap().push(data.to_vec());
                Poll::Ready(Ok(data.len()))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let writes = Writes::default();
        let (_resume, paused) = blocking::channel();
        let (mut session, _changes) = CompanionSession::new(
            writes.clone(),
            Arc::new(SlowFocus(Mutex::new(paused))),
            Arc::new(PairingState::open(directory.path()).unwrap()),
            "test".into(),
            TrackpadMode::Mouse,
            Endpoint::Direct(None),
        );
        session.register_controller([1; 32]);
        session.cipher = Some(CompanionCipher::new(&[0; 32], &[1; 32], 12).unwrap());
        let mut client = CompanionCipher::new(&[1; 32], &[0; 32], 12).unwrap();
        session.next_event_id = u32::MAX - 1;
        let mut event_ids = [0xffff_fffe, 0xffff_ffff, 0x8000_0000, 0x8000_0001].into_iter();
        for (request, events) in [
            ("_systemInfo", &["SystemStatus", "TVSystemStatus"][..]),
            ("TVRCSessionStart", &["MediaControlStatus", "_iMC"]),
            ("HIDCommand", &[]),
        ] {
            session
                .handle_control(&Value::dict(vec![
                    Value::kv("_i", Value::str(request)),
                    Value::kv("_t", Value::Int(2)),
                    Value::kv("_x", Value::Int(9876)),
                ]))
                .await
                .unwrap();
            let packets = std::mem::take(&mut *writes.0.lock().unwrap());
            assert_eq!(packets.len(), 1, "{request}");
            let mut bytes = packets[0].as_slice();
            for event in std::iter::once(None).chain(events.iter().copied().map(Some)) {
                let (header, rest) = bytes.split_at(4);
                assert_eq!(header[0], FrameType::EOpack as u8);
                let len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
                let (body, next) = rest.split_at(len);
                let payload = client.decrypt(body, Some(header), None).unwrap();
                let (message, leftover) = opack::unpack(&payload).unwrap();
                assert!(leftover.is_empty());
                assert_eq!(message.get("_i").and_then(Value::as_str), event);
                let id = message.get("_x").and_then(Value::as_int);
                let kind = message.get("_t").and_then(Value::as_int);
                let result = message.get("_rT").and_then(Value::as_int);
                if event.is_some() {
                    assert_eq!((id, kind, result), (event_ids.next(), Some(1), None));
                } else {
                    assert_eq!((id, kind), (Some(9876), Some(3)));
                    assert_eq!(result, (request != "_systemInfo").then_some(0));
                }
                bytes = next;
            }
            assert!(bytes.is_empty());
        }
    }

    struct SlowFocus(Mutex<blocking::Receiver<()>>);

    impl RemoteInput for SlowFocus {
        fn button(&self, _: &str) {}

        fn move_pointer(&self, _: f64, _: f64) {}

        fn click(&self) {}

        fn focused_text_field(&self) -> Option<u64> {
            self.0.lock().unwrap().recv().ok().map(|()| 42)
        }
    }

    #[tokio::test]
    async fn handover_revokes_keyboard_edits_before_the_old_socket_polls() {
        use crate::keyed_archive::{dictionary, encode};
        let directory = tempfile::tempdir().unwrap();
        let pairing = Arc::new(PairingState::open(directory.path()).unwrap());
        let open = || {
            let (mut session, _) = CompanionSession::new(
                tokio::io::sink(),
                Arc::new(SlowFocus(Mutex::new(blocking::channel().1))),
                pairing.clone(),
                "test".into(),
                TrackpadMode::Mouse,
                Endpoint::Direct(None),
            );
            session.register_controller([1; 32]);
            session
        };
        let offer = |session: &mut CompanionSession| {
            session.update_keyboard(Some(42));
            let id = session.keyboard.as_ref().unwrap().id;
            let operation = dictionary([
                ("targetSessionUUID", plist::Value::Data(id.to_vec())),
                ("insertionText", plist::Value::String("edit".into())),
            ]);
            Value::Bytes(encode(
                "RTIKeyedArchiver",
                dictionary([("root", operation)]),
                vec![],
            ))
        };
        let (mut first, mut next) = (open(), open());
        assert!(first.claim_remote(true));
        let old = offer(&mut first);
        let matched = || pairing.diagnostics.keyboard_matched.load(Ordering::Relaxed);
        next.type_text(&old, &Value::Null).await;
        assert_eq!(matched(), 1, "a verified preflight can name a live field");
        assert!(next.claim_remote(true));
        // A stalled first task has not run park() yet.
        next.type_text(&old, &Value::Null).await;
        assert_eq!(matched(), 1, "the old target must be retired immediately");
        let current = offer(&mut next);
        first.type_text(&current, &Value::Null).await;
        assert_eq!(matched(), 1, "a parked sender cannot edit a new field");
        next.type_text(&current, &Value::Null).await;
        assert_eq!(matched(), 2);

        // A queued edit may hold a role beyond an abrupt disconnect.
        let ready = open();
        let roles = [ready.role.clone(), next.role.clone()];
        assert!(roles.iter().all(can_deliver));
        drop((ready, next));
        assert!(!roles.iter().any(can_deliver));
    }

    #[tokio::test]
    async fn verified_preflights_survive_one_minute_and_late_stops_do_not_close_a_new_ui() {
        let directory = tempfile::tempdir().unwrap();
        let pairing = Arc::new(PairingState::open(directory.path()).unwrap());
        let (_resume, paused) = blocking::channel();
        let (mut session, _changes) = CompanionSession::new(
            tokio::io::sink(),
            Arc::new(SlowFocus(Mutex::new(paused))),
            pairing.clone(),
            "private computer name".into(),
            TrackpadMode::Mouse,
            Endpoint::Direct(None),
        );
        assert_eq!(session.idle_limit(), Some(Duration::from_secs(15)));
        session.register_controller([1; 32]);
        session.remote_session_id = 45;
        session.cipher = Some(CompanionCipher::new(&[0; 32], &[0; 32], 12).unwrap());
        let request = |name: &str, xid, sid| {
            Value::dict(vec![
                Value::kv("_t", Value::Int(2)),
                Value::kv("_i", Value::str(name)),
                Value::kv("_x", Value::Int(xid)),
                Value::kv("_c", Value::dict(vec![Value::kv("_sid", Value::Int(sid))])),
            ])
        };
        for xid in [0x8000_0001, 2] {
            session
                .handle_control(&request("_systemInfo", xid, 0))
                .await
                .unwrap();
            assert!(session.idle_limit().unwrap() > Duration::from_secs(60));
        }
        for sid in [11, 12] {
            session
                .handle_control(&request("_sessionStart", 3, sid))
                .await
                .unwrap();
        }
        session
            .handle_hid_command(
                &Value::dict(vec![
                    Value::kv("HIDCommand", Value::Int(13)),
                    Value::kv("HIDButtonState", Value::Int(2)),
                ]),
                None,
                true,
            )
            .await
            .unwrap();
        assert!(
            !session.user_interacted,
            "system wake enabled optional media"
        );
        assert!(session.remote == RemoteState::Connected);
        session
            .handle_control(&request("_sessionStop", 4, (45 << 32) | 11))
            .await
            .unwrap();
        assert!(session.remote_started());
        session
            .handle_control(&request("_sessionStop", 5, (45 << 32) | 12))
            .await
            .unwrap();
        assert!(!session.remote_started());
        for _ in 0..13 {
            pairing.milestone(1, "Verified");
        }
        let report = pairing.connection_report();
        assert_eq!(
            report
                .lines()
                .filter(|line| line.contains(" ago · #"))
                .count(),
            12
        );
        assert!(report.contains("Sockets now · 0 active · 0 ready · 1 parked"));
        assert!(!report.contains("private computer name"));
        assert!(!report.contains("Socket opened"));
    }

    #[tokio::test]
    async fn a_slow_keyboard_probe_can_publish_focus_after_the_start_reply() {
        let (resume, paused) = blocking::channel();
        let directory = tempfile::tempdir().unwrap();
        let pairing = Arc::new(PairingState::open(directory.path()).unwrap());
        let (mut session, _changes) = CompanionSession::new(
            tokio::io::sink(),
            Arc::new(SlowFocus(Mutex::new(paused))),
            pairing,
            "test".into(),
            TrackpadMode::Mouse,
            Endpoint::Direct(None),
        );
        session.register_controller([1; 32]);
        session.cipher = Some(CompanionCipher::new(&[0; 32], &[0; 32], 12).unwrap());

        timeout(
            Duration::from_secs(1),
            session.handle_control(&Value::dict(vec![
                Value::kv("_t", Value::Int(2)),
                Value::kv("_i", Value::str("_tiStart")),
                Value::kv("_x", Value::Int(1)),
            ])),
        )
        .await
        .expect("reply should finish while the focus probe is blocked")
        .unwrap();
        assert!(session.keyboard.is_none());
        assert!(session.has_keyboard_probe());
        assert_eq!(session.keyboard_deadline(), None);

        resume.send(()).unwrap();
        let focus = timeout(Duration::from_secs(1), session.keyboard_probe_result())
            .await
            .unwrap();
        session.publish_keyboard_focus(focus).await.unwrap();
        assert_eq!(session.keyboard.as_ref().unwrap().field, 42);
        assert!(!session.has_keyboard_probe());
    }

    #[tokio::test]
    async fn slow_media_keeps_pointer_live_and_drops_released_seek_repeats() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let _phone = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let (_, writer) = server.into_split();
        let (received, mut events) = mpsc::unbounded_channel();
        let (resume, paused) = blocking::channel();
        let input = Arc::new(SlowPlayback {
            received,
            resume: Mutex::new(paused),
        });
        let directory = tempfile::tempdir().unwrap();
        let pairing = Arc::new(PairingState::open(directory.path()).unwrap());
        let (mut session, _changes) = CompanionSession::new(
            writer,
            input,
            pairing,
            "test".into(),
            TrackpadMode::Mouse,
            Endpoint::Direct(None),
        );
        session.register_controller([1; 32]);
        session.playback = Some(PlaybackState {
            source: VideoSource::Jellyfin,
            playing: Some(true),
            captions: None,
            library_available: false,
            intro_available: false,
            duration_seconds: None,
        });

        async fn event(session: &mut CompanionSession, name: &str, fields: Vec<(Value, Value)>) {
            timeout(
                Duration::from_secs(1),
                session.handle_control(&Value::dict(vec![
                    Value::kv("_t", Value::Int(1)),
                    Value::kv("_i", Value::str(name)),
                    Value::kv("_c", Value::Dict(fields)),
                ])),
            )
            .await
            .expect("input must stay responsive while playback is blocked")
            .unwrap();
        }

        async fn expect(events: &mut mpsc::UnboundedReceiver<&'static str>, expected: &str) {
            let actual = timeout(Duration::from_secs(1), events.recv())
                .await
                .unwrap();
            assert_eq!(actual, Some(expected));
        }

        fn touch(phase: u64, x: f64, ns: u64) -> Vec<(Value, Value)> {
            vec![
                Value::kv("TouchPhase", Value::Int(phase)),
                Value::kv("CoordinateX", Value::Double(x)),
                Value::kv("CoordinateY", Value::Double(100.0)),
                Value::kv("Nanoseconds", Value::Int(ns)),
            ]
        }

        event(&mut session, "_mcc", vec![Value::kv("_mcc", Value::Int(8))]).await;
        expect(&mut events, "seek").await;
        session.repeat_seek();
        event(&mut session, "_mcc", vec![Value::kv("_mcc", Value::Int(9))]).await;

        event(&mut session, "HIDTouch", touch(1, 100.0, 10_000_000)).await;
        event(&mut session, "HIDTouch", touch(2, 170.0, 20_000_000)).await;
        event(&mut session, "HIDTouch", touch(3, 170.0, 30_000_000)).await;
        expect(&mut events, "pointer").await;

        event(&mut session, "HIDTouch", touch(1, 100.0, 100_000_000)).await;
        // A lift that has already reached the receiver can arrive with a
        // short phone duration even if the local hold timer is overdue.
        session.touch.as_mut().unwrap().started.received -= RIGHT_CLICK_HOLD;
        event(&mut session, "HIDTouch", touch(3, 100.0, 160_000_000)).await;
        expect(&mut events, "click").await;

        event(
            &mut session,
            "HIDCommand",
            vec![
                Value::kv("HIDCommand", Value::Int(7)),
                Value::kv("HIDButtonState", Value::Int(2)),
            ],
        )
        .await;
        resume.send(()).unwrap();
        expect(&mut events, "button").await;

        // Delay the worker across a handover, before the session task can
        // observe its new role and drop the queue.
        event(&mut session, "_mcc", vec![Value::kv("_mcc", Value::Int(8))]).await;
        expect(&mut events, "seek").await;
        let (reply, result) = tokio::sync::oneshot::channel();
        assert!(session.queue_media_command(MediaCommand::Button("mute"), None));
        assert!(session.queue_media_command(MediaCommand::ReadVolume(reply), None));
        session.role.send_replace(Role::Parked);
        resume.send(()).unwrap();
        let _ = timeout(Duration::from_secs(1), result).await.unwrap();
        assert!(events.try_recv().is_err(), "stale media command dispatched");
    }
}
