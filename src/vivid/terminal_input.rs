//! A direct, separately addressable local terminal input route.

// Rust guideline compliant 2026-10-07

use std::num::NonZeroU64;
use std::sync::Weak;

use vivid_protocol::terminal_input::{self, Binding};

use super::*;
use crate::terminal::event_loop::{EventLoopSender, Msg, TerminalCommand};
use crate::terminal::tty::InputPeer;

#[cfg(target_os = "macos")]
pub(crate) mod relay;

/// The listener is bound during launch and starts with the PTY worker installed.
pub(super) struct Endpoint {
    pub(super) address: String,
    listener: Option<LocalListener>,
    thread: Option<JoinHandle<()>>,
    #[cfg(target_os = "macos")]
    relay: relay::Listener,
}

impl Endpoint {
    pub(super) fn bind(directory: &TempDir) -> io::Result<Self> {
        let path = directory.path().join("input.sock");
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            address: format!("unix:{}", path.display()),
            listener: Some(listener),
            thread: None,
            #[cfg(target_os = "macos")]
            relay: relay::Listener::bind(directory)?,
        })
    }

    pub(super) fn start(
        &mut self,
        worker: EventLoopSender,
        shared: Arc<ServiceShared>,
        shutdown: Arc<AtomicBool>,
    ) -> io::Result<()> {
        let listener = self
            .listener
            .take()
            .ok_or_else(|| io::Error::other("terminal input listener already started"))?;
        #[cfg(target_os = "macos")]
        self.relay.start(worker.clone(), shared.clone(), shutdown.clone())?;
        let route = Arc::new(Route { worker, next_transport: AtomicU64::new(1) });
        self.thread = Some(
            thread::Builder::new()
                .name("vivid-terminal-input-listener".into())
                .spawn(move || listener_loop(listener, shared, shutdown, Some(route)))?,
        );
        Ok(())
    }

    pub(super) fn stop(&mut self) {
        #[cfg(target_os = "macos")]
        self.relay.stop();
        if let Some(thread) = self.thread.take() {
            wake_listener(&self.address);
            let _ = thread.join();
        }
    }
}

pub(super) struct Route {
    worker: EventLoopSender,
    next_transport: AtomicU64,
}

impl Route {
    pub(super) fn qualify(&self, stream: &UnixStream) -> io::Result<InputPeer> {
        let peer = InputPeer::from_socket(stream)?;
        let (reply, result) = mpsc::sync_channel(1);
        self.worker.send(Msg::CheckInputPeer { peer, reply }).map_err(io::Error::other)?;
        result.recv_timeout(Duration::from_secs(1)).map_err(io::Error::other)??;
        Ok(peer)
    }

    pub(super) fn transport(
        &self,
        peer: InputPeer,
        shared: &Arc<ServiceShared>,
        session: &Arc<SessionRuntime>,
        generation: u64,
        egress: Arc<Egress>,
        shutdown: ReadShutdown,
    ) -> io::Result<Arc<Transport>> {
        let identity = self
            .next_transport
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| value.checked_add(1))
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or_else(|| io::Error::other("terminal input transport identity exhausted"))?;
        Ok(Arc::new(Transport {
            peer,
            context: session.root_context,
            generation: ChannelGeneration::new(generation),
            identity,
            egress,
            shutdown,
            shared: Arc::downgrade(shared),
            live: AtomicBool::new(true),
            latest_epoch: AtomicU64::new(0),
            session: Arc::downgrade(session),
        }))
    }

    pub(super) fn record(
        &self,
        lane: Arc<Transport>,
        record: terminal_input::Record,
    ) -> io::Result<()> {
        let (reply, done) = mpsc::sync_channel(1);
        self.worker
            .send(Msg::TerminalControl(TerminalCommand::record(lane, record, reply)))
            .map_err(io::Error::other)?;
        done.recv_timeout(Duration::from_secs(1)).map_err(io::Error::other)
    }

    pub(super) fn retire(&self, lane: Arc<Transport>) {
        lane.live.store(false, Ordering::Release);
        let _ = self.worker.send(Msg::TerminalControl(TerminalCommand::lost(lane)));
    }
}

pub(crate) struct Transport {
    pub(crate) peer: InputPeer,
    context: ContextIdentity,
    generation: ChannelGeneration,
    identity: NonZeroU64,
    egress: Arc<Egress>,
    shutdown: ReadShutdown,
    shared: Weak<ServiceShared>,
    live: AtomicBool,
    latest_epoch: AtomicU64,
    session: Weak<SessionRuntime>,
}

impl Transport {
    pub(crate) fn focus_epoch(&self) -> Option<u64> {
        self.shared
            .upgrade()
            .map(|shared| shared.terminal_input_focus_epoch.load(Ordering::Acquire))
    }

    pub(crate) fn target_current(&self, binding: Binding, focus_epoch: u64) -> bool {
        self.context.context_id() == binding.context_id
            && self.shared.upgrade().is_some_and(|shared| {
                shared.desktop_input_focused.load(Ordering::Acquire)
                    && !lock(&shared.overlays).focused()
                    && shared.scene.target().generation() == binding.target_generation.get()
                    && shared.terminal_input_focus_epoch.load(Ordering::Acquire) == focus_epoch
            })
    }

    pub(crate) fn live(&self) -> bool {
        self.live.load(Ordering::Acquire)
            && self.session.upgrade().is_some_and(|session| {
                let generation = lock(&session.lane).as_ref().is_some_and(|state| {
                    state.live() && state.generation() == self.generation.get()
                });
                !session.connections.stopped()
                    && generation
                    && lock(&session.lane_egress)
                        .as_ref()
                        .is_some_and(|egress| Arc::ptr_eq(egress, &self.egress))
            })
    }

    pub(crate) fn accept_epoch(&self, epoch: u64) -> bool {
        self.live()
            && self
                .latest_epoch
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |last| {
                    (epoch > last).then_some(epoch)
                })
                .is_ok()
    }

    pub(crate) fn scope(&self, binding: Binding) -> io::Result<terminal_input::Lane> {
        terminal_input::Lane::new(
            self.context,
            self.generation,
            binding.target_generation,
            self.identity,
        )
        .map_err(io::Error::other)
    }

    pub(crate) fn send(&self, record: &terminal_input::Record) -> bool {
        self.live()
            && record.encode().is_ok_and(|body| {
                self.egress.send(record.record_type(), record.grant.binding.context_id, body)
            })
    }

    pub(crate) fn stop(&self) {
        self.live.store(false, Ordering::Release);
        self.shutdown.stop();
    }
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalInputTransport").finish_non_exhaustive()
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
