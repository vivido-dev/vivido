//! Native keyboard carrier integration for vvssh.

// Rust guideline compliant 2026-10-07

pub use vivid_sdk::terminal_input_carrier::{Frame, LEGACY_CHUNK};

/// File name beside the direct Vivid input endpoint.
pub const SOCKET_FILE: &str = "relay.sock";

/// A bounded input request from the remote helper's SSH pipe.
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

impl std::fmt::Debug for SshInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshInput").finish_non_exhaustive()
    }
}
