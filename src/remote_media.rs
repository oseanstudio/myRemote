use plist::Value as Plist;

use crate::keyed_archive::{self, class, dictionary, uid};
use crate::opack::Value;
use crate::{JellyfinButtons, PlaybackState, VideoSource};

const VOLUME: u64 = 0x0100;
const SKIP_FORWARD: u64 = 0x0200;
const SKIP_BACKWARD: u64 = 0x0400;
const NEXT_TRACK: u64 = 0x0004;
const PLAY: u64 = 0x0001;
const PAUSE: u64 = 0x0002;
const FAST_FORWARD: u64 = 0x0010;
const REWIND: u64 = 0x0020;

// Always start with 2.19's media capabilities. Only expose a selected
// Jellyfin control if it is usable in the current foreground player.
pub(crate) fn advertised(
    playback: Option<PlaybackState>,
    buttons: JellyfinButtons,
) -> Option<PlaybackState> {
    playback.map(|mut state| {
        let jellyfin = state.source == VideoSource::Jellyfin;
        state.library_available &= jellyfin && buttons.guide;
        state.intro_available &= jellyfin && buttons.skip_intro;
        if jellyfin && !buttons.subtitles {
            state.captions = None;
        }
        state
    })
}

pub(crate) fn flags(playback: Option<PlaybackState>) -> u64 {
    VOLUME
        | playback.map_or(0, |state| {
            SKIP_FORWARD
                | SKIP_BACKWARD
                | FAST_FORWARD
                | REWIND
                | if state.intro_available { NEXT_TRACK } else { 0 }
                | state.playing.map_or(0, |_| PLAY | PAUSE)
        })
}

pub(crate) fn now_playing(playback: Option<PlaybackState>) -> Value {
    // TVRemoteCore expects a keyed archive in NowPlayingInfoKey. The object
    // shape is also visible in the public Apple TV capture in pyatv issue #2325.
    let mut objects = vec![Plist::String("$null".into()), Plist::Boolean(false)];
    let mut add = |value| {
        objects.push(value);
        uid((objects.len() - 1) as u64)
    };
    let info_class = add(class("TVRCNowPlayingInfo"));
    let (identifier, metadata, playback_state, rate, captions, has_captions) = match playback {
        Some(state) => {
            let source = match state.source {
                VideoSource::Jellyfin => "Jellyfin",
                VideoSource::YouTube => "YouTube",
            };
            let id = add(Plist::String(format!("myRemote.{source}")));
            let title = add(Plist::String(source.into()));
            let meta_class = add(class("TVRCNowPlayingMetadata"));
            let duration = state
                .duration_seconds
                .map_or_else(|| uid(0), |seconds| add(Plist::Real(f64::from(seconds))));
            let metadata = add(dictionary([
                ("title", title),
                ("duration", duration),
                ("$class", meta_class),
            ]));
            let playback_state = add(Plist::Integer(
                state
                    .playing
                    .map_or(0, |playing| if playing { 1 } else { 2 })
                    .into(),
            ));
            let rate = add(Plist::Real(if state.playing == Some(true) {
                1.0
            } else {
                0.0
            }));
            let captions = state
                .captions
                .map_or_else(|| uid(0), |enabled| add(Plist::Boolean(enabled)));
            let has_captions = add(Plist::Boolean(state.captions.is_some()));
            (id, metadata, playback_state, rate, captions, has_captions)
        }
        None => (uid(0), uid(0), uid(0), uid(0), uid(0), uid(0)),
    };
    objects[1] = dictionary([
        ("$class", info_class),
        ("playerIdentifier", identifier.clone()),
        ("identifier", identifier),
        ("metadata", metadata),
        ("playbackState", playback_state),
        ("playbackRate", rate),
        ("captionsEnabled", captions),
        ("hasValidCaptionOptions", has_captions),
    ]);
    Value::dict(vec![Value::kv(
        "NowPlayingInfoKey",
        Value::Bytes(keyed_archive::encode(
            "NSKeyedArchiver",
            dictionary([("root", uid(1))]),
            objects,
        )),
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_controls_are_independent_and_require_an_available_action() {
        let player = PlaybackState {
            source: VideoSource::Jellyfin,
            library_available: true,
            intro_available: true,
            captions: Some(false),
            playing: Some(true),
            duration_seconds: None,
        };
        for mask in 0..8 {
            let buttons = JellyfinButtons {
                guide: mask & 1 != 0,
                subtitles: mask & 2 != 0,
                skip_intro: mask & 4 != 0,
            };
            let shown = advertised(Some(player), buttons).unwrap();
            assert_eq!(shown.library_available, buttons.guide);
            assert_eq!(shown.captions.is_some(), buttons.subtitles);
            assert_eq!(
                flags(Some(shown)),
                if buttons.skip_intro { 0x737 } else { 0x733 }
            );
            let absent = PlaybackState {
                library_available: false,
                intro_available: false,
                captions: None,
                ..player
            };
            assert_eq!(advertised(Some(absent), buttons), Some(absent));
            let youtube = PlaybackState {
                source: VideoSource::YouTube,
                ..player
            };
            assert_eq!(
                advertised(Some(youtube), buttons),
                advertised(Some(youtube), JellyfinButtons::default())
            );
        }
    }
}
