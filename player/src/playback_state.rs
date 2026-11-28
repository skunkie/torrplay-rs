// SPDX-FileCopyrightText: 2026 TorrPlay
//
// SPDX-License-Identifier: MIT

use std::rc::Rc;

use serde_json::Value;

pub const PROPERTIES: [&str; 8] = [
    "time-pos",
    "duration",
    "seekable",
    "pause",
    "volume",
    "mute",
    "eof-reached",
    "track-list",
];

// track-list includes mpv's technical metadata for every stream in the file.
const MAX_MESSAGE_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Subtitle,
}

impl TrackKind {
    pub fn property(self) -> &'static str {
        match self {
            Self::Audio => "aid",
            Self::Subtitle => "sid",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Track {
    pub id: u64,
    pub kind: TrackKind,
    pub title: Option<String>,
    pub language: Option<String>,
    pub selected: bool,
}

impl Track {
    fn from_mpv(value: &Value) -> Option<Self> {
        let kind = match value["type"].as_str()? {
            "audio" => TrackKind::Audio,
            "sub" => TrackKind::Subtitle,
            _ => return None,
        };
        let text = |key: &str| {
            value[key].as_str().and_then(|text| {
                let text = text.trim();
                (!text.is_empty()).then(|| text.to_owned())
            })
        };
        Some(Self {
            id: value["id"].as_u64()?,
            kind,
            title: text("title"),
            language: text("lang").filter(|language| language != "und"),
            selected: value["selected"].as_bool().unwrap_or(false),
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct PlaybackState {
    pub position: f64,
    pub position_known: bool,
    pub duration: Option<f64>,
    pub seekable: bool,
    pub paused: bool,
    pub volume: f64,
    pub muted: bool,
    pub ended: bool,
}

impl Default for PlaybackState {
    fn default() -> Self {
        Self {
            position: 0.0,
            position_known: false,
            duration: None,
            seekable: false,
            paused: false,
            volume: 100.0,
            muted: false,
            ended: false,
        }
    }
}

impl PlaybackState {
    fn apply(&mut self, event: &Value) {
        if event["event"].as_str() != Some("property-change") {
            return;
        }
        let data = &event["data"];
        match event["name"].as_str() {
            Some("time-pos") => {
                self.position_known = data.is_number();
                self.position = data.as_f64().unwrap_or(0.0).max(0.0);
            }
            Some("duration") => self.duration = data.as_f64().filter(|duration| *duration > 0.0),
            Some("seekable") => self.seekable = data.as_bool().unwrap_or(false),
            Some("pause") => self.paused = data.as_bool().unwrap_or(false),
            Some("volume") => self.volume = data.as_f64().unwrap_or(self.volume).clamp(0.0, 100.0),
            Some("mute") => self.muted = data.as_bool().unwrap_or(false),
            Some("eof-reached") => self.ended = data.as_bool().unwrap_or(false),
            _ => {}
        }
    }
}

/// mpv sends newline-delimited JSON. Ignore oversized events through their
/// newline so their trailing bytes cannot be mistaken for a separate event.
#[derive(Default)]
pub struct PlaybackEvents {
    pending: Vec<u8>,
    discard: bool,
    pub state: PlaybackState,
    pub tracks: Rc<[Track]>,
}

impl PlaybackEvents {
    pub fn receive(&mut self, bytes: &[u8]) {
        for segment in bytes.split_inclusive(|byte| *byte == b'\n') {
            let complete = segment.ends_with(b"\n");
            self.discard |= self.pending.len() + segment.len() > MAX_MESSAGE_BYTES;
            if !self.discard {
                self.pending.extend_from_slice(segment);
            }
            if complete {
                if !self.discard
                    && let Ok(event) = serde_json::from_slice::<Value>(&self.pending)
                {
                    if event["event"].as_str() == Some("property-change")
                        && event["name"].as_str() == Some("track-list")
                    {
                        let tracks: Vec<_> = event["data"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(Track::from_mpv)
                            .collect();
                        if self.tracks.as_ref() != tracks {
                            self.tracks = tracks.into();
                        }
                    } else {
                        self.state.apply(&event);
                    }
                }
                self.pending.clear();
                self.discard = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_split_events_and_clears_unavailable_properties() {
        let mut events = PlaybackEvents::default();
        events.receive(br#"{"event":"property-change","name":"duration","data":"#);
        assert_eq!(events.state.duration, None);
        events
            .receive(b"20}\n{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":3.5}\n");
        assert_eq!(events.state.duration, Some(20.0));
        assert_eq!(events.state.position, 3.5);
        events.receive(b"{\"event\":\"property-change\",\"name\":\"duration\"}\n");
        assert_eq!(events.state.duration, None);
    }

    #[test]
    fn resumes_after_an_oversized_event() {
        let mut events = PlaybackEvents::default();
        for _ in 0..3 {
            events.receive(&[b'x'; MAX_MESSAGE_BYTES / 2]);
        }
        events.receive(b"{\"event\":\"property-change\",\"name\":\"pause\",\"data\":true}\n");
        assert!(!events.state.paused);
        events.receive(b"{\"event\":\"property-change\",\"name\":\"mute\",\"data\":true}\n");
        assert!(events.state.muted);
    }

    #[test]
    fn lists_named_tracks_and_follows_selection_changes_from_mpv() {
        let mut events = PlaybackEvents::default();
        events.receive(br#"{"event":"property-change","name":"track-list","data":[{"type":"video","id":1},{"type":"audio","id":2,"title":"Commentary","lang":"eng","selected":true},{"type":"sub","id":2,"lang":"und"}]}
"#);
        assert_eq!(events.tracks.len(), 2);
        assert_eq!(events.tracks[0].title.as_deref(), Some("Commentary"));
        assert!(events.tracks[0].selected);
        assert_eq!(events.tracks[1].kind, TrackKind::Subtitle);
        assert_eq!(events.tracks[1].language, None);
        assert!(!events.tracks[1].selected);
        events.receive(br#"{"event":"property-change","name":"track-list","data":[{"type":"audio","id":2},{"type":"sub","id":2,"selected":true}]}
"#);
        assert!(!events.tracks[0].selected);
        assert!(events.tracks[1].selected);
        events.receive(
            br#"{"event":"property-change","name":"track-list"}
"#,
        );
        assert!(events.tracks.is_empty());
    }
}
