//! Owner-checked Windows transport for a directly launched vvssh child.

// Rust guideline compliant 2026-10-07

use std::io::{self, ErrorKind, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use vivid_sdk::local_control::{LocalListener, LocalStream};

use super::{Attachment, ServiceShared};
use crate::terminal::event::WindowSize;
use crate::terminal::event_loop::{EventLoopSender, Msg};

const WAIT: Duration = Duration::from_millis(150);

pub(in crate::vivid) struct Listener {
    pub(in crate::vivid) address: PathBuf,
    listener: Option<LocalListener>,
    thread: Option<JoinHandle<()>>,
    initial_size: WindowSize,
}

impl Listener {
    pub(in crate::vivid) fn bind(initial_size: WindowSize) -> io::Result<Self> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(io::Error::other)?;
        let address =
            PathBuf::from(format!(r"\\.\pipe\vivido-input-{:032x}", u128::from_be_bytes(nonce)));
        let listener = LocalListener::bind(&address)?;
        Ok(Self { address, listener: Some(listener), thread: None, initial_size })
    }

    pub(in crate::vivid) fn start(
        &mut self,
        worker: EventLoopSender,
        shared: Arc<ServiceShared>,
        shutdown: Arc<AtomicBool>,
    ) -> io::Result<()> {
        let listener =
            self.listener.take().ok_or_else(|| io::Error::other("relay already started"))?;
        let size = self.initial_size;
        self.thread =
            Some(thread::Builder::new().name("vvssh-input-pipe".into()).spawn(move || {
                while !shutdown.load(Ordering::Acquire) {
                    match listener.accept_timeout(WAIT) {
                        Ok(stream) => {
                            let _ = serve(stream, &worker, &shared, size, &shutdown);
                        },
                        Err(error)
                            if matches!(
                                error.kind(),
                                ErrorKind::TimedOut | ErrorKind::PermissionDenied
                            ) => {},
                        Err(_) => break,
                    }
                }
            })?);
        Ok(())
    }

    pub(in crate::vivid) fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(
    mut stream: LocalStream,
    worker: &EventLoopSender,
    shared: &Arc<ServiceShared>,
    initial_size: WindowSize,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    let peer = stream.client_process_id()?;
    stream.set_write_timeout(Some(Duration::from_millis(250)))?;
    let (send, receive) = mpsc::sync_channel(32);
    let (reply, result) = mpsc::sync_channel(1);
    let relay = Attachment::new(peer, send, shared);
    worker
        .send(Msg::AttachTerminalRelay { relay, initial_size, reply })
        .map_err(io::Error::other)?;
    let accepted = result.recv_timeout(Duration::from_secs(1)).map_err(io::Error::other)?;
    stream.write_all(&[u8::from(accepted)])?;
    if accepted {
        while !shutdown.load(Ordering::Acquire) {
            match receive.recv_timeout(WAIT) {
                Ok(frame) => frame.write(&mut stream)?,
                Err(mpsc::RecvTimeoutError::Timeout) => {},
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    }
    Ok(())
}
