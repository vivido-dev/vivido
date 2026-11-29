//! Bounded native input relay shared by the macOS and Windows SSH transports.

// Rust guideline compliant 2026-10-07

use std::sync::atomic::Ordering;
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Weak};

use super::{ServiceShared, lock};
use crate::terminal::event::WindowSize;
use crate::terminal::event_loop::TerminalGesture;
use crate::terminal::event_loop::input_relay::{Frame, LEGACY_CHUNK};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::Listener;

#[cfg(target_os = "macos")]
type Peer = crate::terminal::tty::InputPeer;
#[cfg(windows)]
type Peer = u32;

/// An ownership-checked relay scoped to one originating PTY.
pub struct Attachment {
    pub(crate) peer: Peer,
    shared: Weak<ServiceShared>,
    tx: SyncSender<Frame>,
    observed: Option<(u64, bool)>,
}

impl Attachment {
    pub(super) fn new(peer: Peer, tx: SyncSender<Frame>, shared: &Arc<ServiceShared>) -> Self {
        Self { peer, tx, shared: Arc::downgrade(shared), observed: None }
    }

    pub(crate) fn focus(&mut self) -> bool {
        let Some(shared) = self.shared.upgrade() else { return false };
        let epoch = shared.terminal_input_focus_epoch.load(Ordering::Acquire);
        let focused = shared.desktop_input_focused.load(Ordering::Acquire)
            && !lock(&shared.overlays).focused();
        let next = (epoch, focused);
        if self.observed == Some(next) {
            return true;
        }
        let crossed_focus_loss =
            self.observed.is_some_and(|(old, had_focus)| old != epoch && had_focus && focused);
        if crossed_focus_loss && !self.send(Frame::Focus(false)) {
            return false;
        }
        self.observed = Some(next);
        self.send(Frame::Focus(focused))
    }

    pub(crate) fn gesture(&mut self, gesture: TerminalGesture) -> bool {
        self.focus()
            && (self.observed.is_some_and(|(_, focused)| !focused)
                || self.send(gesture.into_relay()))
    }

    pub(crate) fn reply(&self, bytes: &[u8]) -> bool {
        bytes.chunks(LEGACY_CHUNK).all(|chunk| self.send(Frame::Reply(chunk.to_vec())))
    }

    pub(crate) fn legacy(&self, bytes: &[u8]) -> bool {
        bytes.chunks(LEGACY_CHUNK).all(|chunk| self.send(Frame::Legacy(chunk.to_vec())))
    }

    pub(crate) fn resize(&self, size: WindowSize) -> bool {
        self.send(Frame::Size {
            columns: size.num_cols,
            lines: size.num_lines,
            cell_width: size.cell_width,
            cell_height: size.cell_height,
        })
    }

    fn send(&self, frame: Frame) -> bool {
        self.tx.try_send(frame).is_ok()
    }
}

impl std::fmt::Debug for Attachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyboardRelay").finish_non_exhaustive()
    }
}
