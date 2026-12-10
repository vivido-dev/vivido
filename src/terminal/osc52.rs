//! OSC 52 selectors and emulated selection storage.

use std::sync::Arc;

use smallvec::SmallVec;

use super::term::ClipboardType;

/// Bound retained clipboard text and replies from native providers.
pub(crate) const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// Largest base64 payload that can hold the maximum text.
pub(crate) const MAX_ENCODED_BYTES: usize = MAX_TEXT_BYTES.div_ceil(3) * 4;

/// An OSC 52 selection list in preference order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Targets(SmallVec<[u8; 12]>);

impl Targets {
    pub(super) fn parse(selectors: &[u8]) -> Option<Self> {
        let selectors = if selectors.is_empty() { b"s0" } else { selectors };
        let mut targets = SmallVec::new();
        for &selector in selectors {
            if !matches!(selector, b'c' | b'p' | b'q' | b's' | b'0'..=b'7') {
                return None;
            }
            if !targets.contains(&selector) {
                targets.push(selector);
            }
        }
        Some(Self(targets))
    }

    pub(super) fn reply_selector(&self) -> String {
        self.0.iter().copied().map(char::from).collect()
    }

    pub(crate) fn resolve(&self, has_primary: bool) -> SmallVec<[Target; 11]> {
        let mut resolved = SmallVec::new();
        for &selector in &self.0 {
            let target = match selector {
                b'c' => Target::Native(ClipboardType::Clipboard),
                b'p' if !has_primary => Target::Buffer(0),
                b'p' => Target::Native(ClipboardType::Selection),
                b'q' => Target::Buffer(1),
                b's' if has_primary => Target::Native(ClipboardType::Selection),
                b's' => Target::Native(ClipboardType::Clipboard),
                digit => Target::Buffer(digit - b'0' + 2),
            };
            if !resolved.contains(&target) {
                resolved.push(target);
            }
        }
        resolved
    }
}

/// One resolved OSC 52 destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
    Native(ClipboardType),
    Buffer(u8),
}

impl Target {
    pub(crate) fn name(self) -> String {
        match self {
            Self::Native(ClipboardType::Clipboard) => "clipboard".into(),
            Self::Native(ClipboardType::Selection) | Self::Buffer(0) => "primary selection".into(),
            Self::Buffer(1) => "secondary selection".into(),
            Self::Buffer(index) => format!("cut buffer {}", index - 2),
        }
    }
}

#[derive(Default)]
pub(super) struct Buffers([Option<Arc<str>>; 10]);

impl Buffers {
    pub(super) fn load(&self, index: u8) -> Option<String> {
        let value = self.0.get(usize::from(index))?.as_deref()?;
        Some(value.to_owned())
    }

    pub(super) fn store(&mut self, index: u8, text: Arc<str>) {
        if let Some(slot) = self.0.get_mut(usize::from(index)) {
            *slot = (!text.is_empty()).then_some(text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_default_and_explicit_selectors_in_order() {
        let defaults = Targets::parse(b"").unwrap();
        assert_eq!(defaults.reply_selector(), "s0");
        assert_eq!(
            *defaults.resolve(true),
            [Target::Native(ClipboardType::Selection), Target::Buffer(2)],
        );
        assert_eq!(
            *defaults.resolve(false),
            [Target::Native(ClipboardType::Clipboard), Target::Buffer(2)],
        );
        let explicit = Targets::parse(b"qsppc01234567").unwrap();
        assert_eq!(explicit.reply_selector(), "qspc01234567");
        assert_eq!(explicit.resolve(false).len(), 11);
        assert!(Targets::parse(b"qx").is_none());
    }

    #[test]
    fn cut_buffers_and_secondary_are_private_and_clear_individually() {
        let mut pane = Buffers::default();
        let other_pane = Buffers::default();
        let text: Arc<str> = "contents".into();
        pane.store(1, Arc::clone(&text));
        pane.store(9, text);
        pane.store(1, "".into());
        assert_eq!(pane.load(1), None);
        assert_eq!(pane.load(9).as_deref(), Some("contents"));
        assert_eq!(other_pane.load(9), None);
    }
}
