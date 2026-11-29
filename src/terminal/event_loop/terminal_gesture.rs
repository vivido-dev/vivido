//! Normalized input and its original terminal-byte fallback.

// Rust guideline compliant 2026-10-07

#[cfg(any(target_os = "macos", target_os = "linux"))]
use vivid_protocol::terminal_input::{Event, KeyPhase, MAX_HELD, MAX_TEXT};
use vivid_protocol::terminal_input::{Key, MAX_PASTE, TextSource};

use super::input_relay::Frame;

/// One keyboard gesture with its original legacy encoding.
pub struct TerminalGesture {
    kind: Gesture,
    legacy: Vec<u8>,
}

enum Gesture {
    Key(Key, Option<String>),
    Text(TextSource, String),
    Paste(String),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Oversized,
}

impl TerminalGesture {
    /// Creates a key transition and its independent native text commit.
    pub(crate) const fn key(key: Key, text: Option<String>, legacy: Vec<u8>) -> Self {
        Self { kind: Gesture::Key(key, text), legacy }
    }

    /// Creates one IME commit with its legacy representation.
    pub(crate) const fn text(text: String, legacy: Vec<u8>) -> Self {
        Self { kind: Gesture::Text(TextSource::InputMethod, text), legacy }
    }

    /// Creates one paste gesture with its legacy representation.
    pub(crate) const fn paste(text: String, legacy: Vec<u8>) -> Self {
        Self { kind: Gesture::Paste(text), legacy }
    }

    pub(super) fn bytes(&self) -> usize {
        let text = match &self.kind {
            Gesture::Text(_, text) | Gesture::Paste(text) => text.len(),
            Gesture::Key(key, text) => key.logical.len() + text.as_ref().map_or(0, String::len),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Gesture::Oversized => MAX_PASTE + 1,
        };
        text.max(self.legacy.len())
    }

    pub(crate) fn into_legacy(self) -> Vec<u8> {
        self.legacy
    }

    #[cfg(any(target_os = "macos", windows))]
    pub(crate) fn into_relay(self) -> Frame {
        if self.bytes() > MAX_PASTE + 12 {
            return Frame::OversizedGesture;
        }
        let Self { kind, legacy } = self;
        match kind {
            Gesture::Key(key, text) => Frame::Key {
                usage: key.usage,
                logical: key.logical,
                location: key.location as u8,
                modifiers: key.modifiers,
                phase: key.phase as u8,
                text,
                legacy,
            },
            Gesture::Text(TextSource::Layout, text) => Frame::Layout { text, legacy },
            Gesture::Text(TextSource::InputMethod, text) => Frame::Text { text, legacy },
            Gesture::Paste(text) => Frame::Paste { text, legacy },
            #[cfg(target_os = "macos")]
            Gesture::Oversized => Frame::OversizedGesture,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn from_relay(frame: Frame) -> std::io::Result<Self> {
        fn invalid() -> std::io::Error {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid terminal gesture")
        }

        let gesture = match frame {
            Frame::Key { usage, logical, location, modifiers, phase, text, legacy } => {
                let location = match location {
                    0 => vivid_protocol::terminal_input::KeyLocation::Standard,
                    1 => vivid_protocol::terminal_input::KeyLocation::Left,
                    2 => vivid_protocol::terminal_input::KeyLocation::Right,
                    3 => vivid_protocol::terminal_input::KeyLocation::Numpad,
                    _ => return Err(invalid()),
                };
                let phase = match phase {
                    0 => KeyPhase::Press,
                    1 => KeyPhase::Repeat,
                    2 => KeyPhase::Release,
                    _ => return Err(invalid()),
                };
                Self::key(Key { usage, logical, location, modifiers, phase }, text, legacy)
            },
            Frame::Text { text, legacy } => Self::text(text, legacy),
            Frame::Layout { text, legacy } => {
                Self { kind: Gesture::Text(TextSource::Layout, text), legacy }
            },
            Frame::Paste { text, legacy } => Self::paste(text, legacy),
            Frame::OversizedGesture => Self { kind: Gesture::Oversized, legacy: Vec::new() },
            _ => return Err(invalid()),
        };
        // A maximum-size paste can carry the extra bytes of a bracketed-paste wrapper.
        if gesture.bytes() > MAX_PASTE + 12 {
            return Err(invalid());
        }
        Ok(gesture)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn into_events(self, held: &mut [bool; 0xe8]) -> Option<Vec<Event>> {
        match self.kind {
            Gesture::Key(key, commit) => {
                let mut events = Vec::with_capacity(2);
                if key.usage != 0 {
                    let index = usize::from(key.usage);
                    let current = *held.get(index)?;
                    let allowed = match key.phase {
                        KeyPhase::Press => !current,
                        KeyPhase::Repeat | KeyPhase::Release => current,
                    };
                    if !allowed {
                        return Some(events);
                    }
                    if key.phase == KeyPhase::Press
                        && held.iter().filter(|value| **value).count() >= MAX_HELD
                    {
                        return None;
                    }
                    held[index] = key.phase != KeyPhase::Release;
                }
                events.push(Event::Key(key));
                if let Some(text) = commit {
                    if text.len() > MAX_TEXT {
                        return None;
                    }
                    if !text.is_empty() {
                        events.push(Event::Text { source: TextSource::Layout, text });
                    }
                }
                Some(events)
            },
            Gesture::Text(source, text) if text.len() <= MAX_TEXT => {
                Some(if text.is_empty() { vec![] } else { vec![Event::Text { source, text }] })
            },
            Gesture::Paste(text) if text.len() <= MAX_PASTE => {
                if text.is_empty() {
                    return Some(vec![]);
                }
                let mut events = vec![Event::PasteBegin(text.len() as u64)];
                let mut remaining = text.as_str();
                while !remaining.is_empty() {
                    let end = remaining.floor_char_boundary(remaining.len().min(MAX_TEXT));
                    let (chunk, rest) = remaining.split_at(end);
                    events.push(Event::PasteChunk(chunk.to_owned()));
                    remaining = rest;
                }
                events.push(Event::PasteEnd);
                Some(events)
            },
            Gesture::Text(..) | Gesture::Paste(_) => None,
            Gesture::Oversized => None,
        }
    }
}

impl std::fmt::Debug for TerminalGesture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalGesture").finish_non_exhaustive()
    }
}
