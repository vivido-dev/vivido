//! Native keyboard carrier integration for vvssh.

// Rust guideline compliant 2026-10-07

pub use vivid_sdk::terminal_input_carrier::{Frame, LEGACY_CHUNK};

/// File name beside the direct Vivid input endpoint.
#[cfg(target_os = "macos")]
pub const SOCKET_FILE: &str = "relay.sock";

/// Windows named-pipe address exported only to a configured vvssh child.
#[cfg(windows)]
pub const PIPE_ENV: &str = "VIVIDO_SSH_INPUT_PIPE";

/// Expected owner process for the Windows input relay.
#[cfg(windows)]
pub const PIPE_SERVER_PID_ENV: &str = "VIVIDO_SSH_INPUT_SERVER_PID";

/// A bounded input request from the remote helper's SSH pipe.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub enum SshInput {
    /// A native gesture and its legacy representation.
    Gesture(super::TerminalGesture),
    /// Ordinary input queued before the local attachment.
    Legacy(Vec<u8>),
    /// Definitely unsent input from the mux after withdrawing its typed route.
    LegacyAfterRevocation(Vec<u8>),
    /// A terminal-generated reply.
    Reply(Vec<u8>),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl std::fmt::Debug for SshInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshInput").finish_non_exhaustive()
    }
}
