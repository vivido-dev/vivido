//! Local Windows end of the ordered, helper-owned SSH keyboard stream.

// Rust guideline compliant 2026-10-07

use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use vivid_sdk::local_control::LocalStream;
use vivido::terminal::event_loop::input_relay::{PIPE_ENV, PIPE_SERVER_PID_ENV};

pub(super) fn local_endpoint() -> Option<(PathBuf, u32)> {
    let endpoint = std::env::var(PIPE_ENV).ok()?;
    let server = std::env::var(PIPE_SERVER_PID_ENV).ok()?.parse().ok()?;
    endpoint.starts_with(r"\\.\pipe\vivido-input-").then(|| (PathBuf::from(endpoint), server))
}

pub(super) fn admit(endpoint: &(PathBuf, u32)) -> io::Result<Option<LocalStream>> {
    let (path, server) = endpoint;
    let mut relay = LocalStream::connect(path)?;
    if relay.server_process_id()? != *server {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected input pipe server",
        ));
    }
    // Only an explicit refusal permits fallback. A failed read can follow an accepted
    // cutover, in which case launching an ordinary SSH PTY would strand input.
    relay.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut admission = [0];
    relay.read_exact(&mut admission)?;
    relay.set_read_timeout(None)?;
    match admission {
        [0] => Ok(None),
        [1] => Ok(Some(relay)),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "invalid input pipe handshake")),
    }
}

pub(super) fn run(command: &mut Command, mut relay: LocalStream) -> io::Result<ExitStatus> {
    let cancel = relay.try_clone()?;
    let mut ssh = command
        .env_remove(PIPE_ENV)
        .env_remove(PIPE_SERVER_PID_ENV)
        .stdin(Stdio::piped())
        .spawn()?;
    let mut destination =
        ssh.stdin.take().ok_or_else(|| io::Error::other("missing SSH input pipe"))?;
    std::thread::scope(|scope| {
        // The authenticated host already writes bounded carrier frames. Copy the stream
        // without using ConPTY input, and close SSH stdin when the relay retires.
        let forward = scope.spawn(move || io::copy(&mut relay, &mut destination));
        let status = ssh.wait();
        let _ = cancel.shutdown();
        let _ = forward.join();
        status
    })
}
