use plist::Value as Plist;

use crate::keyed_archive::{self, class, dictionary, uid};
use crate::opack::Value;
use crate::{PlaybackAction, PlaybackState, VideoSource};

const VOLUME: u64 = 0x0100;
const SKIP_FORWARD: u64 = 0x0200;
const SKIP_BACKWARD: u64 = 0x0400;
const PLAY: u64 = 0x0001;
const PAUSE: u64 = 0x0002;
const NEXT_TRACK: u64 = 0x0004;
const FAST_FORWARD: u64 = 0x0010;
const REWIND: u64 = 0x0020;

pub(crate) fn flags(playback: Option<PlaybackState>) -> u64 {
    VOLUME
        | if intro(playback) { NEXT_TRACK } else { 0 }
        | playback.map_or(0, |state| {
            SKIP_FORWARD
                | SKIP_BACKWARD
                | FAST_FORWARD
                | REWIND
                | state.playing.map_or(0, |_| PLAY | PAUSE)
        })
}

pub(crate) fn guide(playback: Option<PlaybackState>) -> bool {
    playback.is_some_and(|p| p.source == VideoSource::Jellyfin && p.library_available)
}

pub(crate) fn intro(playback: Option<PlaybackState>) -> bool {
    playback.is_some_and(|p| p.source == VideoSource::Jellyfin && p.intro_available)
}

// InSight has no custom action field. Experiment with the separate Up Next
// request, using only local opaque identifiers. Never transmit a browser URL.
struct Card {
    title: &'static str,
    id: &'static str,
    url: &'static str,
    action: PlaybackAction,
}

fn cards(playback: Option<PlaybackState>) -> impl Iterator<Item = Card> {
    [
        Card {
            title: "Jellyfin Library",
            id: "myremote.library",
            url: "myremote://jellyfin/library",
            action: PlaybackAction::OpenLibrary,
        },
        Card {
            title: "Toggle Subtitles",
            id: "myremote.subtitles",
            url: "myremote://jellyfin/subtitles",
            action: PlaybackAction::ToggleCaptions,
        },
        Card {
            title: "Skip Intro",
            id: "myremote.intro",
            url: "myremote://jellyfin/intro",
            action: PlaybackAction::SkipIntro,
        },
    ]
    .into_iter()
    .filter(move |card| match card.action {
        PlaybackAction::OpenLibrary => guide(playback),
        PlaybackAction::ToggleCaptions => {
            playback.is_some_and(|p| p.source == VideoSource::Jellyfin && p.captions.is_some())
        }
        PlaybackAction::SkipIntro => intro(playback),
        _ => false,
    })
}

pub(crate) fn card_action(
    playback: Option<PlaybackState>,
    content: &Value,
) -> Option<PlaybackAction> {
    let id = content.get("IdentifierKey");
    let url = content.get("TVRCURLKey");
    if id.is_none() && url.is_none() {
        return None;
    }
    cards(playback)
        .find(|card| {
            id.is_none_or(|id| id.as_str() == Some(card.id))
                && url.is_none_or(|url| url.as_str() == Some(card.url))
                && content
                    .get("KindKey")
                    .is_none_or(|kind| kind.as_int() == Some(1))
        })
        .map(|card| card.action)
}

pub(crate) fn up_next(playback: Option<PlaybackState>) -> Value {
    let mut objects = vec![Plist::String("$null".into()), Plist::Boolean(false)];
    let mut add = |value| {
        objects.push(value);
        uid((objects.len() - 1) as u64)
    };
    let array = add(class("NSArray"));
    let entry = add(class("TVRCUpNextInfo"));
    let media = add(class("TVRCMediaInfo"));
    let url = add(class("NSURL"));
    let service = add(Plist::String("myRemote".into()));
    let mut items = Vec::new();
    for card in cards(playback) {
        let title = add(Plist::String(card.title.into()));
        let identifier = add(Plist::String(card.id.into()));
        let relative = add(Plist::String(card.url.into()));
        let action = add(dictionary([
            ("$class", url.clone()),
            ("NS.relative", relative),
            ("NS.base", uid(0)),
        ]));
        let info = add(dictionary([
            ("$class", media.clone()),
            ("identifier", identifier),
            ("title", title),
            ("kind", Plist::Integer(1.into())),
            ("isAppleOriginal", Plist::Boolean(false)),
        ]));
        items.push(add(dictionary([
            ("$class", entry.clone()),
            ("mediaInfo", info),
            ("service", service.clone()),
            ("actionURL", action),
            ("isAppleOriginal", Plist::Boolean(false)),
            ("artworkNeedsCornerBlur", Plist::Boolean(false)),
        ])));
    }
    objects[1] = dictionary([("$class", array), ("NS.objects", Plist::Array(items))]);
    Value::dict(vec![
        Value::kv(
            "UpNextInfosKey",
            Value::Bytes(keyed_archive::encode(
                "NSKeyedArchiver",
                dictionary([("root", uid(1))]),
                objects,
            )),
        ),
        Value::kv("PaginationTokenKey", Value::Null),
    ])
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
