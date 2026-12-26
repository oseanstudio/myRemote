use std::collections::VecDeque;
use std::ffi::{c_char, c_void, CStr};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ptr::null;
use std::time::{Duration, Instant};

use myremote::{PlaybackAction, PlaybackState, VideoSource};
use objc2::rc::{autoreleasepool, Retained};
use objc2_app_kit::{NSRunningApplication, NSWorkspace, NSWorkspaceOpenConfiguration};
use objc2_foundation::{NSArray, NSString, NSURL};

use super::platform::{can_post_input, post_key, Desktop, OwnedCf};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementPerformAction(element: *const c_void, action: *const c_void) -> i32;
    fn AXUIElementCreateApplication(pid: i32) -> *const c_void;
    fn AXUIElementCreateSystemWide() -> *const c_void;
    fn AXUIElementSetMessagingTimeout(element: *const c_void, seconds: f32) -> i32;
    fn AXUIElementCopyAttributeValues(
        element: *const c_void,
        attribute: *const c_void,
        index: isize,
        max_values: isize,
        values: *mut *const c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
    fn CFRetain(object: *const c_void) -> *const c_void;
    fn CFEqual(first: *const c_void, second: *const c_void) -> bool;
    static kCFBooleanTrue: *const c_void;
    static kCFBooleanFalse: *const c_void;
    fn CFGetTypeID(value: *const c_void) -> usize;
    fn CFHash(value: *const c_void) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFURLGetTypeID() -> usize;
    fn CFURLGetString(url: *const c_void) -> *const c_void;
    fn CFStringGetCString(s: *const c_void, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> u8;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Player {
    Browser,
    Mpv,
    QuickTime,
    Vlc,
    AppleTv,
}

impl Player {
    fn identify(bundle: &str) -> Option<Self> {
        Some(match bundle {
            "com.apple.Safari"
            | "com.apple.SafariTechnologyPreview"
            | "com.google.Chrome"
            | "org.chromium.Chromium"
            | "org.mozilla.firefox"
            | "app.zen-browser.zen"
            | "app.zen-browser.zen.twilight"
            | "com.microsoft.edgemac"
            | "com.brave.Browser"
            | "company.thebrowser.Browser"
            | "com.vivaldi.Vivaldi" => Self::Browser,
            "com.colliderli.iina" | "io.mpv" => Self::Mpv,
            "com.apple.QuickTimePlayerX" => Self::QuickTime,
            "org.videolan.vlc" => Self::Vlc,
            "com.apple.TV" => Self::AppleTv,
            _ => return None,
        })
    }

    fn shortcut(self, action: &str) -> Option<(u16, u64)> {
        const CMD: u64 = 1 << 20;
        const CTRL: u64 = 1 << 18;
        const SPACE: u16 = 49;
        const F: u16 = 3;
        Some(match (action, self) {
            ("play_pause", _) => (SPACE, 0),
            ("home", Self::QuickTime) => (F, CMD),
            ("home", Self::AppleTv) => (F, CTRL | CMD),
            ("home", _) => (F, 0),
            _ => return None,
        })
    }
}

pub(super) fn handle(action: &str) -> bool {
    if !matches!(action, "play_pause" | "home") || !can_post_input() {
        return false;
    }
    autoreleasepool(|_| {
        let workspace = NSWorkspace::sharedWorkspace();
        let app = workspace.frontmostApplication()?;
        let player = app
            .bundleIdentifier()
            .and_then(|bundle| Player::identify(&bundle.to_string()))
            .or_else(|| BrowserVideo::from_app(app.clone()).map(|_| Player::Browser))?;
        if Desktop::focused_text_field().is_some() {
            return Some(true);
        }
        let (key, flags) = player.shortcut(action)?;
        if app.isActive() {
            post_key(key, flags, &[]);
        }
        Some(true)
    })
    .unwrap_or(false)
}

struct BrowserVideo {
    app: Retained<NSRunningApplication>,
    page: OwnedCf,
    source: VideoSource,
    library: Option<String>,
    fingerprint: u64,
}

#[derive(Clone, Copy)]
pub(super) struct BrowserPlayback {
    pub state: PlaybackState,
    pub fingerprint: u64,
}

impl BrowserVideo {
    fn foreground() -> Option<Self> {
        let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
        Self::from_app(app)
    }

    fn from_app(app: Retained<NSRunningApplication>) -> Option<Self> {
        if let Some(system) = OwnedCf::new(unsafe { AXUIElementCreateSystemWide() }) {
            unsafe { AXUIElementSetMessagingTimeout(system.0, 0.1) };
        }
        let pid = app.processIdentifier();
        let browser = OwnedCf::new(unsafe { AXUIElementCreateApplication(pid) })?;
        let window = browser.attribute(c"AXFocusedWindow").ok()?;
        let page =
            focused_document(&browser).or_else(|| find_element(retain(&window), is_web_area))?;
        let url =
            attribute_text(&page, c"AXURL").or_else(|| attribute_text(&window, c"AXDocument"));
        let jellyfin_title = [&page, &window].iter().any(|node| {
            attribute_text(node, c"AXTitle")
                .or_else(|| attribute_text(node, c"AXDescription"))
                .is_some_and(|title| title.to_ascii_lowercase().contains("jellyfin"))
        });
        let source = url
            .as_deref()
            .and_then(|url| video_source(url, jellyfin_title))
            .or_else(|| jellyfin_player(&page, jellyfin_title).then_some(VideoSource::Jellyfin))?;
        let mut key = DefaultHasher::new();
        pid.hash(&mut key);
        url.hash(&mut key);
        (unsafe { CFHash(page.0) }).hash(&mut key);
        page.attribute(c"AXTitle")
            .ok()
            .and_then(|title| text(&title))
            .hash(&mut key);
        app.isActive().then_some(Self {
            app,
            page,
            source,
            library: url
                .as_deref()
                .filter(|_| source == VideoSource::Jellyfin)
                .and_then(library_url),
            fingerprint: key.finish(),
        })
    }

    fn state(self, previous: Option<PlaybackState>) -> PlaybackState {
        let mut state = PlaybackState {
            source: self.source,
            playing: None,
            captions: None,
            library_available: self.library.is_some(),
            intro_available: false,
            duration_seconds: None,
        };
        find_element(self.page, |element| {
            if state.duration_seconds.is_none() {
                let duration_class = match state.source {
                    VideoSource::Jellyfin => "osdDurationText",
                    VideoSource::YouTube => "ytp-time-duration",
                };
                if has_dom_class(element, &[duration_class]) {
                    find_element(retain(element), |node| {
                        state.duration_seconds = [c"AXValue", c"AXTitle", c"AXDescription"]
                            .into_iter()
                            .find_map(|name| duration(node, name));
                        state.duration_seconds.is_some()
                    });
                }
            }
            if !enabled_button(element) {
                return false;
            }
            let jellyfin = state.source == VideoSource::Jellyfin;
            let mut subtitles = jellyfin && has_dom_class(element, &["btnSubtitles"]);
            for attribute in [c"AXTitle", c"AXDescription", c"AXHelp"] {
                let label = element
                    .attribute(attribute)
                    .ok()
                    .and_then(|value| text(&value));
                let Some(label) = label else { continue };
                match label.trim().to_ascii_lowercase().as_str() {
                    "skip intro"
                        if jellyfin && !has_dom_class(element, &["skip-button-hidden", "hide"]) =>
                    {
                        state.intro_available = true
                    }
                    "subtitles" if jellyfin => subtitles = true,
                    "pause" | "pause (k)" if state.playing.is_none() => state.playing = Some(true),
                    "play" | "play (k)" if state.playing.is_none() => state.playing = Some(false),
                    label
                        if state.source == VideoSource::YouTube
                            && state.captions.is_none()
                            && (label.contains("closed captions") || label == "subtitles (c)") =>
                    {
                        state.captions =
                            flag(element, c"AXValue").or_else(|| flag(element, c"AXPressed"));
                    }
                    _ => {}
                }
            }
            if subtitles && !has_dom_class(element, &["hide"]) {
                state.captions = subtitle_toggle_state(element)
                    .or_else(|| previous.and_then(|p| p.captions))
                    .or(Some(false));
            }
            state.duration_seconds.is_some()
                && state.playing.is_some()
                && state.captions.is_some()
                && (state.source == VideoSource::YouTube || state.intro_available)
        });
        // Jellyfin hides the playback controls a few seconds after they are
        // used. Keep the last observed information for this same document.
        if let Some(previous) = previous {
            state.playing = state.playing.or(previous.playing);
            state.captions = state.captions.or(previous.captions);
            state.duration_seconds = state.duration_seconds.or(previous.duration_seconds);
        }
        state
    }
}

pub(super) fn playback_state(previous: Option<BrowserPlayback>) -> Option<BrowserPlayback> {
    if !can_post_input() {
        return None;
    }
    autoreleasepool(|_| {
        let video = BrowserVideo::foreground()?;
        let fingerprint = video.fingerprint;
        let previous = previous
            .filter(|cached| cached.fingerprint == fingerprint)
            .map(|cached| cached.state);
        Some(BrowserPlayback {
            fingerprint,
            state: video.state(previous),
        })
    })
}

pub(super) fn playback_action(
    source: VideoSource,
    action: PlaybackAction,
    cached: Option<BrowserPlayback>,
) -> Option<BrowserPlayback> {
    let mut cached = cached.filter(|p| p.state.source == source)?;
    if !can_post_input() || Desktop::focused_text_field().is_some() {
        return None;
    }
    autoreleasepool(|_| {
        let video = BrowserVideo::foreground()
            .filter(|video| video.source == source && video.fingerprint == cached.fingerprint)?;
        let app = video.app.clone();
        let key = match action {
            PlaybackAction::OpenLibrary => {
                let url = NSURL::URLWithString(&NSString::from_str(video.library.as_deref()?))?;
                if !video.still_focused() {
                    return None;
                }
                let workspace = NSWorkspace::sharedWorkspace();
                // A different default browser might have no Jellyfin login.
                if app
                    .bundleIdentifier()
                    .and_then(|id| Player::identify(&id.to_string()))
                    == Some(Player::Browser)
                {
                    workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
                        &NSArray::from_slice(&[&*url]),
                        &*app.bundleURL()?,
                        &NSWorkspaceOpenConfiguration::configuration(),
                        None,
                    );
                    return Some(cached);
                }
                return workspace.openURL(&url).then_some(cached);
            }
            PlaybackAction::SkipIntro => {
                if source != VideoSource::Jellyfin || !cached.state.intro_available {
                    return None;
                }
                let button = find_element(retain(&video.page), |e| {
                    enabled_button(e) && intro_button(e)
                })?;
                video.press(&button)?;
                cached.state.intro_available = false;
                return Some(cached);
            }
            PlaybackAction::ToggleCaptions | PlaybackAction::SetCaptions(_)
                if source == VideoSource::Jellyfin =>
            {
                cached.state.captions =
                    Some(video.change_subtitles(action, cached.state.captions.unwrap_or(false))?);
                return Some(cached);
            }
            PlaybackAction::SkipForward => 37,  // L
            PlaybackAction::SkipBackward => 38, // J
            PlaybackAction::Play | PlaybackAction::Pause => {
                let playing = video.state(None).playing?;
                if playing == (action == PlaybackAction::Play) {
                    return Some(cached);
                }
                40 // K
            }
            PlaybackAction::ToggleCaptions | PlaybackAction::SetCaptions(_) => {
                let enabled = video.state(None).captions?;
                if action == PlaybackAction::SetCaptions(enabled) {
                    return Some(cached);
                }
                8 // C
            }
        };
        if !app.isActive() || Desktop::focused_text_field().is_some() {
            return None;
        }
        post_key(key, 0, &[]).then_some(cached)
    })
}

// Keep the server's base path and router style, dropping all player parameters.
fn library_url(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let (host, _) = rest.split_once('/')?;
    if !matches!(scheme, "http" | "https")
        || host.is_empty()
        || host.contains(['@', '?', '#'])
        || url.contains('\\')
        || url.contains(char::is_whitespace)
        || url.contains(char::is_control)
    {
        return None;
    }
    let page = url.split(['?', '#']).next()?;
    let router = if url
        .split_once('#')
        .is_some_and(|(_, route)| route.starts_with("!/"))
    {
        "#!/"
    } else {
        "#/"
    };
    let (dir, file) = page.rsplit_once('/')?;
    let base = match file {
        "video" | "videoosd.html" => format!("{dir}/"),
        "" | "index.html" => page.to_owned(),
        _ if url.contains('#') => page.to_owned(),
        _ => return None,
    };
    let home = if url.contains("videoosd.html") {
        "home.html"
    } else {
        "home"
    };
    Some(format!("{base}{router}{home}"))
}

fn enabled_button(element: &OwnedCf) -> bool {
    element.attribute(c"AXRole").is_ok_and(|role| {
        role.is(c"AXButton") || role.is(c"AXCheckBox") || role.is(c"AXToggleButton")
    }) && flag(element, c"AXHidden") != Some(true)
        && flag(element, c"AXEnabled") != Some(false)
}

fn labelled(element: &OwnedCf, label: &str) -> bool {
    [c"AXTitle", c"AXDescription", c"AXHelp", c"AXValue"]
        .into_iter()
        .any(|key| {
            attribute_text(element, key).is_some_and(|s| s.trim().eq_ignore_ascii_case(label))
        })
}

fn intro_button(element: &OwnedCf) -> bool {
    labelled(element, "Skip Intro") && !has_dom_class(element, &["skip-button-hidden", "hide"])
}

fn subtitle_button(element: &OwnedCf) -> bool {
    (has_dom_class(element, &["btnSubtitles"]) || labelled(element, "Subtitles"))
        && !has_dom_class(element, &["hide"])
}

// Jellyfin's ordinary Subtitles button opens a menu. Some browsers expose
// AXPressed=false even on a plain push button. Only trust a real toggle here.
fn subtitle_toggle_state(button: &OwnedCf) -> Option<bool> {
    let role = button.attribute(c"AXRole").ok()?;
    if role.is(c"AXToggleButton") || role.is(c"AXCheckBox") {
        flag(button, c"AXPressed").or_else(|| flag(button, c"AXValue"))
    } else {
        None
    }
}

// Jellyfin marks the selected row with an aria-hidden icon. Prefer any actual
// selection state, then the secondary-track option, then this document's last
// successful change. "Off" is immediately followed by the first primary track.
fn subtitle_choice(
    action: PlaybackAction,
    previous: bool,
    off_selected: Option<bool>,
    secondary: bool,
) -> bool {
    match action {
        PlaybackAction::SetCaptions(enabled) => enabled,
        _ => off_selected.unwrap_or(!secondary && !previous),
    }
}

impl BrowserVideo {
    fn still_focused(&self) -> bool {
        self.app.isActive()
            && Desktop::focused_text_field().is_none()
            && Self::foreground().is_some_and(|video| video.fingerprint == self.fingerprint)
    }

    fn press(&self, button: &OwnedCf) -> Option<()> {
        let press = OwnedCf::string(c"AXPress")?;
        (self.still_focused()
            && enabled_button(button)
            && unsafe { AXUIElementPerformAction(button.0, press.0) } == 0)
            .then_some(())
    }

    fn change_subtitles(&self, action: PlaybackAction, previous: bool) -> Option<bool> {
        // A previous tap or the user may already have opened the sheet.
        if let Some((row, enabled)) = subtitle_row(&self.page, action, previous) {
            self.press(&row)?;
            return Some(enabled);
        }
        let find_button = || {
            find_element(retain(&self.page), |e| {
                enabled_button(e) && subtitle_button(e)
            })
        };
        let button = find_button().or_else(|| {
            // Jellyfin removes its controls from the AX tree after a few seconds.
            // Return reveals them only when focus is on the web document itself.
            let browser = OwnedCf::new(unsafe {
                AXUIElementCreateApplication(self.app.processIdentifier())
            })?;
            let focus = browser.attribute(c"AXFocusedUIElement").ok()?;
            if !unsafe { CFEqual(focus.0, self.page.0) }
                || !self.still_focused()
                || !post_key(36, 0, &[])
            {
                return None;
            }
            let deadline = Instant::now() + Duration::from_millis(700);
            while self.app.isActive() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(35));
                if let Some(button) = find_button() {
                    return Some(button);
                }
            }
            None
        })?;
        if let Some(enabled) = subtitle_toggle_state(&button) {
            if action == PlaybackAction::SetCaptions(enabled) {
                return Some(enabled);
            }
            self.press(&button)?;
            return Some(!enabled);
        }
        self.press(&button)?;
        let deadline = Instant::now() + Duration::from_millis(1000);
        while Instant::now() < deadline && self.app.isActive() {
            std::thread::sleep(Duration::from_millis(35));
            if let Some((row, enabled)) = subtitle_row(&self.page, action, previous) {
                self.press(&row)?;
                return Some(enabled);
            }
        }
        None
    }
}

fn subtitle_row(page: &OwnedCf, action: PlaybackAction, previous: bool) -> Option<(OwnedCf, bool)> {
    // Gecko can omit the dialog role and DOM classes. Anchor the search on
    // the heading, then require the primary Off and track rows in its group.
    let mut sheet = find_element(retain(page), |e| {
        (e.attribute(c"AXRole").is_ok_and(|r| r.is(c"AXHeading"))
            || has_dom_class(e, &["actionSheetTitle"]))
            && flag(e, c"AXHidden") != Some(true)
            && (labelled(e, "Subtitles")
                || find_element(retain(e), |n| labelled(n, "Subtitles")).is_some())
    })?;
    for _ in 0..8 {
        sheet = sheet.attribute(c"AXParent").ok()?;
        if is_web_area(&sheet) {
            return None;
        }
        let dialog = has_dom_class(&sheet, &["actionSheetContent", "actionSheet"])
            || sheet
                .attribute(c"AXSubrole")
                .is_ok_and(|r| r.is(c"AXDialog"))
            || sheet.attribute(c"AXRole").is_ok_and(|r| r.is(c"AXDialog"));
        if !dialog && !sheet.attribute(c"AXRole").is_ok_and(|r| r.is(c"AXGroup")) {
            continue;
        }
        let mut secondary = false;
        let mut off = None;
        let track = find_element(retain(&sheet), |e| {
            if !enabled_button(e) {
                return false;
            }
            let name = button_text(e);
            match name.trim().to_ascii_lowercase().as_str() {
                "secondary subtitles" => secondary = true,
                "off" => off = Some(retain(e)),
                "" | "back" | "cancel" | "close" | "subtitles" => {}
                _ => return off.is_some(),
            }
            false
        });
        if let (Some(off), Some(track)) = (off, track) {
            let selected = flag(&off, c"AXSelected").or_else(|| subtitle_toggle_state(&off));
            let enable = subtitle_choice(action, previous, selected, secondary);
            return Some((if enable { track } else { off }, enable));
        }
        if dialog {
            break;
        }
    }
    None
}

// In some browser AX trees the button is unnamed and its accessible text
// belongs to a nested AXStaticText, including Jellyfin's Off row.
fn button_text(button: &OwnedCf) -> String {
    let mut name = String::new();
    find_element(retain(button), |node| {
        if let Some(text) = [c"AXTitle", c"AXDescription", c"AXValue", c"AXHelp"]
            .into_iter()
            .filter_map(|key| attribute_text(node, key))
            .find(|s| !s.trim().is_empty())
        {
            name = text;
            return true;
        }
        false
    });
    name
}

fn video_source(url: &str, jellyfin_title: bool) -> Option<VideoSource> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, address) = rest.split_at(host_end);
    let host = authority
        .rsplit('@')
        .next()?
        .split(':')
        .next()?
        .to_ascii_lowercase();
    let (page, fragment) = address.split_once('#').unwrap_or((address, ""));
    let (path, query) = page.split_once('?').unwrap_or((page, ""));
    if host == "youtube.com" || host.ends_with(".youtube.com") {
        let has_video = query
            .split('&')
            .any(|pair| pair.strip_prefix("v=").is_some_and(|id| !id.is_empty()));
        return (path == "/watch" && has_video
            || path
                .strip_prefix("/embed/")
                .is_some_and(|id| !id.is_empty()))
        .then_some(VideoSource::YouTube);
    }
    let route = fragment.trim_start_matches(['!', '/']).split('?').next()?;
    ((jellyfin_title || path.split('/').any(|part| part == "web"))
        && (matches!(route, "video" | "videoosd.html")
            || route.ends_with("/videoosd.html")
            || path.ends_with("/video")
            || path.ends_with("/videoosd.html")))
    .then_some(VideoSource::Jellyfin)
}

fn focused_document(app: &OwnedCf) -> Option<OwnedCf> {
    let mut element = app.attribute(c"AXFocusedUIElement").ok()?;
    let mut document = None;
    for _ in 0..16 {
        if is_web_area(&element)
            && (document.is_none()
                || attribute_text(&element, c"AXURL")
                    .is_some_and(|url| url.starts_with("https://") || url.starts_with("http://")))
        {
            document = Some(retain(&element));
        }
        let Ok(parent) = element.attribute(c"AXParent") else {
            break;
        };
        element = parent;
    }
    document
}

fn jellyfin_player(page: &OwnedCf, jellyfin_title: bool) -> bool {
    let mut rewind = false;
    let mut forward = false;
    find_element(retain(page), |element| {
        if flag(element, c"AXHidden") == Some(true) {
            return false;
        }
        // Gecko exposes DOM identifiers and button labels, while WebKit and
        // Chromium also expose the CSS classes of Jellyfin's player.
        if element
            .attribute(c"AXDOMIdentifier")
            .is_ok_and(|id| id.is(c"videoOsdPage"))
            || has_dom_class(
                element,
                &[
                    "osdPositionSlider",
                    "htmlvideoplayer",
                    "videoOsdBottom-maincontrols",
                ],
            )
        {
            return true;
        }
        if element
            .attribute(c"AXRole")
            .is_ok_and(|role| role.is(c"AXButton"))
        {
            for attribute in [c"AXTitle", c"AXDescription", c"AXHelp"] {
                let label = attribute_text(element, attribute).unwrap_or_default();
                rewind |= label.eq_ignore_ascii_case("Rewind (J)")
                    || jellyfin_title && label.ends_with(" (J)");
                forward |= label.eq_ignore_ascii_case("Fast Forward (L)")
                    || jellyfin_title && label.ends_with(" (L)");
            }
        }
        rewind && forward
    })
    .is_some()
}

fn attribute_text(element: &OwnedCf, name: &CStr) -> Option<String> {
    text(&element.attribute(name).ok()?)
}

fn text(value: &OwnedCf) -> Option<String> {
    unsafe {
        let kind = CFGetTypeID(value.0);
        let string = if kind == CFURLGetTypeID() {
            CFURLGetString(value.0)
        } else if kind == CFStringGetTypeID() {
            value.0
        } else {
            return None;
        };
        let mut buffer = [0; 4096];
        if string.is_null()
            || CFStringGetCString(
                string,
                buffer.as_mut_ptr(),
                buffer.len() as isize,
                0x0800_0100,
            ) == 0
        {
            return None;
        }
        CStr::from_ptr(buffer.as_ptr())
            .to_str()
            .ok()
            .map(str::to_owned)
    }
}

fn retain(value: &OwnedCf) -> OwnedCf {
    // CFRetain returns the same non-null reference, with an additional owner.
    OwnedCf(unsafe { CFRetain(value.0) })
}

fn is_web_area(element: &OwnedCf) -> bool {
    element
        .attribute(c"AXRole")
        .is_ok_and(|role| role.is(c"AXWebArea"))
        && flag(element, c"AXHidden") != Some(true)
}

fn has_dom_class(element: &OwnedCf, classes_to_match: &[&str]) -> bool {
    let Ok(classes) = element.attribute(c"AXDOMClassList") else {
        return false;
    };
    if unsafe { CFGetTypeID(classes.0) != CFArrayGetTypeID() } {
        return text(&classes).is_some_and(|list| {
            list.split_ascii_whitespace()
                .any(|item| classes_to_match.contains(&item))
        });
    }
    (0..unsafe { CFArrayGetCount(classes.0) }.min(32)).any(|index| {
        let raw = unsafe { CFArrayGetValueAtIndex(classes.0, index) };
        if raw.is_null() {
            return false;
        }
        let item = OwnedCf(unsafe { CFRetain(raw) });
        text(&item).is_some_and(|name| classes_to_match.contains(&name.as_str()))
    })
}

fn duration(node: &OwnedCf, attribute: &CStr) -> Option<u32> {
    clock_seconds(&text(&node.attribute(attribute).ok()?)?)
}

fn clock_seconds(clock: &str) -> Option<u32> {
    let mut parts = clock.trim().rsplitn(3, ':');
    let seconds = parts
        .next()?
        .parse::<u32>()
        .ok()
        .filter(|seconds| *seconds < 60)?;
    let minutes = parts.next()?.parse::<u32>().ok()?;
    let hours = parts
        .next()
        .map(str::parse::<u32>)
        .transpose()
        .ok()?
        .unwrap_or(0);
    let total = hours
        .checked_mul(3600)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)?;
    (total > 0).then_some(total)
}

fn flag(element: &OwnedCf, name: &CStr) -> Option<bool> {
    let value = element.attribute(name).ok()?;
    unsafe {
        if CFEqual(value.0, kCFBooleanTrue) {
            return Some(true);
        }
        if CFEqual(value.0, kCFBooleanFalse) {
            return Some(false);
        }
        let mut number = 0_i32;
        if CFGetTypeID(value.0) == CFNumberGetTypeID()
            && CFNumberGetValue(value.0, 3, (&mut number as *mut i32).cast()) != 0
        {
            return match number {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            };
        }
        None
    }
}

fn find_element(root: OwnedCf, matches: impl FnMut(&OwnedCf) -> bool) -> Option<OwnedCf> {
    let children = OwnedCf::string(c"AXChildren")?;
    search_elements(root, matches, |element, limit, pending| {
        let mut result = null();
        let status = unsafe {
            AXUIElementCopyAttributeValues(element.0, children.0, 0, limit as isize, &mut result)
        };
        if let Some(array) = OwnedCf::new(result).filter(|_| status == 0) {
            for index in 0..unsafe { CFArrayGetCount(array.0) } {
                let child = unsafe { CFArrayGetValueAtIndex(array.0, index) };
                if !child.is_null() {
                    pending.extend(OwnedCf::new(unsafe { CFRetain(child) }));
                }
            }
        }
    })
}

fn search_elements<T>(
    root: T,
    mut matches: impl FnMut(&T) -> bool,
    mut enqueue: impl FnMut(&T, usize, &mut VecDeque<T>),
) -> Option<T> {
    let mut pending = VecDeque::from([root]);
    let deadline = Instant::now() + Duration::from_millis(200);
    for remaining in (0_usize..200).rev() {
        if Instant::now() >= deadline {
            break;
        }
        let element = pending.pop_front()?;
        if matches(&element) {
            return Some(element);
        }
        // Queued nodes consume the next visits in breadth-first order.
        // Avoid AX calls and retains for children beyond that budget.
        let limit = remaining.saturating_sub(pending.len()).min(64);
        if limit > 0 {
            enqueue(&element, limit, &mut pending);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{
        clock_seconds, handle, library_url, subtitle_choice, video_source, PlaybackAction, Player,
        VideoSource,
    };

    #[test]
    fn player_search_only_requests_children_it_can_visit_in_breadth_first_order() {
        for (width, target, expected_calls) in
            [(64, None, 4), (2, Some(199), 100), (1, Some(199), 199)]
        {
            let mut visited = Vec::new();
            let mut calls = 0;
            let mut retained = 0;
            let found = super::search_elements(
                0_usize,
                |&node| {
                    visited.push(node);
                    Some(node) == target
                },
                |&node, limit, pending| {
                    assert!((1..=64).contains(&limit));
                    let n = limit.min(width);
                    pending.extend((1..=n).map(|child| node * width + child));
                    calls += 1;
                    retained += n;
                },
            );
            assert_eq!(found, target);
            assert!(visited.into_iter().eq(0..200));
            assert_eq!((calls, retained), (expected_calls, 199));
        }
    }

    #[test]
    fn library_keeps_the_active_origin_and_discards_player_parameters() {
        assert_eq!(
            library_url("http://[::1]:8096/prefix/web/index.html?auth=temporary#!/video?id=1")
                .as_deref(),
            Some("http://[::1]:8096/prefix/web/index.html#!/home")
        );
        assert_eq!(
            library_url("https://host/web/#/video?item=12").as_deref(),
            Some("https://host/web/#/home")
        );
        assert_eq!(
            library_url("https://host/web/video").as_deref(),
            Some("https://host/web/#/home")
        );
        assert_eq!(
            library_url("https://host/web/index.html#!/videoosd.html?id=1").as_deref(),
            Some("https://host/web/index.html#!/home.html")
        );
        for url in [
            "https://user:secret@host/web/index.html#!/video",
            "http:///web/#/video",
            "file:///web/#/video",
            "https://host/other",
            "https://invalid host/web/#/video",
        ] {
            assert_eq!(library_url(url), None);
        }
    }

    #[test]
    fn subtitle_toggle_prefers_the_visible_menu_over_cached_state() {
        use PlaybackAction::{SetCaptions, ToggleCaptions};
        assert!(subtitle_choice(ToggleCaptions, true, Some(true), false));
        assert!(!subtitle_choice(ToggleCaptions, false, Some(false), false));
        assert!(!subtitle_choice(ToggleCaptions, false, None, true));
        assert!(subtitle_choice(ToggleCaptions, false, None, false));
        assert!(!subtitle_choice(ToggleCaptions, true, None, false));
        assert!(!subtitle_choice(
            SetCaptions(false),
            false,
            Some(true),
            false
        ));
    }

    #[test]
    fn browser_uses_player_keys_instead_of_global_media_keys() {
        let browser = Player::identify("com.apple.Safari").unwrap();
        assert_eq!(browser.shortcut("play_pause"), Some((49, 0)));
        assert_eq!(browser.shortcut("home"), Some((3, 0)));
        assert_eq!(browser.shortcut("menu"), None);
        assert!(!handle("menu"));
        assert!(Player::identify("com.spotify.client").is_none());
        assert!(
            Player::identify("app.zen-browser.zen").is_some_and(|player| player == Player::Browser)
        );
    }

    #[test]
    fn playback_duration_uses_observed_clock_text() {
        assert_eq!(clock_seconds("05:20"), Some(320));
        assert_eq!(clock_seconds("1:40:03"), Some(6003));
        assert_eq!(clock_seconds("0:00"), None);
        assert_eq!(clock_seconds("12:60"), None);
    }

    #[test]
    fn video_detection_requires_a_player_route() {
        assert_eq!(
            video_source("https://www.youtube.com/watch?v=demo", false),
            Some(VideoSource::YouTube)
        );
        assert_eq!(
            video_source(
                "http://example.test:8096/jellyfin/web/index.html#!/video",
                false
            ),
            Some(VideoSource::Jellyfin)
        );
        assert_eq!(
            video_source("https://video.test/web/#/video", false),
            Some(VideoSource::Jellyfin)
        );
        assert_eq!(
            video_source("https://video.test/custom/#/video", true),
            Some(VideoSource::Jellyfin)
        );
        for page in [
            "https://youtube.com/",
            "https://youtube.com/watch",
            "https://youtube.com.example.test/watch?v=demo",
            "https://youtube.com@example.test/watch?v=demo",
            "https://example.test/web/#/home",
            "https://example.test/custom/#/video",
        ] {
            assert_eq!(video_source(page, false), None, "{page}");
        }
    }
}
