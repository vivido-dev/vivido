//! Terminal emulation, rendering, and local automation for native embedding hosts.
//!
//! [`Processor`] owns each host's terminal windows, automation claims, and event handling.
//! [`EventSink`] delivers worker events through a native window loop or a headless channel.
//! [`host::IoListener`] starts the owner-only local automation endpoint; the host must continue
//! pumping events so the processor can answer its handshake and requests.
//!
//! Start with `examples/library_api.rs` for a headless handshake and host-request example.
//! Native windows require a supported desktop, a graphics adapter, and linked FFmpeg libraries.
//! Terminal-only data structures under [`terminal`] do not require a running window loop.
//!
//! ```
//! use vivido::terminal::grid::Row;
//! let row = Row::<u8>::new(3);
//! assert_eq!(row.len(), 3);
//! ```
//!
//! # Features
//! `wayland` and `x11` select Linux window-system support. `vello-bump-probe` enables GPU
//! allocator diagnostics. `test-util` adds isolated service controllers for deterministic tests.
//!
//! # Failure and recovery
//! Malformed terminal, IPC, and Vivid input returns bounded errors or revokes only its owner.
//! A panicking terminal worker is quarantined and its terminal state discarded; recovery requires
//! restarting that pane's client. In-process panic containment is a documented project exception
//! in `docs/panic-recovery.md`, not a guarantee for arbitrary host callbacks.
//!
//! PTY constructors apply terminal defaults to child environments without changing the host's
//! environment. Retain [`tty::TerminfoGuard`] while custom children use its temporary resources.

#![warn(rust_2018_idioms, future_incompatible, missing_docs)]
#![deny(clippy::all, clippy::if_not_else, clippy::enum_glob_use)]
#![cfg_attr(clippy, deny(warnings))]

#[cfg(all(not(feature = "wayland"), not(any(target_os = "macos", windows))))]
compile_error!(r#"the "wayland" feature must be enabled on Linux and other Unix desktops"#);

#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
mod accessibility;
mod automation;
/// Command-line options and serializable local automation requests.
pub mod cli;
mod client_fault;
mod clipboard;
mod clipboard_prompt;
mod command_palette;
#[macro_use]
mod config_derive;
/// Terminal configuration loading, merging, and user-interface settings.
pub mod config;
mod daemon;
pub mod display;
pub mod event;
mod exec;
mod headless;
mod input;
mod logging;
#[cfg(target_os = "macos")]
mod macos;
mod message_bar;
mod osc_notification;
#[cfg(windows)]
mod panic;
#[cfg(feature = "perf")]
pub mod performance;
mod polling;
mod scheduler;
mod screenshot;
mod scrollback_export;
mod serde_replace;
mod session;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod shell;
mod string;
pub mod terminal;
pub mod update;
mod vivid;
pub mod window_context;

pub use crate::accessibility::OverlaySemantics;
#[cfg(any(target_os = "macos", windows))]
pub use crate::cli::ParentWindowHandle;
pub use crate::cli::WindowOptions;
pub use crate::client_fault::{ClientFault, ClientFaultClass, ClientHealth};
#[doc(inline)]
pub use crate::clipboard::{ClipboardMedia, HostClipboard};
pub use crate::display::window::Window;
pub use crate::event::{Event, EventSink, EventType, HeadlessLoop, LoopHandle, Processor};
#[doc(inline)]
pub use crate::input::keyboard::is_supported_host_key;
#[cfg(target_os = "macos")]
pub use crate::macos::menu::MenuCommand as MacOsMenuCommand;
pub use crate::serde_replace::SerdeReplace;
pub use crate::terminal::tty;
pub use crate::window_context::WindowContext;
pub use config::UiConfig;
pub use config::monitor::ConfigMonitor;

/// Surface an in-process host needs to run and extend Vivido's automation endpoint.
///
/// Embedding [`Processor`] gives a host windows and terminals but no automation service: the
/// listener is started by the caller. Spawning [`host::IoListener`] offers the documented IPC
/// endpoint on behalf of the embedding process, and [`Processor::claim_ipc_methods`] lets the host
/// answer methods Vivido cannot — or place a window itself rather than letting `create_window`
/// build a top-level one.
#[cfg(any(unix, windows))]
pub mod host {
    pub use crate::polling::ipc::{
        IpcConnection, IpcError, IpcRequest, MethodCapability, MethodClass, default_endpoint,
        request_method, request_once, send_message,
    };
    pub use crate::polling::transport::LocalStream;
    pub use crate::polling::{IoListener, IoListenerHandle};
    pub use crate::session::{RegistryGuard, SessionPaths, SessionRegistry, list_registries};
}

/// Internal exports used by the package's executable targets.
#[doc(hidden)]
pub mod binary {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub use crate::terminal::ssh_input_helper::run as ssh_terminal_input_helper;
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub use crate::terminal::ssh_input_helper::supported as ssh_terminal_input_supported;
    pub mod headless {
        pub use crate::headless::run;
        #[cfg(any(target_os = "macos", windows))]
        pub use crate::headless::run_reexec;
    }

    pub mod logging {
        pub use crate::logging::initialize;
    }

    #[cfg(target_os = "macos")]
    pub mod macos {
        pub use crate::macos::disable_autofill;

        pub mod locale {
            pub use crate::macos::locale::set_locale_environment;
        }
    }

    #[cfg(windows)]
    pub mod panic {
        pub use crate::panic::attach_handler;
    }

    pub mod polling {
        pub use crate::polling::IoListener;
        pub use crate::polling::transport::{LocalListener, LocalStream};

        pub mod ipc {
            pub use crate::polling::ipc::{request_once, run_test, send_message};
        }
    }

    pub mod session {
        pub use crate::session::{
            RegistryGuard, SessionPaths, list_registries, print_sessions, publish_instance_name,
            publish_runtime_kind, scrub_inherited_mesh_environment, start_mesh_watcher,
            terminate_session,
        };
    }
}
