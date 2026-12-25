use std::borrow::Cow;
use std::fmt::{self, Debug, Formatter};
use std::process::ExitStatus;
use std::sync::Arc;

use crate::client_fault::ClientFault;
use crate::osc_notification::OscNotification;
use crate::terminal::event_loop::EventLoopSendError;
use crate::terminal::osc52::Targets as Osc52Targets;
use crate::terminal::vvte::ansi::Rgb;

/// Terminal event.
///
/// These events instruct the UI over changes that can't be handled by the terminal emulation layer
/// itself.
#[derive(Clone)]
pub enum Event {
    /// Grid has changed possibly requiring a mouse cursor shape change.
    MouseCursorDirty,

    /// Window title change.
    Title(String),

    /// Reset to the default window title.
    ResetTitle,

    /// Working directory reported with OSC 7.
    WorkingDirectory {
        /// Shell host in the URI.
        host: String,
        /// Decoded absolute path in the shell's namespace.
        path: String,
    },

    /// Shell-lifecycle marker reported with OSC 133.
    ShellIntegration(crate::osc_notification::ShellIntegrationMarker),

    /// Progress state reported with OSC 9;4.
    Progress(crate::osc_notification::ProgressReport),

    /// Request to store a text string in the clipboard.
    ClipboardStore(Osc52Targets, String),

    /// Request to write the contents of the clipboard to the PTY.
    ///
    /// The attached function is a formatter which will correctly transform the clipboard content
    /// into the expected escape sequence format.
    ClipboardLoad(Osc52Targets, Arc<dyn Fn(&str) -> String + Sync + Send + 'static>),

    /// Request to write the RGB value of a color to the PTY.
    ///
    /// The attached function is a formatter which will correctly transform the RGB color into the
    /// expected escape sequence format.
    ColorRequest(usize, Arc<dyn Fn(Rgb) -> String + Sync + Send + 'static>),

    /// Request to write a reply naming several colors to the PTY.
    ///
    /// The attached function formats the reply. It is given a lookup for the configured color at
    /// an index, for the colors the application has not changed.
    ColorReport(ColorReport),

    /// Write some text to the PTY.
    PtyWrite(String),

    /// Request to write the text area size.
    TextAreaSizeRequest(Arc<dyn Fn(WindowSize) -> String + Sync + Send + 'static>),

    /// Cursor blinking state has changed.
    CursorBlinkingChange,

    /// New terminal content available.
    Wakeup,

    /// Sanitized PTY bytes were retained at this absolute transcript range.
    #[cfg(any(unix, windows))]
    PtyOutput {
        /// Start of this range.
        start: u64,
        /// End of this range.
        end: u64,
    },

    /// A tagged IPC input buffer was completely written to the PTY master.
    #[cfg(any(unix, windows))]
    PtyWriteComplete(u64),

    /// An existing terminal input grant refused a secondary PTY writer.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    PtyWriteRefused(u64),

    /// A tagged IPC resize was applied to the PTY master.
    #[cfg(any(unix, windows))]
    PtyResizeComplete(u64),

    /// A host-requested client-state reset was applied by the PTY worker.
    #[cfg(any(unix, windows))]
    ClientResetComplete(u64),

    /// Untrusted terminal work failed and this pane was quarantined.
    ClientFault(ClientFault),

    /// The user invoked the host-owned terminal recovery prompt.
    RecoveryPrompt,

    /// Terminal bell ring.
    Bell,

    /// A bounded OSC 9 or OSC 99 desktop-notification request.
    DesktopNotification(OscNotification),

    /// Authenticated Vivid marker observed at a terminal text position.
    VividMarker {
        /// Authenticated Vivid anchor marker.
        marker: String,
        /// Grid line coordinate.
        line: i32,
        /// Grid column coordinate.
        column: usize,
        /// Whether the alternate screen is active.
        alternate: bool,
    },

    /// Text-model rows moved within a terminal scroll region. Positive values move text upward.
    VividGridScroll {
        /// Physical-pixel placement origin.
        origin: i32,
        /// End of this range.
        end: i32,
        /// Number of terminal lines.
        lines: i32,
        /// Number of available scrollback lines.
        history_size: usize,
    },

    /// The live terminal viewport was cleared.
    VividClear,

    /// The terminal switched between the primary and alternate screens.
    VividScreenSwap {
        /// Whether the alternate screen is active.
        alternate: bool,
    },

    /// Shutdown request.
    Exit,

    /// Child process exited.
    ChildExit(ExitStatus),
}

/// Formats a reply that names several colors, given a lookup for configured ones.
pub type ColorReport = Arc<dyn Fn(&dyn Fn(usize) -> Rgb) -> String + Sync + Send>;

impl Debug for Event {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Event::ClipboardStore(targets, _) => write!(f, "ClipboardStore({targets:?})"),
            Event::ClipboardLoad(ty, _) => write!(f, "ClipboardLoad({ty:?})"),
            Event::TextAreaSizeRequest(_) => write!(f, "TextAreaSizeRequest"),
            Event::ColorRequest(index, _) => write!(f, "ColorRequest({index})"),
            Event::ColorReport(_) => write!(f, "ColorReport"),
            Event::PtyWrite(text) => write!(f, "PtyWrite({text})"),
            Event::Title(title) => write!(f, "Title({title})"),
            Event::WorkingDirectory { .. } => f.write_str("WorkingDirectory"),
            Event::ShellIntegration(marker) => write!(f, "ShellIntegration({marker:?})"),
            Event::Progress(report) => write!(f, "Progress({report:?})"),
            Event::CursorBlinkingChange => write!(f, "CursorBlinkingChange"),
            Event::MouseCursorDirty => write!(f, "MouseCursorDirty"),
            Event::ResetTitle => write!(f, "ResetTitle"),
            Event::Wakeup => write!(f, "Wakeup"),
            #[cfg(any(unix, windows))]
            Event::PtyOutput { start, end } => write!(f, "PtyOutput({start}..{end})"),
            #[cfg(any(unix, windows))]
            Event::PtyWriteComplete(token) => write!(f, "PtyWriteComplete({token})"),
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Event::PtyWriteRefused(token) => write!(f, "PtyWriteRefused({token})"),
            #[cfg(any(unix, windows))]
            Event::PtyResizeComplete(token) => write!(f, "PtyResizeComplete({token})"),
            #[cfg(any(unix, windows))]
            Event::ClientResetComplete(token) => write!(f, "ClientResetComplete({token})"),
            Event::ClientFault(fault) => write!(
                f,
                "ClientFault({}, {}, {})",
                fault.id,
                fault.class.as_str(),
                fault.diagnostic
            ),
            Event::RecoveryPrompt => write!(f, "RecoveryPrompt"),
            Event::Bell => write!(f, "Bell"),
            Event::DesktopNotification(_) => write!(f, "DesktopNotification"),
            Event::VividMarker { marker, line, column, alternate } => {
                write!(f, "VividMarker({marker:?}, {line}, {column}, alternate={alternate})")
            },
            Event::VividGridScroll { origin, end, lines, history_size } => {
                write!(f, "VividGridScroll({origin}..{end}, {lines}, history={history_size})")
            },
            Event::VividClear => write!(f, "VividClear"),
            Event::VividScreenSwap { alternate } => {
                write!(f, "VividScreenSwap(alternate={alternate})")
            },
            Event::Exit => write!(f, "Exit"),
            Event::ChildExit(status) => write!(f, "ChildExit({status:?})"),
        }
    }
}

/// Byte sequences are sent to a `Notify` in response to some events.
pub trait Notify {
    /// Route a native gesture through the macOS PTY input arbiter.
    ///
    /// # Errors
    ///
    /// Returns a delivery error if the destination cannot accept the gesture.
    #[cfg(any(target_os = "macos", windows))]
    fn notify_terminal_gesture(
        &self,
        gesture: super::event_loop::TerminalGesture,
    ) -> Result<(), EventLoopSendError> {
        self.notify(gesture.into_legacy())
    }

    /// Notify that an escape sequence should be written to the PTY.
    ///
    /// Fails when the response cannot be delivered, e.g. because the PTY event loop has
    /// already shut down. Callers log and continue; a failed response must not disrupt the
    /// event processing that triggered it.
    ///
    /// # Errors
    ///
    /// Returns `EventLoopSendError` after the PTY worker command channel closes.
    fn notify<B: Into<Cow<'static, [u8]>>>(&self, _: B) -> Result<(), EventLoopSendError>;
}

#[derive(Copy, Clone, Debug)]
/// Terminal grid dimensions and physical-pixel cell dimensions.
pub struct WindowSize {
    /// Number of visible terminal lines.
    pub num_lines: u16,
    /// Number of terminal columns.
    pub num_cols: u16,
    /// Physical-pixel width of one terminal cell.
    pub cell_width: u16,
    /// Physical-pixel height of one terminal cell.
    pub cell_height: u16,
}

/// Types that are interested in when the display is resized.
pub trait OnResize {
    /// Apply updated terminal grid and cell dimensions.
    fn on_resize(&mut self, window_size: WindowSize);
}

/// Event Loop for notifying the renderer about terminal events.
pub trait EventListener {
    /// Forward an event to the owning host loop.
    fn send_event(&self, _event: Event) {}
}

/// Null sink for events.
#[derive(Debug)]
pub struct VoidListener;

impl EventListener for VoidListener {}
