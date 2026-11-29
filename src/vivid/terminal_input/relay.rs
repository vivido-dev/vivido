//! Mac PTY worker attachment for the local end of a vvssh keyboard pipe.

// Rust guideline compliant 2026-10-07

use std::sync::mpsc::{Receiver, SyncSender};

use super::*;
use crate::terminal::event::WindowSize;
use crate::terminal::event_loop::TerminalGesture;
use crate::terminal::event_loop::input_relay::{Frame, LEGACY_CHUNK, SOCKET_FILE};

pub(super) struct Listener {
    local: Option<UnixListener>,
    address: String,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    pub(super) fn bind(directory: &TempDir) -> io::Result<Self> {
        let path = directory.path().join(SOCKET_FILE);
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            local: Some(listener),
            address: format!("unix:{}", path.display()),
            thread: None,
        })
    }

    pub(super) fn start(
        &mut self,
        worker: EventLoopSender,
        shared: Arc<ServiceShared>,
        shutdown: Arc<AtomicBool>,
    ) -> io::Result<()> {
        let listener =
            self.local.take().ok_or_else(|| io::Error::other("relay already started"))?;
        self.thread =
            Some(thread::Builder::new().name("vivid-keyboard-relay".into()).spawn(move || {
                while !shutdown.load(Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else { break };
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = attach(&mut stream, &worker, &shared, &shutdown);
                }
            })?);
        Ok(())
    }

    pub(super) fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            wake_listener(&self.address);
            let _ = thread.join();
        }
    }
}

fn attach(
    stream: &mut UnixStream,
    worker: &EventLoopSender,
    shared: &Arc<ServiceShared>,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    let peer = InputPeer::from_socket(stream)?;
    stream.set_write_timeout(Some(Duration::from_millis(250)))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let result = worker.observe_input_drain(stream)?;
        let observation =
            result.recv_timeout(Duration::from_millis(250)).map_err(io::Error::other)??;
        if observation == crate::terminal::tty::InputDrainStatus::Empty {
            break;
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "local PTY input did not drain"));
        }
        thread::sleep(Duration::from_millis(15));
    }
    let (tx, rx) = mpsc::sync_channel(32);
    let (reply, result) = mpsc::sync_channel(1);
    let relay = Attachment { peer, tx, shared: Arc::downgrade(shared), observed: None };
    worker.send(Msg::AttachTerminalRelay { relay, reply }).map_err(io::Error::other)?;
    if !result.recv_timeout(Duration::from_secs(1)).map_err(io::Error::other)? {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "keyboard relay unavailable"));
    }
    pipe(stream, rx, shutdown)
}

fn pipe(stream: &mut UnixStream, rx: Receiver<Frame>, shutdown: &AtomicBool) -> io::Result<()> {
    while !shutdown.load(Ordering::Acquire) {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(frame) => frame.write(stream)?,
            Err(mpsc::RecvTimeoutError::Timeout) => {},
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

/// An ownership-checked relay scoped to one originating PTY.
pub struct Attachment {
    pub(crate) peer: InputPeer,
    shared: Weak<ServiceShared>,
    tx: SyncSender<Frame>,
    observed: Option<(u64, bool)>,
}

impl Attachment {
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
