use std::io;
use std::sync::Mutex;

use myremote::{PlaybackAction, PlaybackState, RemoteInput, VideoSource};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;

#[cfg(target_os = "macos")]
pub use platform::{
    accessibility_is_trusted, can_post_input, probe_accessibility, request_accessibility_entry,
    request_input_permission,
};
#[cfg(target_os = "macos")]
#[path = "macos_media.rs"]
mod macos_media;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

#[cfg(target_os = "macos")]
const SCROLL_SCALE: f64 = 1.0; // pixels per touch unit
#[cfg(not(target_os = "macos"))]
const SCROLL_SCALE: f64 = 4.0; // 120 units per wheel detent

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn mixer_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(2)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn mixer_output(program: &str, args: &[&str], until: tokio::time::Instant) -> io::Result<Vec<u8>> {
    // Only called by the media worker inside spawn_blocking. Bound the
    // subprocess itself, since dropping a blocking task would leave it running.
    let runtime = tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
    runtime.block_on(async {
        if until <= tokio::time::Instant::now() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        use tokio::io::AsyncReadExt;

        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child.stdout.take().expect("piped mixer stdout");
        let mut output = Vec::new();
        let result = tokio::time::timeout_at(until, async {
            stdout.read_to_end(&mut output).await?;
            child.wait().await
        })
        .await;
        match result {
            Ok(Ok(status)) if status.success() => Ok(output),
            Ok(Ok(_)) => Err(io::Error::other("mixer command failed")),
            Ok(Err(error)) => Err(error),
            Err(error) => {
                // Dropping a child only schedules best-effort reaping. Wait
                // for this mixer to exit so the next command can start cleanly.
                child.kill().await?;
                Err(io::Error::from(error))
            }
        }
    })
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[tokio::test]
async fn hung_mixer_does_not_block_the_next_command() {
    tokio::task::spawn_blocking(|| {
        use tokio::time::{Duration, Instant};
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("child");
        let short = Instant::now() + Duration::from_millis(500);
        let args = [
            "-c",
            r#"echo $$ > "$1"; exec /bin/sleep 5"#,
            "mixer",
            file.to_str().unwrap(),
        ];
        let error = mixer_output("/bin/sh", &args, short).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let pid = std::fs::read_to_string(file).unwrap();
        // Signal zero only checks existence. A timeout that leaves the
        // subprocess alive would pass a follow-up command test alone.
        let reaped_by = Instant::now() + Duration::from_secs(1);
        while std::process::Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .output()
            .unwrap()
            .status
            .success()
        {
            assert!(
                Instant::now() < reaped_by,
                "mixer child survived its timeout"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let until = Instant::now() + Duration::from_secs(1);
        assert_eq!(mixer_output("/bin/echo", &["ok"], until).unwrap(), b"ok\n");
        assert!(mixer_output("/bin/sh", &["-c", "exit 1"], until).is_err());
        assert!(mixer_output("/nonexistent-myremote-mixer", &[], until).is_err());
    })
    .await
    .unwrap();
}

pub struct Desktop {
    state: Mutex<PointerState>,
    speed: f64,
    #[cfg(target_os = "macos")]
    playback: Mutex<PlaybackCache>,
    #[cfg(target_os = "macos")]
    keyboard: Mutex<()>,
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct PlaybackCache {
    checked: Option<std::time::Instant>,
    media: Option<macos_media::BrowserPlayback>,
}

struct PointerState {
    device: platform::Desktop,
    #[cfg(not(target_os = "macos"))]
    remainder: (f64, f64),
    scroll_remainder: f64,
    dragging: bool,
}

impl Desktop {
    pub fn open(speed: f64) -> io::Result<Self> {
        Ok(Self {
            state: Mutex::new(PointerState {
                device: platform::Desktop::open()?,
                #[cfg(not(target_os = "macos"))]
                remainder: (0.0, 0.0),
                scroll_remainder: 0.0,
                dragging: false,
            }),
            speed,
            #[cfg(target_os = "macos")]
            playback: Mutex::new(PlaybackCache::default()),
            #[cfg(target_os = "macos")]
            keyboard: Mutex::new(()),
        })
    }

    fn pointer_move(&self, dx: f64, dy: f64, dragging: bool, extra_span: f64) {
        let mut state = self.state.lock().unwrap();
        if state.dragging != dragging {
            return;
        }
        let (dx, dy) = (dx * self.speed, dy * self.speed);
        #[cfg(target_os = "macos")]
        if dx != 0.0 || dy != 0.0 {
            state.device.move_pointer(dx, dy, dragging, extra_span);
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = extra_span;
            let x = state.remainder.0 + dx;
            let y = state.remainder.1 + dy;
            let (dx, dy) = (x.trunc() as i32, y.trunc() as i32);
            state.remainder = (x.fract(), y.fract());
            if dx != 0 || dy != 0 {
                state.device.move_pointer(dx, dy, dragging);
            }
        }
    }

    fn click_count(&self, count: i64) {
        let mut state = self.state.lock().unwrap();
        if !state.dragging {
            state.device.click(count);
        }
    }
}

impl RemoteInput for Desktop {
    fn button(&self, name: &str) {
        #[cfg(target_os = "macos")]
        if macos_media::handle(name) {
            return;
        }
        self.state.lock().unwrap().device.button(name);
    }

    fn move_pointer(&self, dx: f64, dy: f64) {
        self.pointer_move(dx, dy, false, 0.0);
    }

    #[cfg(target_os = "macos")]
    fn move_pointer_accelerated(&self, dx: f64, dy: f64, extra_span: f64) {
        self.pointer_move(dx, dy, false, extra_span);
    }

    fn scroll_vertical(&self, delta: f64) {
        let mut state = self.state.lock().unwrap();
        if state.dragging {
            return;
        }
        let total = state.scroll_remainder + delta * SCROLL_SCALE;
        state.scroll_remainder = total.fract();
        let units = total as i32;
        if units != 0 {
            state.device.scroll_vertical(units);
        }
    }

    fn click(&self) {
        self.click_count(1);
    }

    fn double_click(&self) {
        self.click_count(2);
    }

    fn triple_click(&self) {
        self.click_count(3);
    }

    fn right_click(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.dragging {
            state.device.right_click();
        }
    }

    fn start_drag(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.dragging || !state.device.start_drag() {
            return false;
        }
        state.dragging = true;
        true
    }

    fn move_drag(&self, dx: f64, dy: f64) {
        self.pointer_move(dx, dy, true, 0.0);
    }

    fn end_drag(&self) {
        let mut state = self.state.lock().unwrap();
        if state.dragging {
            state.device.end_drag();
            state.dragging = false;
        }
    }

    #[cfg(target_os = "macos")]
    fn playback_enabled(&self) -> bool {
        true
    }

    #[cfg(target_os = "macos")]
    fn playback_state(&self) -> Option<PlaybackState> {
        let mut playback = self.playback.lock().unwrap();
        if playback
            .checked
            .is_none_or(|time| time.elapsed() >= std::time::Duration::from_millis(750))
        {
            playback.media = macos_media::playback_state(playback.media);
            playback.checked = Some(std::time::Instant::now());
        }
        playback.media.map(|video| video.state)
    }

    #[cfg(target_os = "macos")]
    fn playback_action(&self, source: VideoSource, action: PlaybackAction) -> bool {
        let snapshot = self.playback.lock().unwrap().media;
        let Some(applied) = macos_media::playback_action(source, action, snapshot) else {
            return false;
        };
        let mut playback = self.playback.lock().unwrap();
        if let Some(media) = playback
            .media
            .as_mut()
            .filter(|p| p.fingerprint == applied.fingerprint)
        {
            match action {
                PlaybackAction::ToggleCaptions | PlaybackAction::SetCaptions(_) => {
                    media.state.captions = applied.state.captions
                }
                PlaybackAction::SkipIntro => media.state.intro_available = false,
                _ => {}
            }
        }
        playback.checked = None;
        true
    }

    fn keyboard_enabled(&self) -> bool {
        cfg!(target_os = "macos")
    }

    #[cfg(target_os = "macos")]
    fn focused_text_field(&self) -> Option<u64> {
        platform::Desktop::focused_text_field()
    }

    #[cfg(target_os = "macos")]
    fn type_text(&self, field: u64, backspaces: u8, deletes: u8, text: &str) -> bool {
        let _keyboard = self.keyboard.lock().unwrap();
        platform::Desktop::type_text(field, backspaces, deletes, text)
    }

    #[cfg(target_os = "macos")]
    fn clear_text(&self, field: u64) -> bool {
        let _keyboard = self.keyboard.lock().unwrap();
        platform::Desktop::clear_text(field)
    }

    #[cfg(target_os = "macos")]
    fn accept_suggestion(&self, field: u64, typed: &str, word: &str, following: &str) -> bool {
        let _keyboard = self.keyboard.lock().unwrap();
        platform::Desktop::accept_suggestion(field, typed, word, following)
    }

    fn volume(&self) -> Option<f64> {
        platform::Desktop::volume()
    }

    fn set_volume(&self, volume: f64) {
        platform::Desktop::set_volume(volume);
    }
}

#[derive(Default)]
pub struct DryRun {
    text_focus: Mutex<(u64, bool)>,
    playback: Mutex<Option<PlaybackState>>,
}

impl RemoteInput for DryRun {
    fn button(&self, name: &str) {
        if name == "menu" {
            self.text_focus.lock().unwrap().1 = false;
        }
        // Media buttons also simulate entering a player in smoke tests.
        if matches!(name, "play_pause" | "home") {
            let source = if name == "home" {
                VideoSource::Jellyfin
            } else {
                VideoSource::YouTube
            };
            *self.playback.lock().unwrap() = Some(PlaybackState {
                source,
                playing: Some(true),
                captions: Some(false),
                library_available: source == VideoSource::Jellyfin,
                intro_available: source == VideoSource::Jellyfin,
                duration_seconds: Some(600),
            });
        }
        println!("Received button {name}");
    }

    fn move_pointer(&self, dx: f64, dy: f64) {
        println!("Received pointer motion ({dx:.1}, {dy:.1})");
    }

    fn scroll_vertical(&self, delta: f64) {
        println!("Received vertical scroll ({delta:.1})");
    }

    fn click(&self) {
        // In a dry run, a tap stands in for focusing a text field.
        let mut focus = self.text_focus.lock().unwrap();
        *focus = (focus.0 + 1, true);
        println!("Received click");
    }

    fn double_click(&self) {
        println!("Received double-click");
    }

    fn triple_click(&self) {
        println!("Received triple-click");
    }

    fn right_click(&self) {
        println!("Received right-click");
    }

    fn start_drag(&self) -> bool {
        println!("Received drag start");
        true
    }

    fn move_drag(&self, dx: f64, dy: f64) {
        println!("Received drag motion ({dx:.1}, {dy:.1})");
    }

    fn end_drag(&self) {
        println!("Received drag end");
    }

    fn playback_enabled(&self) -> bool {
        true
    }

    fn playback_state(&self) -> Option<PlaybackState> {
        *self.playback.lock().unwrap()
    }

    fn playback_action(&self, source: VideoSource, action: PlaybackAction) -> bool {
        let mut state = self.playback.lock().unwrap();
        let Some(state) = state.as_mut().filter(|state| state.source == source) else {
            return false;
        };
        match action {
            PlaybackAction::OpenLibrary if state.library_available => {}
            PlaybackAction::SkipIntro if state.intro_available => state.intro_available = false,
            PlaybackAction::SkipIntro | PlaybackAction::OpenLibrary => return false,
            PlaybackAction::Play => state.playing = Some(true),
            PlaybackAction::Pause => state.playing = Some(false),
            PlaybackAction::ToggleCaptions => {
                state.captions = state.captions.map(|enabled| !enabled)
            }
            PlaybackAction::SetCaptions(enabled) => {
                state.captions = state.captions.map(|_| enabled)
            }
            PlaybackAction::SkipForward | PlaybackAction::SkipBackward => {}
        }
        println!("Received playback {source:?} {action:?}");
        true
    }

    fn focused_text_field(&self) -> Option<u64> {
        let (field, focused) = *self.text_focus.lock().unwrap();
        focused.then_some(field)
    }

    fn type_text(&self, field: u64, backspaces: u8, deletes: u8, text: &str) -> bool {
        if self.focused_text_field() != Some(field) {
            return false;
        }
        println!(
            "Received keyboard edit ({backspaces} backspaces, {deletes} deletes, {} characters)",
            text.chars().count()
        );
        true
    }

    fn clear_text(&self, field: u64) -> bool {
        if self.focused_text_field() != Some(field) {
            return false;
        }
        println!("Received keyboard clear");
        true
    }
}
