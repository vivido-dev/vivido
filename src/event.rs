//! Process window events.

use crate::ConfigMonitor;
#[cfg(any(unix, windows))]
#[path = "control.rs"]
pub(crate) mod control;
#[cfg(any(unix, windows))]
#[path = "guarded_act.rs"]
pub(crate) mod guarded_act;
#[cfg(any(unix, windows))]
#[path = "semantic_regions.rs"]
mod semantic_regions;

use std::borrow::Cow;
use std::cell::Cell;
use std::cmp::min;
#[cfg(any(unix, windows))]
use std::collections::BTreeSet;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::Debug;
#[cfg(not(windows))]
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use std::{env, f32, mem, thread};

use ahash::RandomState;
use log::{debug, error, info, warn};
use parking_lot::Mutex;
#[cfg(any(unix, windows))]
use serde::de::DeserializeOwned;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IDNO, IDYES, MB_ICONWARNING, MB_SETFOREGROUND, MB_TASKMODAL, MB_YESNOCANCEL, MessageBoxW,
};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::{
    ElementState, Event as WinitEvent, Ime, Modifiers, MouseButton, StartCause,
    Touch as TouchEvent, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, DeviceEvents, EventLoop, EventLoopProxy};
use winit::raw_window_handle::HasDisplayHandle;
use winit::window::WindowId;

use crate::terminal::event::{Event as TerminalEvent, EventListener, Notify};
use crate::terminal::event_loop::{EventLoopSender, Notifier};
use crate::terminal::grid::{Dimensions, Scroll};
use crate::terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use crate::terminal::selection::{Selection, SelectionType};
use crate::terminal::term::search::{Match, RegexSearch};
use crate::terminal::term::{self, ClipboardAccess, ClipboardType, Term, TermMode};
#[cfg(windows)]
use crate::terminal::tty::windows::win32_string;
use crate::terminal::vvte::ansi::NamedColor;

#[cfg(any(unix, windows))]
use crate::automation::{AutomationHub, SubscriptionRequest};
#[cfg(any(unix, windows))]
use crate::automation::{PendingWrite, TextScope, WaitKind, Waiter};
#[cfg(any(unix, windows))]
use crate::cli::ParsedOptions;
use crate::cli::{Options as CliOptions, WindowOptions};
use crate::clipboard::Clipboard;
use crate::clipboard_prompt::{self, ClipboardPrompt};
#[cfg(target_os = "macos")]
use crate::config::Action;
use crate::config::font::FontSize;
use crate::config::ui_config::{HintAction, HintInternalAction};
use crate::config::{self, UiConfig};
#[cfg(not(windows))]
use crate::daemon::foreground_process_path;
use crate::daemon::spawn_daemon;
use crate::display::color::Rgb;
use crate::display::hint::HintMatch;
use crate::display::window::{ImeInhibitor, Window};
use crate::display::{Display, Preedit, SizeInfo};
use crate::input::{self, ActionContext as _, FONT_SIZE_STEP};
use crate::logging::{LOG_TARGET_CONFIG, LOG_TARGET_WINIT};
#[cfg(target_os = "macos")]
use crate::macos::{self, menu::MenuCommand};
use crate::message_bar::{Message, MessageBuffer, MessageType};
#[cfg(any(unix, windows))]
use crate::polling::ipc::{IpcConnection, IpcRequest};
#[cfg(any(unix, windows))]
use crate::polling::ipc::{IpcError, MAX_INPUT_BYTES, MAX_IPC_TEXT_BYTES, MethodCapability};
use crate::scheduler::{Scheduler, TimerId, Topic};
use crate::update::{self, DownloadChoice, UpdateEvent, UpdateManifest};
use crate::vivid::VividService;
#[cfg(windows)]
use crate::window_context::is_latency_sensitive_window_event;
use crate::window_context::{WindowContext, reported_working_directory};

/// Duration after the last user input until an unlimited search is performed.
pub const TYPING_SEARCH_DELAY: Duration = Duration::from_millis(500);

/// Maximum number of lines for the blocking search while still typing the search regex.
const MAX_SEARCH_WHILE_TYPING: Option<usize> = Some(1000);

/// Maximum number of search terms stored in the history.
const MAX_SEARCH_HISTORY_SIZE: usize = 255;

/// How long a window stays hidden before its window-sized GPU memory is released.
///
/// Long enough that flipping between tabs does not churn the swapchain, short enough that a tab
/// left in the background stops costing a full set of window-sized targets.
const HIDDEN_RELEASE_DELAY: Duration = Duration::from_secs(5);

#[cfg(any(unix, windows))]
struct PacedGesture {
    path: crate::cli::IpcMousePath,
    connection: IpcConnection,
    request_id: u64,
    next_action: usize,
    interval: Duration,
    next_due: Instant,
    /// Wall-clock cap for the whole gesture. Without one, a gesture whose tick is cancelled has
    /// nothing to expire it: the `WaitKind::Gesture` waiter that carries `path.timeout` is only
    /// created once the gesture finishes, so a stranded gesture waits forever.
    deadline: Instant,
    before_frame: u64,
    written_bytes: usize,
}

#[cfg(any(unix, windows))]
fn paced_mouse_action(gesture: &PacedGesture, window_id: u64) -> crate::cli::IpcMouse {
    use crate::cli::{IpcMouse, IpcMouseAction, IpcMouseButtonAction, IpcMousePosition, IpcTarget};

    let point_index = gesture.next_action.min(gesture.path.points.len().saturating_sub(1));
    let point = gesture.path.points[point_index];
    let position = IpcMousePosition {
        x: Some(point.x),
        y: Some(point.y),
        mods: gesture.path.mods.clone(),
        route: gesture.path.route,
        target: IpcTarget { window_id: Some(window_id) },
        ..IpcMousePosition::default()
    };
    let action = if gesture.next_action == 0 {
        IpcMouseAction::Down(IpcMouseButtonAction { button: gesture.path.button, position })
    } else if gesture.next_action == gesture.path.points.len() {
        IpcMouseAction::Up(IpcMouseButtonAction { button: gesture.path.button, position })
    } else if gesture.path.route == crate::cli::IpcInputRoute::Ui {
        IpcMouseAction::Move(position)
    } else {
        IpcMouseAction::Drag(IpcMouseButtonAction { button: gesture.path.button, position })
    };
    IpcMouse { action }
}

/// Touch zoom speed.
const TOUCH_ZOOM_FACTOR: f32 = 0.01;

/// Cooldown between invocations of the bell command.
const BELL_CMD_COOLDOWN: Duration = Duration::from_millis(100);

/// Shortest interval between headless draws.
///
/// A headless renderer has no vsync to pace against, so without a cap a chatty PTY would spend the
/// whole loop rendering frames nobody reads. 60 Hz matches a typical display.
const HEADLESS_MIN_FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// How long the headless loop blocks when nothing is scheduled.
///
/// Any real work arrives as an event and wakes the loop immediately; this only bounds how long a
/// shutdown request can sit unnoticed.
const HEADLESS_IDLE_WAIT: Duration = Duration::from_millis(100);

/// Message-bar target used to replace transient file-drop hover and state messages.
const FILE_DROP_MESSAGE_TARGET: &str = "vivid-file-drop";

/// Message-bar target used to replace the current update status.
pub(crate) const UPDATE_MESSAGE_TARGET: &str = "vivido-update";

/// Message-bar target used for non-actionable update status on platforms without dialogs.
const UPDATE_INFORMATION_MESSAGE_TARGET: &str = "vivido-update-information";

/// Delay before a quiet startup check, keeping update I/O off the startup path.
const UPDATE_STARTUP_DELAY: Duration = Duration::from_secs(1);

#[derive(Debug)]
struct ReadyInstaller {
    version: semver::Version,
    path: PathBuf,
}

#[cfg(target_os = "macos")]
fn menu_action(command: MenuCommand) -> Action {
    match command {
        MenuCommand::NewWindow => Action::CreateNewWindow,
        MenuCommand::NewTab => Action::CreateNewTab,
        MenuCommand::Copy => Action::Copy,
        MenuCommand::Paste => Action::Paste,
        MenuCommand::Find => Action::SearchForward,
        MenuCommand::Clear => Action::ClearHistory,
        MenuCommand::CheckForUpdates => Action::CheckForUpdates,
    }
}

fn file_drop_message(text: String, ty: MessageType) -> Message {
    let mut message = Message::new(text, ty);
    message.set_target(FILE_DROP_MESSAGE_TARGET.into());
    message
}

fn replace_file_drop_message(buffer: &mut MessageBuffer, text: String, ty: MessageType) {
    buffer.remove_target(FILE_DROP_MESSAGE_TARGET);
    buffer.push(file_drop_message(text, ty));
}

fn schedule_message_timeout(
    buffer: &MessageBuffer,
    config: &UiConfig,
    scheduler: &mut Scheduler,
    window_id: WindowId,
) {
    let timer_id = TimerId::new(Topic::MessageTimeout, window_id);
    scheduler.unschedule(timer_id);

    let Some(message) = buffer.message().filter(|message| message.ty() == MessageType::Warning)
    else {
        return;
    };
    let timeout = config.message_bar.warning_timeout();
    if timeout.is_zero() {
        return;
    }

    scheduler.schedule(
        Event::new(EventType::MessageTimeout(message.clone()), window_id),
        timeout,
        false,
        timer_id,
    );
}

fn update_progress_percent(downloaded: u64, total: u64) -> u64 {
    if total == 0 {
        return 0;
    }
    let percent = u128::from(downloaded).saturating_mul(100) / u128::from(total);
    u64::try_from(percent.min(100)).expect("an update percentage at most 100 fits in u64")
}

fn update_available_message(version: &semver::Version, bytes: u64) -> String {
    format!(
        "Vivido {version} is available ({} MiB). Click to review the update.",
        bytes.div_ceil(1024 * 1024)
    )
}

/// How long an `--ephemeral` session survives after its last client disconnects.
///
/// The linger tolerates the gaps between one-shot client commands (each `msg` invocation is
/// its own connection); teardown still fires promptly on the scale of leaked sessions.
#[cfg(any(unix, windows))]
const EPHEMERAL_LINGER: Duration = Duration::from_secs(30);

/// How often a foreground `--ephemeral` session polls its launcher for liveness.
#[cfg(any(unix, windows))]
const EPHEMERAL_LAUNCHER_POLL: Duration = Duration::from_secs(1);

/// Largest `wait` timeout a client may ask for, in milliseconds (24 hours).
#[cfg(any(unix, windows))]
const MAX_IPC_WAIT_TIMEOUT_MS: u64 = 86_400_000;

/// How many exited windows `wait exit` remembers for waits that arrive after teardown.
#[cfg(any(unix, windows))]
const MAX_EXIT_RECORDS: usize = 16;

/// How long an exited window satisfies a late `wait exit`.
///
/// The race being covered lasts milliseconds — a client round trip between the exit and
/// the wait — so a minute is generous without letting a stale exit answer for a window
/// the caller started waiting on much later.
#[cfg(any(unix, windows))]
const EXIT_RECORD_TTL: Duration = Duration::from_secs(60);

/// Pure `--ephemeral` teardown decision, so the trigger matrix stays unit-testable.
#[cfg(any(unix, windows))]
fn ephemeral_exit_due(now: Instant, quiescent_since: Option<Instant>, launcher_dead: bool) -> bool {
    launcher_dead
        || quiescent_since
            .is_some_and(|since| now.saturating_duration_since(since) >= EPHEMERAL_LINGER)
}

/// PID of the process that launched this instance, watched by a foreground `--ephemeral`
/// session. Falls back to 0 (never a live launcher) when the PID does not fit.
#[cfg(any(unix, windows))]
pub(crate) fn launcher_parent_pid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `getppid` takes no arguments and always succeeds.
        u32::try_from(unsafe { libc::getppid() }).unwrap_or(0)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32, Process32First, Process32Next,
            TH32CS_SNAPPROCESS,
        };
        // SAFETY: the snapshot handle is checked before use and always closed; `entry`
        // is a plain struct the API fills after `dwSize` versions it.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return 0;
            }
            let own = std::process::id();
            let mut entry = PROCESSENTRY32 {
                dwSize: std::mem::size_of::<PROCESSENTRY32>() as u32,
                ..Default::default()
            };
            let mut parent = 0;
            if Process32First(snapshot, &mut entry) != 0 {
                loop {
                    if entry.th32ProcessID == own {
                        parent = entry.th32ParentProcessID;
                        break;
                    }
                    if Process32Next(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snapshot);
            parent
        }
    }
}

/// Whether a watched launcher PID still names a live process.
///
/// An unopenable PID counts as alive: access errors must not tear down a live session, so
/// only a definitive exit triggers teardown. PID reuse can delay teardown at most until
/// the recycled PID exits.
#[cfg(any(unix, windows))]
fn launcher_is_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 performs only error checking, never delivering a signal.
        i32::try_from(pid).is_ok_and(|raw| unsafe { libc::kill(raw, 0) == 0 })
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: the handle is checked before use and always closed; `code` is a plain
        // `u32` the API fills, and 259 is `STILL_ACTIVE`.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return true;
            }
            let mut code = 0u32;
            let alive = GetExitCodeProcess(handle, &mut code) == 0 || code == 259;
            CloseHandle(handle);
            alive
        }
    }
}

/// The exit a window took with it when teardown removed it.
///
/// Unix delivers PTY EOF within milliseconds of the child reaping, so a `wait exit`
/// issued from a separate client connection routinely arrives after its window is
/// already gone. Recording the exit lets that wait report the truth instead of
/// `window_not_found`.
#[cfg(any(unix, windows))]
#[derive(Copy, Clone, Debug)]
struct WindowExitRecord {
    window_id: u64,
    status: std::process::ExitStatus,
    exited_at: Instant,
}

/// The event processor.
///
/// Stores some state from received events and dispatches actions when they are
/// triggered.
pub struct Processor {
    /// Optional live configuration watcher owned by this processor.
    pub config_monitor: Option<ConfigMonitor>,

    clipboard: Clipboard,
    scheduler: Scheduler,
    initial_window_options: Option<WindowOptions>,
    initial_window_error: Option<Box<dyn Error>>,
    windows: HashMap<WindowId, WindowContext, RandomState>,
    proxy: EventSink,
    #[cfg(any(unix, windows))]
    global_ipc_options: ParsedOptions,
    #[cfg(any(unix, windows))]
    automation: AutomationHub,
    /// Automation methods the embedding host answers instead of Vivido.
    #[cfg(any(unix, windows))]
    host_methods: BTreeSet<String>,
    #[cfg(any(unix, windows))]
    host_method_capabilities: Vec<MethodCapability>,
    /// Claimed requests waiting for the host to drain them.
    #[cfg(any(unix, windows))]
    host_requests: Vec<IpcRequest>,
    /// One scheduled pointer gesture per target window.
    #[cfg(any(unix, windows))]
    paced_gestures: HashMap<WindowId, PacedGesture, RandomState>,
    /// Recently exited windows and how they exited, oldest first.
    ///
    /// A `wait exit` that arrives after its window is already gone answers from here
    /// instead of failing resolution. Bounded by [`MAX_EXIT_RECORDS`] and
    /// [`EXIT_RECORD_TTL`]; a live window always wins over a record.
    #[cfg(any(unix, windows))]
    exit_records: VecDeque<WindowExitRecord>,
    /// Live IPC connection IDs, tracked so an `--ephemeral` session can tear itself down
    /// once its last client is gone.
    #[cfg(any(unix, windows))]
    ipc_connections: HashSet<u64, RandomState>,
    /// Whether an IPC client has ever connected; arms `--ephemeral` disconnect teardown so
    /// a session that nobody reached yet is not torn down before its first client.
    #[cfg(any(unix, windows))]
    ephemeral_client_seen: bool,
    /// When the last client left an `--ephemeral` session; teardown fires after a linger
    /// that tolerates the gaps between one-shot client commands.
    #[cfg(any(unix, windows))]
    ephemeral_quiescent_since: Option<Instant>,
    /// Launcher PID watched by a foreground `--ephemeral` session; teardown fires promptly
    /// when it dies, even if no client ever connected.
    #[cfg(any(unix, windows))]
    ephemeral_launcher: Option<u32>,
    /// Last launcher-liveness check; the OS is polled at most once per second.
    #[cfg(any(unix, windows))]
    ephemeral_launcher_checked: Instant,
    /// Bounded window-management requests waiting for an embedding chrome.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    shell_actions: VecDeque<crate::shell::ShellActionRequest>,
    cli_options: CliOptions,
    config: Rc<UiConfig>,
    /// Progress last shown on the application's Dock tile.
    #[cfg(target_os = "macos")]
    dock_progress: Option<crate::display::progress::Progress>,
    update_cancel: Arc<AtomicBool>,
    update_service: update::UpdateService,
    update_manifest: Option<UpdateManifest>,
    update_ready: Option<ReadyInstaller>,
    update_check_in_flight: bool,
    update_check_manual: bool,
    update_check_window: Option<WindowId>,
    update_download_in_flight: bool,
    update_download_window: Option<WindowId>,
    /// Earliest time the headless loop may draw again. Unused in windowed mode.
    next_headless_draw: Instant,
}

/// Apply instance discovery only to children, including those created after config reload.
fn supply_child_discovery(config: &mut UiConfig, options: &CliOptions) {
    #[cfg(any(unix, windows))]
    if config.ipc_socket() {
        let endpoint = options.socket.clone().unwrap_or_else(crate::polling::ipc::default_endpoint);
        config
            .env
            .entry("VIVIDO_SOCKET".into())
            .or_insert_with(|| endpoint.to_string_lossy().into_owned());
    }
}

impl Processor {
    /// Create a new event processor.
    ///
    /// # Panics
    ///
    /// Panics if the native event loop cannot supply its display handle.
    pub fn new(
        config: UiConfig,
        cli_options: CliOptions,
        event_loop: &EventLoop<Event>,
    ) -> Processor {
        let proxy = EventSink::Winit(event_loop.create_proxy());

        // Disable all device events, since we don't care about them.
        event_loop.listen_device_events(DeviceEvents::Never);

        // SAFETY: Since this takes a pointer to the winit event loop, it MUST be dropped first,
        // which is done in `loop_exiting`.
        let clipboard = unsafe { Clipboard::new(event_loop.display_handle().unwrap().as_raw()) };

        Self::with_sink(config, cli_options, proxy, clipboard)
    }

    /// Transfer startup-window ownership to an embedding application.
    #[cfg(any(target_os = "linux", windows))]
    pub fn take_initial_window_options(&mut self) -> Option<WindowOptions> {
        self.initial_window_options.take()
    }

    /// Create an event processor with no windowing system behind it.
    ///
    /// Events arrive over the channel paired with `proxy` rather than from a compositor, and are
    /// drained by [`Processor::run_headless`].
    pub fn new_headless(config: UiConfig, cli_options: CliOptions, proxy: EventSink) -> Processor {
        // There is no windowing-system display to hold a selection, so copy and paste stay
        // process-local: escape-sequence clipboard access still works between panes.
        Self::with_sink(config, cli_options, proxy, Clipboard::new_nop())
    }

    fn with_sink(
        mut config: UiConfig,
        cli_options: CliOptions,
        proxy: EventSink,
        clipboard: Clipboard,
    ) -> Processor {
        supply_child_discovery(&mut config, &cli_options);
        let scheduler = Scheduler::new(proxy.clone());
        let initial_window_options = Some(cli_options.window_options.clone());

        // Create a config monitor.
        //
        // The monitor watches the config file for changes and reloads it. Pending
        // config changes are processed in the main loop.
        let mut config_monitor = None;
        if config.live_config_reload() {
            config_monitor = ConfigMonitor::new(config.config_paths.clone(), proxy.clone());
        }

        Processor {
            initial_window_options,
            initial_window_error: None,
            cli_options,
            proxy,
            scheduler,
            config: Rc::new(config),
            #[cfg(target_os = "macos")]
            dock_progress: None,
            update_cancel: Arc::new(AtomicBool::new(false)),
            update_service: update::UpdateService::new(),
            update_manifest: None,
            update_ready: None,
            update_check_in_flight: false,
            update_check_manual: false,
            update_check_window: None,
            update_download_in_flight: false,
            update_download_window: None,
            clipboard,
            windows: Default::default(),
            #[cfg(any(unix, windows))]
            global_ipc_options: Default::default(),
            #[cfg(any(unix, windows))]
            automation: Default::default(),
            #[cfg(any(unix, windows))]
            host_methods: BTreeSet::new(),
            #[cfg(any(unix, windows))]
            host_method_capabilities: Vec::new(),
            #[cfg(any(unix, windows))]
            host_requests: Vec::new(),
            #[cfg(any(unix, windows))]
            paced_gestures: Default::default(),
            #[cfg(any(unix, windows))]
            exit_records: VecDeque::new(),
            #[cfg(any(unix, windows))]
            ipc_connections: Default::default(),
            #[cfg(any(unix, windows))]
            ephemeral_client_seen: false,
            #[cfg(any(unix, windows))]
            ephemeral_quiescent_since: None,
            #[cfg(any(unix, windows))]
            ephemeral_launcher: None,
            #[cfg(any(unix, windows))]
            ephemeral_launcher_checked: Instant::now(),
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            shell_actions: VecDeque::new(),
            config_monitor,
            next_headless_draw: Instant::now(),
        }
    }

    /// Create the initial window and its Vello/wgpu surface.
    ///
    /// # Errors
    ///
    /// Returns an error if native window, renderer, PTY, or protocol-service initialization fails.
    pub fn create_initial_window(
        &mut self,
        event_loop: LoopHandle<'_>,
        window_options: WindowOptions,
    ) -> Result<u64, Box<dyn Error>> {
        let window_context = WindowContext::initial(
            event_loop,
            self.proxy.clone(),
            self.config.clone(),
            window_options,
        )?;
        #[cfg(any(unix, windows))]
        let mut window_context = window_context;

        #[cfg(any(unix, windows))]
        {
            window_context.automation.creation_index = self.automation.next_creation_index();
        }
        let platform_id = window_context.id();
        #[cfg(any(unix, windows))]
        let ipc_window_id = window_context.ipc_window_id();
        #[cfg(not(any(unix, windows)))]
        let ipc_window_id = u64::from(platform_id);
        self.windows.insert(platform_id, window_context);
        #[cfg(any(unix, windows))]
        self.invalidate_exit_record(ipc_window_id);

        #[cfg(any(unix, windows))]
        self.automation.emit(
            Some(ipc_window_id),
            "window_created",
            serde_json::json!({"window_id": ipc_window_id}),
        );

        Ok(ipc_window_id)
    }

    /// Create a new terminal window.
    ///
    /// # Errors
    ///
    /// Returns an error if the native window, renderer, PTY, or protocol service cannot be
    /// initialized.
    pub fn create_window(
        &mut self,
        event_loop: LoopHandle<'_>,
        options: WindowOptions,
    ) -> Result<u64, Box<dyn Error>> {
        self.create_window_with_document(event_loop, options, None)
    }

    fn create_window_with_document(
        &mut self,
        event_loop: LoopHandle<'_>,
        options: WindowOptions,
        document: Option<Arc<tempfile::TempPath>>,
    ) -> Result<u64, Box<dyn Error>> {
        #[cfg(any(unix, windows))]
        if let Some(ipc_window_id) = options.ipc_window_id
            && self
                .windows
                .values()
                .any(|window_context| window_context.ipc_window_id() == ipc_window_id)
        {
            return Err(std::io::Error::other(format!(
                "IPC window ID {ipc_window_id} is already in use"
            ))
            .into());
        }

        // Override config with CLI/IPC options.
        let mut config_overrides = options.config_overrides();
        #[cfg(any(unix, windows))]
        config_overrides.extend_from_slice(&self.global_ipc_options);
        let mut config = self.config.clone();
        config = config_overrides.override_config_rc(config);

        let mut window_context = WindowContext::additional(
            event_loop,
            self.proxy.clone(),
            config,
            options,
            config_overrides,
        )?;
        window_context.scrollback_document = document;

        #[cfg(any(unix, windows))]
        if self
            .windows
            .values()
            .any(|existing| existing.ipc_window_id() == window_context.ipc_window_id())
        {
            return Err(std::io::Error::other(format!(
                "IPC window ID {} is already in use",
                window_context.ipc_window_id()
            ))
            .into());
        }

        #[cfg(any(unix, windows))]
        {
            window_context.automation.creation_index = self.automation.next_creation_index();
        }
        let platform_id = window_context.id();
        #[cfg(any(unix, windows))]
        let ipc_window_id = window_context.ipc_window_id();
        #[cfg(not(any(unix, windows)))]
        let ipc_window_id = u64::from(platform_id);
        self.windows.insert(platform_id, window_context);
        #[cfg(any(unix, windows))]
        self.invalidate_exit_record(ipc_window_id);
        #[cfg(any(unix, windows))]
        self.automation.emit(
            Some(ipc_window_id),
            "window_created",
            serde_json::json!({"window_id": ipc_window_id}),
        );
        Ok(ipc_window_id)
    }

    /// Reset parser and client-controlled state for a stable IPC window ID.
    #[cfg(any(unix, windows))]
    /// # Errors
    ///
    /// Returns an IPC error when the window is unknown, quarantined, or its PTY worker has exited.
    pub fn reset_terminal(&mut self, ipc_window_id: u64) -> Result<u64, IpcError> {
        let platform_id = self
            .windows
            .iter()
            .find_map(|(id, window)| (window.ipc_window_id() == ipc_window_id).then_some(*id))
            .ok_or_else(|| IpcError::new("window_not_found", "terminal window does not exist"))?;
        let completion = self.automation.next_write_token();
        self.windows
            .get_mut(&platform_id)
            .ok_or_else(|| IpcError::new("window_not_found", "terminal window disappeared"))?
            .reset_terminal_client(completion)?;
        Ok(completion)
    }

    /// Replace a pane's PTY and Vivid service while keeping its window and IPC identity.
    #[cfg(any(unix, windows))]
    /// # Errors
    ///
    /// Returns an IPC error for an unknown window or a replacement PTY or service startup failure.
    pub fn restart_terminal(&mut self, ipc_window_id: u64) -> Result<(), IpcError> {
        let window = self
            .windows
            .values_mut()
            .find(|window| window.ipc_window_id() == ipc_window_id)
            .ok_or_else(|| IpcError::new("window_not_found", "terminal window does not exist"))?;
        window.restart_terminal_client()
    }

    /// Close one window, terminating its terminal while the instance keeps serving.
    ///
    /// The graceful path releases the PTY hold and exits the terminal, so the window leaves
    /// through the normal `TerminalEvent::Exit` cleanup: pending automation requests fail with
    /// `pty_closed`, `window_closed` is emitted, and only a headed instance that lost its last
    /// window exits. With `force`, the child process group is killed first so a child ignoring
    /// hangup cannot outlive its window; a kill that fails — the child is already gone — never
    /// blocks the close.
    #[cfg(any(unix, windows))]
    /// # Errors
    ///
    /// Returns an IPC error when the window is unknown or graceful closure requires confirmation.
    pub fn close_window(&mut self, target: WindowId, force: bool) -> Result<(), IpcError> {
        let window = self
            .windows
            .get_mut(&target)
            .ok_or_else(|| IpcError::new("window_not_found", "terminal window does not exist"))?;
        if force {
            let _ = window.signal_process_group(crate::cli::IpcSignalName::Kill);
        }
        window.request_close();
        Ok(())
    }

    /// Look up one terminal window without exposing the processor's window map.
    pub fn window(&self, window_id: WindowId) -> Option<&WindowContext> {
        self.windows.get(&window_id)
    }

    /// Mutably look up one terminal window without exposing the processor's window map.
    pub fn window_mut(&mut self, window_id: WindowId) -> Option<&mut WindowContext> {
        self.windows.get_mut(&window_id)
    }

    /// Run the event loop.
    ///
    /// The result is exit code generate from the loop.
    ///
    /// # Errors
    ///
    /// Returns an error if event-loop initialization or execution fails.
    pub fn run(&mut self, event_loop: EventLoop<Event>) -> Result<(), Box<dyn Error>> {
        let result = event_loop.run_app(self);
        match self.initial_window_error.take() {
            Some(initial_window_error) => Err(initial_window_error),
            _ => result.map_err(Into::into),
        }
    }

    /// Run the event loop with no windowing system.
    ///
    /// This stands in for `EventLoop::run_app`: events arrive over `events` instead of from a
    /// compositor, and redraws are driven from `requested_redraw` rather than delivered as
    /// `RedrawRequested`. Everything else — dispatch, scheduling, automation bookkeeping — runs
    /// through the same code the windowed loop uses.
    /// Build the initial headless window, reporting the grid size it ended up with.
    ///
    /// Split out of [`Processor::run_headless`] so a caller can publish a session's real geometry
    /// before it starts serving.
    ///
    /// # Errors
    ///
    /// Returns an error when headless graphics, pane, PTY, or protocol-service initialization
    /// fails.
    pub fn start_headless(
        &mut self,
        headless: &HeadlessLoop,
    ) -> Result<(u16, u16), Box<dyn Error>> {
        self.on_init(LoopHandle::Headless(headless));
        if let Some(err) = self.initial_window_error.take() {
            self.on_exiting();
            return Err(err);
        }

        let Some(window_context) = self.windows.values().next() else {
            self.on_exiting();
            return Err(std::io::Error::other("headless startup produced no window").into());
        };

        let size_info = &window_context.display.size_info;
        Ok((
            size_info.columns().try_into().unwrap_or(u16::MAX),
            size_info.screen_lines().try_into().unwrap_or(u16::MAX),
        ))
    }

    /// Pump headless events until shutdown, then finish processor cleanup.
    ///
    /// # Errors
    ///
    /// Returns an error if headless loop execution or initialization fails.
    pub fn run_headless(
        &mut self,
        events: &mpsc::Receiver<Event>,
        headless: &HeadlessLoop,
    ) -> Result<(), Box<dyn Error>> {
        while self.pump_headless(events, headless) {}
        self.on_exiting();
        Ok(())
    }

    /// Run one headless iteration: a single blocking wait plus per-turn bookkeeping.
    ///
    /// Returns false when the loop must stop (exit requested or every sender gone), so an
    /// embedding host can interleave its own dispatch on the same thread between pumps.
    /// Finish with [`Self::finish_headless`] to run the shutdown bookkeeping `run_headless`
    /// performs after its loop.
    pub fn pump_headless(
        &mut self,
        events: &mpsc::Receiver<Event>,
        headless: &HeadlessLoop,
    ) -> bool {
        self.pump_headless_with_max_wait(events, headless, Duration::MAX)
    }

    /// Pump one iteration, limiting the event wait when an embedder has pending work.
    ///
    /// Native events still wake the loop immediately. The limit applies only to the
    /// blocking receive, leaving event dispatch, draw pacing and shutdown unchanged.
    pub fn pump_headless_with_max_wait(
        &mut self,
        events: &mpsc::Receiver<Event>,
        headless: &HeadlessLoop,
        max_wait: Duration,
    ) -> bool {
        let handle = LoopHandle::Headless(headless);
        if headless.exiting() {
            return false;
        }
        // Block until the scheduler's next deadline, then drain everything already queued so
        // a burst of PTY output costs one pass rather than one pass per event.
        match events.recv_timeout(self.headless_wait(headless).min(max_wait)) {
            Ok(event) => self.on_user_event(handle, event),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
            // Every sender is gone, so nothing can wake this loop again.
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
        while !headless.exiting()
            && let Ok(event) = events.try_recv()
        {
            self.on_user_event(handle, event);
        }

        if headless.exiting() {
            return false;
        }

        // Same per-iteration bookkeeping winit drives through `AboutToWait`.
        self.on_about_to_wait(handle);

        #[cfg(any(unix, windows))]
        self.poll_ephemeral_teardown();
        if headless.exiting() {
            return false;
        }

        self.draw_headless(handle);
        true
    }

    /// Shut down after a [`Self::pump_headless`] loop: fail pending automation requests and
    /// release windows, exactly as `run_headless` does when its loop ends.
    pub fn finish_headless(&mut self) {
        self.on_exiting();
    }

    /// How long the headless loop may block before it must run again.
    fn headless_wait(&mut self, headless: &HeadlessLoop) -> Duration {
        let scheduled = self.scheduler.update();

        // A window waiting to draw must not be held up by an idle scheduler. Wake at the frame
        // cap rather than immediately, so a pending redraw cannot spin the loop.
        let redraw_pending = self
            .windows
            .values()
            .any(|window_context| window_context.display.window.requested_redraw);
        let draw_deadline = redraw_pending.then_some(self.next_headless_draw);

        let deadline = match (scheduled, draw_deadline) {
            (Some(scheduled), Some(draw)) => Some(scheduled.min(draw)),
            (scheduled, draw) => scheduled.or(draw),
        };

        // An armed linger or a due launcher check must wake the loop even when idle.
        #[cfg(any(unix, windows))]
        let deadline = match (deadline, self.ephemeral_wake()) {
            (Some(deadline), Some(wake)) => Some(deadline.min(wake)),
            (deadline, wake) => deadline.or(wake),
        };

        match deadline {
            Some(deadline) => deadline.saturating_duration_since(Instant::now()),
            None => headless.idle_wait,
        }
    }

    /// Draw every window that asked to be redrawn.
    ///
    /// With no compositor there is no vsync to pace against, so draws are capped. A screenshot
    /// never observes a stale frame despite the cap: `request_screenshot` paints on demand when
    /// the window is headless and dirty.
    fn draw_headless(&mut self, event_loop: LoopHandle<'_>) {
        if self.next_headless_draw > Instant::now() {
            return;
        }

        let window_ids: Vec<_> = self
            .windows
            .iter()
            .filter(|(_, window_context)| window_context.display.window.requested_redraw)
            .map(|(window_id, _)| *window_id)
            .collect();
        if window_ids.is_empty() {
            return;
        }

        self.next_headless_draw = Instant::now() + HEADLESS_MIN_FRAME_INTERVAL;
        for window_id in window_ids {
            self.on_window_event(event_loop, window_id, WindowEvent::RedrawRequested);
        }
    }

    /// Check if an event is irrelevant and can be skipped.
    fn skip_window_event(event: &WindowEvent) -> bool {
        matches!(
            event,
            WindowEvent::KeyboardInput { is_synthetic: true, .. }
                | WindowEvent::ActivationTokenDone { .. }
                | WindowEvent::DoubleTapGesture { .. }
                | WindowEvent::TouchpadPressure { .. }
                | WindowEvent::RotationGesture { .. }
                | WindowEvent::CursorEntered { .. }
                | WindowEvent::PinchGesture { .. }
                | WindowEvent::AxisMotion { .. }
                | WindowEvent::PanGesture { .. }
                | WindowEvent::Destroyed
                | WindowEvent::ThemeChanged(_)
        )
    }

    /// Resolve the public stable window ID or focused-window fallback.
    #[cfg(any(unix, windows))]
    fn resolve_ipc_target(&self, requested: Option<u64>) -> Result<WindowId, IpcError> {
        match requested {
            Some(requested) => self
                .windows
                .iter()
                .find_map(|(id, window)| (window.ipc_window_id() == requested).then_some(*id))
                .ok_or_else(|| {
                    IpcError::new(
                        "window_not_found",
                        format!("no Vivido window with ID {requested}"),
                    )
                }),
            None => self
                .windows
                .iter()
                .find_map(|(id, window)| window.is_focused().then_some(*id))
                // A headless window is never focused: no compositor ever sends it `Focused`. Fall
                // back to the only window when there is exactly one, so an unqualified request is
                // unambiguous rather than unanswerable. With several windows focus is still the
                // only way to pick one implicitly, and the caller must name a window instead.
                .or_else(|| match self.windows.len() {
                    1 => self.windows.keys().next().copied(),
                    _ => None,
                })
                .ok_or_else(|| {
                    IpcError::new(
                        "no_focused_window",
                        match self.windows.len() {
                            0 => String::from("this Vivido instance has no windows"),
                            count => format!(
                                "no focused Vivido window; pass --window-id to choose one of the \
                                 {count} open windows"
                            ),
                        },
                    )
                }),
        }
    }

    /// Windows whose child process is still running. Reported as `conpty_handles` in
    /// `inspect`: ConPTY sessions exhaust desktop heap around 64 concurrent windows per
    /// process, so the live-terminal count is the gauge automation watches.
    fn live_pty_count(&self) -> usize {
        self.windows.values().filter(|window| window.automation.exit_status.is_none()).count()
    }

    /// Record the launcher a foreground `--ephemeral` session watches. A daemon reparented
    /// by detaching has no meaningful launcher, so detached sessions leave this unset and
    /// rely on disconnect teardown alone.
    #[cfg(any(unix, windows))]
    pub fn set_ephemeral_launcher(&mut self, pid: u32) {
        self.ephemeral_launcher = Some(pid);
    }

    /// Ask once per pump whether an `--ephemeral` session must shut down, and request it.
    ///
    /// Teardown fires when the last client has been gone for the linger (which tolerates the
    /// gaps between one-shot client commands) or when the watched launcher is dead. Shutdown
    /// itself flows through the ordinary event so windows, children, sockets, and the
    /// registry are cleaned up exactly as for `quit`.
    #[cfg(any(unix, windows))]
    fn poll_ephemeral_teardown(&mut self) {
        if !self.cli_options.ephemeral {
            return;
        }
        let now = Instant::now();
        let launcher_dead = match self.ephemeral_launcher {
            Some(pid)
                if now.duration_since(self.ephemeral_launcher_checked)
                    >= EPHEMERAL_LAUNCHER_POLL =>
            {
                self.ephemeral_launcher_checked = now;
                !launcher_is_alive(pid)
            },
            _ => false,
        };
        if ephemeral_exit_due(now, self.ephemeral_quiescent_since, launcher_dead) {
            let _ = self.proxy.send_event(Event::new(EventType::Shutdown, None));
        }
    }

    /// Earliest instant the headless loop must wake for `--ephemeral` bookkeeping: an armed
    /// linger deadline, or the next launcher-liveness poll.
    #[cfg(any(unix, windows))]
    fn ephemeral_wake(&self) -> Option<Instant> {
        let linger = self.ephemeral_quiescent_since.map(|since| since + EPHEMERAL_LINGER);
        let launcher = self
            .ephemeral_launcher
            .map(|_| self.ephemeral_launcher_checked + EPHEMERAL_LAUNCHER_POLL);
        match (linger, launcher) {
            (Some(linger), Some(launcher)) => Some(linger.min(launcher)),
            (linger, launcher) => linger.or(launcher),
        }
    }

    /// Search one named window, or every window in creation order, for a text pattern.
    ///
    /// An unnamed search covers all windows so agents can locate a control without knowing
    /// which window owns it; creation order keeps the combined matches deterministic.
    #[cfg(any(unix, windows))]
    fn find_text_matches(
        &self,
        params: &crate::cli::IpcFindText,
    ) -> Result<serde_json::Value, IpcError> {
        if params.pattern.is_empty() {
            return Err(IpcError::new("invalid_params", "pattern must not be empty"));
        }
        if params.pattern.len() > crate::polling::ipc::MAX_FIND_TEXT_PATTERN_BYTES {
            return Err(IpcError::new("invalid_params", "pattern exceeds 1 KiB"));
        }
        if params.regex {
            compile_regex(&params.pattern)?;
        }
        let targets = match params.window_id {
            Some(requested) => vec![self.resolve_ipc_target(Some(requested))?],
            None => {
                let mut targets: Vec<_> = self
                    .windows
                    .iter()
                    .map(|(id, window)| (window.creation_index(), *id))
                    .collect();
                targets.sort_by_key(|(index, _)| *index);
                targets.into_iter().map(|(_, id)| id).collect()
            },
        };
        let per_window = usize::from(
            params
                .max_matches
                .clamp(1, crate::polling::ipc::MAX_FIND_TEXT_MATCHES_PER_WINDOW as u16),
        );
        let mut matches = Vec::new();
        let mut truncated = false;
        for target in targets {
            let window = &self.windows[&target];
            for found in window.find_text(params.pattern.as_bytes(), params.regex, per_window) {
                if matches.len() >= crate::polling::ipc::MAX_FIND_TEXT_MATCHES_TOTAL {
                    truncated = true;
                    break;
                }
                matches.push(serde_json::json!({
                    "window_id": window.ipc_window_id(),
                    "text": found.text,
                    "grid": {
                        "row": found.row,
                        "col_start": found.col_start,
                        "col_end": found.col_end,
                    },
                    "pixels": {
                        "x": found.pixel_x,
                        "y": found.pixel_y,
                        "width": found.pixel_width,
                        "height": found.pixel_height,
                    },
                }));
            }
            if truncated {
                break;
            }
        }
        Ok(serde_json::json!({"matches": matches, "truncated": truncated}))
    }

    #[cfg(any(unix, windows))]
    fn handle_ipc_request(&mut self, event_loop: LoopHandle<'_>, request: IpcRequest) {
        if request.method == "hello"
            && let Some(credential) = request.params.get("control")
        {
            match self.bind_control(credential) {
                Ok(binding) => {
                    let reply = binding.public();
                    request.connection.bind_control(Some(binding));
                    request
                        .connection
                        .reply(request.id, serde_json::json!({"version":2,"control":reply}));
                },
                Err(error) => {
                    request.connection.bind_control(None);
                    request.connection.error(request.id, error);
                },
            }
            return;
        }
        if let Err(error) = self.check_control(&request) {
            request.connection.error(request.id, error);
            return;
        }
        if request.method == "hello" {
            request.connection.reply(
                request.id,
                crate::polling::ipc::hello_result(
                    &self.cli_options,
                    &self.host_methods,
                    &self.host_method_capabilities,
                ),
            );
            return;
        }
        // A claimed method belongs to the embedding host, which answers it from its own state.
        // Queue it verbatim rather than dispatching: the host owns the reply.
        if self.host_methods.contains(&request.method) {
            self.host_requests.push(request);
            return;
        }

        use crate::cli::{
            IpcCloseWindow, IpcConfig, IpcExec, IpcFindText, IpcGetConfig, IpcGetGrid, IpcGetText,
            IpcInputRoute, IpcKey, IpcMouse, IpcPaste, IpcResize, IpcScreenshot, IpcSetGeometry,
            IpcSetGeometryBatch, IpcSetLevel, IpcSetVisible, IpcSignal, IpcSubscribe, IpcTarget,
            IpcTranscript, IpcTyping, IpcWaitCommon, IpcWaitFrame, IpcWaitOutput, IpcWaitSequence,
            IpcWaitStable, IpcWaitText,
        };

        let result = match request.method.as_str() {
            "ping" => {
                request.connection.reply(request.id, serde_json::json!({"pong": true}));
                return;
            },
            "reset_terminal" => {
                let params: IpcTarget = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id).and_then(|target| {
                    let window_id = self.windows[&target].ipc_window_id();
                    self.reset_terminal(window_id).map(|completion| {
                        serde_json::json!({
                            "window_id": window_id,
                            "completion": completion,
                            "accepted": true,
                        })
                    })
                })
            },
            "restart_terminal" => {
                let params: IpcTarget = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id).and_then(|target| {
                    let window_id = self.windows[&target].ipc_window_id();
                    self.restart_terminal(window_id)
                        .map(|()| serde_json::json!({"window_id": window_id, "restarted": true}))
                })
            },
            // A headless instance outlives its last window, so it needs an explicit way to stop.
            "quit" => {
                request.connection.reply(request.id, serde_json::json!({"quitting": true}));
                event_loop.exit();
                return;
            },
            "unsubscribe" => {
                #[derive(serde::Deserialize)]
                struct Params {
                    subscription_id: u64,
                }
                let params: Params = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if self.automation.unsubscribe(request.connection.id(), params.subscription_id) {
                    request.connection.reply(request.id, serde_json::json!({}));
                } else {
                    request.connection.error(
                        request.id,
                        IpcError::new("invalid_params", "unknown subscription ID"),
                    );
                }
                return;
            },
            "create_window" => {
                let options: WindowOptions = match decode_ipc_params(&request) {
                    Ok(options) => options,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let created = if self.windows.is_empty() {
                    self.create_initial_window(event_loop, options)
                } else {
                    self.create_window(event_loop, options)
                };
                match created {
                    Ok(window_id) => request
                        .connection
                        .reply(request.id, serde_json::json!({"window_id": window_id})),
                    Err(error) => request.connection.error(
                        request.id,
                        IpcError::new(
                            "invalid_params",
                            format!("failed to create window: {error}"),
                        ),
                    ),
                }
                return;
            },
            "close_window" => {
                let params: IpcCloseWindow = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id).and_then(|target| {
                    let window_id = self.windows[&target].ipc_window_id();
                    self.close_window(target, params.force).map(|()| {
                        serde_json::json!({
                            "window_id": window_id,
                            "closed": true,
                            "forced": params.force,
                        })
                    })
                })
            },
            "config" => {
                let params: IpcConfig = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let requested = match params.window_id {
                    Some(-1) | None => None,
                    Some(id) => match u64::try_from(id) {
                        Ok(id) => Some(id),
                        Err(_) => {
                            request.connection.error(
                                request.id,
                                IpcError::new("invalid_params", "window ID must be -1 or unsigned"),
                            );
                            return;
                        },
                    },
                };
                let mut options = ParsedOptions::from_options(&params.options);
                let mut matched = requested.is_none();
                for window in self
                    .windows
                    .values_mut()
                    .filter(|window| requested.is_none_or(|id| id == window.ipc_window_id()))
                {
                    matched = true;
                    if params.reset {
                        window.reset_window_config(self.config.clone());
                    } else {
                        window.add_window_config(self.config.clone(), &options);
                    }
                    schedule_message_timeout(
                        &window.message_buffer,
                        window.config(),
                        &mut self.scheduler,
                        window.id(),
                    );
                }
                if matched {
                    if requested.is_none() {
                        if params.reset {
                            self.global_ipc_options.clear();
                        } else {
                            self.global_ipc_options.append(&mut options);
                        }
                    }
                    Ok(serde_json::json!({}))
                } else {
                    Err(IpcError::new("window_not_found", "configuration target does not exist"))
                }
            },
            "get_config" => {
                let params: IpcGetConfig = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let config = match params.window_id {
                    Some(-1) | None => {
                        self.global_ipc_options.override_config_rc(self.config.clone())
                    },
                    Some(id) => {
                        let id = match u64::try_from(id) {
                            Ok(id) => id,
                            Err(_) => {
                                request.connection.error(
                                    request.id,
                                    IpcError::new(
                                        "invalid_params",
                                        "window ID must be -1 or unsigned",
                                    ),
                                );
                                return;
                            },
                        };
                        match self.windows.values().find(|window| window.ipc_window_id() == id) {
                            Some(window) => Rc::new(window.config().clone()),
                            None => {
                                request.connection.error(
                                    request.id,
                                    IpcError::new(
                                        "window_not_found",
                                        format!("no Vivido window with ID {id}"),
                                    ),
                                );
                                return;
                            },
                        }
                    },
                };
                match serde_json::to_value(&*config) {
                    Ok(config) => Ok(serde_json::json!({"config": config})),
                    Err(error) => Err(IpcError::new(
                        "unsupported",
                        format!("failed to serialize configuration: {error}"),
                    )),
                }
            },
            "semantic_regions" => decode_ipc_params::<IpcTarget>(&request).and_then(|params|
                self.resolve_ipc_target(params.window_id).map(|target| {
                    let window = &self.windows[&target];
                    window.automation.act.regions.observe(window)
                })
            ),
            "publish_regions" => self.publish_regions(&request),
            "control_status" => decode_ipc_params::<IpcTarget>(&request).and_then(|params|
                self.resolve_ipc_target(params.window_id).map(|target| {
                    let window = &self.windows[&target];
                    serde_json::json!({"window_id":window.ipc_window_id(), "incarnation":window.automation.act.incarnation(),
                        "last_act_key":window.automation.act.last_key(),"screen_sequence":window.automation.screen_sequence,
                        "frame_sequence":window.automation.frame_sequence})
                })
            ),
            "grant_control" => self.grant_control(&request),
            "revoke_control" => self.revoke_control(&request),
            "act" => {
                if let Err(error) = self.guarded_act(&request) {
                    request.connection.error(request.id, error);
                }
                return;
            },
            "typing" => {
                let params: IpcTyping = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.queue_ipc_input(params.window_id, params.text.into_bytes(), &request);
                return;
            },
            "key" => {
                let params: IpcKey = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let target = match self.resolve_ipc_target(params.target.window_id) {
                    Ok(target) => target,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if !(1..=1000).contains(&params.repeat) {
                    request.connection.error(
                        request.id,
                        IpcError::new("invalid_params", "key repeat must be 1 through 1000"),
                    );
                    return;
                }
                let mut bytes = Vec::new();
                for repeat_index in 0..params.repeat {
                    let encoded = match params.route {
                        IpcInputRoute::Application => crate::input::keyboard::encode_ipc_key_event(
                            &params.key,
                            &params.mods,
                            self.windows[&target].terminal_mode(),
                            repeat_index > 0,
                        ),
                        IpcInputRoute::Ui => self.windows.get_mut(&target).unwrap().ui_key(
                            &params,
                            repeat_index > 0,
                            #[cfg(target_os = "macos")]
                            event_loop.winit(),
                            &self.proxy,
                            &mut self.clipboard,
                            &mut self.scheduler,
                        ),
                    };
                    match encoded {
                        Ok(encoded) => bytes.extend(encoded),
                        Err(error) => {
                            request.connection.error(request.id, error);
                            return;
                        },
                    }
                }
                if bytes.is_empty() {
                    request.connection.reply(request.id, serde_json::json!({"written_bytes": 0}));
                } else {
                    let window_id = self.windows[&target].ipc_window_id();
                    self.queue_ipc_input(Some(window_id), bytes, &request);
                }
                return;
            },
            "paste" => {
                let params: IpcPaste = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if params.text.len() > MAX_INPUT_BYTES {
                    Err(IpcError::new("limit_exceeded", "paste payload exceeds 1 MiB"))
                } else {
                    let target = match self.resolve_ipc_target(params.target.window_id) {
                        Ok(target) => target,
                        Err(error) => {
                            request.connection.error(request.id, error);
                            return;
                        },
                    };
                    let bytes = match params.route {
                        IpcInputRoute::Application => {
                            self.windows[&target].application_paste(&params.text)
                        },
                        IpcInputRoute::Ui => self.windows.get_mut(&target).unwrap().ui_paste(
                            &params.text,
                            #[cfg(target_os = "macos")]
                            event_loop.winit(),
                            &self.proxy,
                            &mut self.clipboard,
                            &mut self.scheduler,
                        ),
                    };
                    if bytes.is_empty() {
                        request.connection.reply(request.id, serde_json::json!({}));
                    } else {
                        let window_id = self.windows[&target].ipc_window_id();
                        self.queue_ipc_input(Some(window_id), bytes, &request);
                    }
                    return;
                }
            },
            "drop_file" => {
                let params: crate::cli::IpcDropFile = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let target = match self.resolve_ipc_target(params.target.window_id) {
                    Ok(target) => target,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if !params.path.is_absolute() {
                    request.connection.error(
                        request.id,
                        IpcError::new("invalid_params", "drop-file needs an absolute path"),
                    );
                    return;
                }
                if !(1..=86_400_000).contains(&params.timeout) {
                    request.connection.error(
                        request.id,
                        IpcError::new("invalid_params", "timeout must be 1 ms through 24 hours"),
                    );
                    return;
                }
                let window = self.windows.get_mut(&target).unwrap();
                match window.automation_drop_file(&params.path, params.at, params.type_path) {
                    Ok((handle, name, length)) => {
                        // The trusted indication a drag shows: automation does not make a transfer
                        // silent (spec file-drop §7).
                        replace_file_drop_message(
                            &mut window.message_buffer,
                            format!(
                                "Automation is copying {name} ({length} bytes) to the remote receiver"
                            ),
                            MessageType::Warning,
                        );
                        window.display.pending_update.dirty = true;
                        window.dirty = true;
                        window.display.window.request_redraw();
                        window.automation.waiters.push(Waiter {
                            connection: request.connection.clone(),
                            request_id: request.id,
                            deadline: Instant::now() + Duration::from_millis(params.timeout),
                            kind: WaitKind::FileDrop { handle },
                        });
                        self.evaluate_waiters(target);
                        self.schedule_automation_timer(target);
                    },
                    Err(refused) => {
                        use crate::vivid::file_drop::{LocalDropDisposition, TOO_MANY_PENDING};
                        let error = match refused {
                            // No fallback to typing the local path, which is what an unbound drag
                            // does: an automation caller asked for a copy, not for text.
                            LocalDropDisposition::NoBinding => IpcError::new(
                                "no_file_drop_binding",
                                "no receiver is bound to this window; is vvreceive running on the \
                                 remote host?",
                            ),
                            LocalDropDisposition::Rejected(TOO_MANY_PENDING) => IpcError::new(
                                "busy",
                                "the receiver already has as many drops pending as it accepts",
                            ),
                            LocalDropDisposition::Rejected(reason) => {
                                IpcError::new("file_drop_rejected", reason)
                            },
                            LocalDropDisposition::Offered => {
                                IpcError::new("internal", "an offered drop was reported refused")
                            },
                        };
                        request.connection.error(request.id, error);
                    },
                }
                return;
            },
            "mouse" => {
                let params: IpcMouse = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let (requested, route) = match &params.action {
                    crate::cli::IpcMouseAction::Move(position) => {
                        (position.target.window_id, position.route)
                    },
                    crate::cli::IpcMouseAction::Click(action)
                    | crate::cli::IpcMouseAction::DoubleClick(action)
                    | crate::cli::IpcMouseAction::Down(action)
                    | crate::cli::IpcMouseAction::Up(action)
                    | crate::cli::IpcMouseAction::Drag(action) => {
                        (action.position.target.window_id, action.position.route)
                    },
                    crate::cli::IpcMouseAction::Path(path) => (path.target.window_id, path.route),
                    crate::cli::IpcMouseAction::Scroll(action) => {
                        (action.position.target.window_id, action.position.route)
                    },
                };
                let target = match self.resolve_ipc_target(requested) {
                    Ok(target) => target,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if let crate::cli::IpcMouseAction::Path(path) = &params.action
                    && path.duration.is_some()
                {
                    self.start_paced_gesture(event_loop, target, path.clone(), request);
                    return;
                }
                match route {
                    IpcInputRoute::Application => {
                        let result = match &params.action {
                            crate::cli::IpcMouseAction::Path(path) => {
                                self.windows[&target].application_mouse_path(path)
                            },
                            _ => self.windows[&target].application_mouse(&params),
                        };
                        match result {
                            Ok(bytes) => {
                                let window_id = self.windows[&target].ipc_window_id();
                                if let crate::cli::IpcMouseAction::Path(path) = &params.action
                                    && path.wait_frame
                                {
                                    self.queue_gesture_input(target, bytes, path, &request);
                                } else {
                                    self.queue_ipc_input(Some(window_id), bytes, &request);
                                }
                            },
                            Err(error) => request.connection.error(request.id, error),
                        }
                    },
                    IpcInputRoute::Ui => {
                        let result = match &params.action {
                            crate::cli::IpcMouseAction::Path(path) => {
                                self.windows.get_mut(&target).unwrap().ui_mouse_path(
                                    path,
                                    #[cfg(target_os = "macos")]
                                    event_loop.winit(),
                                    &self.proxy,
                                    &mut self.clipboard,
                                    &mut self.scheduler,
                                )
                            },
                            _ => self.windows.get_mut(&target).unwrap().ui_mouse(
                                &params,
                                #[cfg(target_os = "macos")]
                                event_loop.winit(),
                                &self.proxy,
                                &mut self.clipboard,
                                &mut self.scheduler,
                            ),
                        };
                        match result {
                            Ok(bytes) if bytes.is_empty() => {
                                if let crate::cli::IpcMouseAction::Path(path) = &params.action
                                    && path.wait_frame
                                {
                                    self.queue_gesture_input(target, bytes, path, &request);
                                } else {
                                    request.connection.reply(request.id, serde_json::json!({}));
                                }
                            },
                            Ok(bytes) => {
                                let window_id = self.windows[&target].ipc_window_id();
                                if let crate::cli::IpcMouseAction::Path(path) = &params.action
                                    && path.wait_frame
                                {
                                    self.queue_gesture_input(target, bytes, path, &request);
                                } else {
                                    self.queue_ipc_input(Some(window_id), bytes, &request);
                                }
                            },
                            Err(error) => request.connection.error(request.id, error),
                        }
                    },
                }
                return;
            },
            "resize" => {
                let params: IpcResize = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let target = match self.resolve_ipc_target(params.target.window_id) {
                    Ok(target) => target,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if self.windows[&target]
                    .automation
                    .waiters
                    .iter()
                    .any(|waiter| matches!(waiter.kind, WaitKind::Resize { .. }))
                {
                    Err(IpcError::new(
                        "limit_exceeded",
                        "a resize is already pending for this window",
                    ))
                } else {
                    let after_resize = self.windows[&target].automation.resize_confirmation;
                    match self.windows[&target].request_automation_resize(
                        params.columns,
                        params.rows,
                        params.width,
                        params.height,
                    ) {
                        Ok((width, height, grid)) => {
                            let (columns, rows) =
                                grid.map_or((None, None), |(c, r)| (Some(c), Some(r)));
                            self.register_wait_for_target(
                                target,
                                5_000,
                                WaitKind::Resize {
                                    columns,
                                    rows,
                                    width,
                                    height,
                                    after_resize,
                                    pty_token: None,
                                    pty_complete: false,
                                },
                                &request,
                            );

                            // A compositor would answer the size request with `Resized`, which is
                            // what confirms the wait. Nothing will do that for a headless window,
                            // whose size already changed, so deliver the same event ourselves.
                            if self.windows[&target].display.window.is_headless() {
                                self.on_window_event(
                                    event_loop,
                                    target,
                                    WindowEvent::Resized(PhysicalSize::new(width, height)),
                                );
                            }
                            return;
                        },
                        Err(error) => Err(error),
                    }
                }
            },
            "set_geometry" => {
                let params: IpcSetGeometry = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                match self.resolve_ipc_target(params.target.window_id) {
                    Ok(target) => {
                        let result = self.windows[&target].request_automation_geometry(
                            params.x,
                            params.y,
                            params.width,
                            params.height,
                        );

                        // A compositor answers a size request with `Resized`, which is what
                        // reflows the grid and the PTY. Nothing will do that for a headless
                        // window, whose size already changed, so deliver the same event here.
                        if result.is_ok()
                            && self.windows[&target].display.window.is_headless()
                            && let (Some(width), Some(height)) = (params.width, params.height)
                        {
                            self.on_window_event(
                                event_loop,
                                target,
                                WindowEvent::Resized(PhysicalSize::new(width, height)),
                            );
                        }

                        result
                    },
                    Err(error) => Err(error),
                }
            },
            "set_geometry_batch" => {
                let params: IpcSetGeometryBatch = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };

                // Apply every window's geometry within this one request so the moves land in a
                // single pass and the window server presents them together, instead of one window
                // trailing the next as a per-window round trip would. A window that closed mid-drag
                // is skipped rather than aborting its neighbours: the next sync no longer names it.
                let mut applied = Vec::with_capacity(params.items.len());
                let mut headless_resizes = Vec::new();
                for item in &params.items {
                    let Ok(target) = self.resolve_ipc_target(item.target.window_id) else {
                        continue;
                    };
                    let Ok(mut value) = self.windows[&target].request_automation_geometry(
                        item.x,
                        item.y,
                        item.width,
                        item.height,
                    ) else {
                        continue;
                    };
                    if let Some(map) = value.as_object_mut() {
                        map.insert(
                            "window_id".to_string(),
                            serde_json::json!(self.windows[&target].ipc_window_id()),
                        );
                    }
                    applied.push(value);
                    if self.windows[&target].display.window.is_headless()
                        && let (Some(width), Some(height)) = (item.width, item.height)
                    {
                        headless_resizes.push((target, width, height));
                    }
                }

                // A compositor answers each size request with `Resized`; nothing does for a
                // headless window, so deliver those here as the single-window path does.
                for (target, width, height) in headless_resizes {
                    self.on_window_event(
                        event_loop,
                        target,
                        WindowEvent::Resized(PhysicalSize::new(width, height)),
                    );
                }

                Ok(serde_json::json!({ "items": applied }))
            },
            "set_visible" => {
                let params: IpcSetVisible = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.target.window_id).map(|target| {
                    if let Some(window) = self.windows.get_mut(&target) {
                        window.request_automation_visible(params.visible);
                    }
                    serde_json::json!({"visible": params.visible})
                })
            },
            "set_level" => {
                let params: IpcSetLevel = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.target.window_id).map(|target| {
                    self.windows[&target].set_automation_level(params.level);
                    serde_json::json!({"level": params.level})
                })
            },
            "signal" => {
                let params: IpcSignal = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.target.window_id).and_then(|target| {
                    self.windows[&target]
                        .signal_process_group(params.signal)
                        .map(|process_group| serde_json::json!({"process_group_id": process_group}))
                })
            },
            "get_text" => {
                let params: IpcGetText = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if params.rows.is_some_and(|rows| rows == 0 || rows > 1000) {
                    Err(IpcError::new("invalid_params", "rows must be 1 through 1000"))
                } else {
                    self.resolve_ipc_target(params.window_id).and_then(|id| {
                        let text = self.windows[&id].text(params.rows);
                        if text.len() > MAX_IPC_TEXT_BYTES {
                            Err(IpcError::new("limit_exceeded", "terminal text exceeds 16 MiB"))
                        } else {
                            Ok(serde_json::json!({"text": text}))
                        }
                    })
                }
            },
            "find_text" => {
                let params: IpcFindText = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.find_text_matches(&params)
            },
            "exec" => {
                let params: IpcExec = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if params.command.is_empty() {
                    Err(IpcError::new("invalid_params", "command must not be empty"))
                } else if params.command.len() > crate::exec::MAX_EXEC_COMMAND_BYTES {
                    Err(IpcError::new("invalid_params", "command exceeds 64 KiB"))
                } else if params.timeout == 0 || params.timeout > crate::exec::MAX_EXEC_TIMEOUT_MS {
                    Err(IpcError::new("invalid_params", "timeout must be 1 ms through 24 hours"))
                } else {
                    match self.resolve_ipc_target(params.window_id) {
                        Ok(target) => {
                            // The worker owns the whole wait: the event loop stays responsive
                            // while the command runs, and the reply arrives when it completes.
                            let cwd = self.windows[&target].current_directory();
                            match crate::exec::spawn_exec_command(
                                request.connection.clone(),
                                request.id,
                                params.command,
                                cwd,
                                params.timeout,
                            ) {
                                Ok(()) => return,
                                Err(error) => Err(IpcError::new("exec_failed", error.to_string())),
                            }
                        },
                        Err(error) => Err(error),
                    }
                }
            },
            "screenshot" => {
                let params: IpcScreenshot = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let target = match self.resolve_ipc_target(params.window_id) {
                    Ok(target) => target,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                match self.windows.get_mut(&target).unwrap().request_screenshot(
                    request.connection.clone(),
                    request.id,
                    &mut self.scheduler,
                ) {
                    Ok(()) => return,
                    Err(message) => Err(IpcError::new("unsupported", message)),
                }
            },
            "list_windows" => {
                let mut windows: Vec<_> =
                    self.windows.values().map(WindowContext::automation_summary).collect();
                windows.sort_by_key(|window| window["creation_index"].as_u64().unwrap_or(0));
                Ok(serde_json::json!({"windows": windows}))
            },
            "inspect" => {
                let params: IpcTarget = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id).map(|target| {
                    self.windows[&target]
                        .automation_inspect(self.automation.event_sequence(), self.live_pty_count())
                })
            },
            "diagnose" => {
                #[derive(serde::Deserialize)]
                struct Params {
                    window_id: Option<u64>,
                    #[serde(default = "default_vivid_trace_limit")]
                    trace_limit: u16,
                }
                let params: Params = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if params.trace_limit == 0
                    || params.trace_limit > crate::vivid::trace::MAX_QUERY_EVENTS
                {
                    Err(IpcError::new("invalid_params", "trace_limit must be 1 through 512"))
                } else {
                    self.resolve_ipc_target(params.window_id).map(|target| {
                        self.windows[&target].automation_diagnose(
                            self.automation.event_sequence(),
                            params.trace_limit,
                            self.live_pty_count(),
                        )
                    })
                }
            },
            "vivid_sessions" => {
                let params: IpcTarget = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id)
                    .map(|target| self.windows[&target].automation_vivid_sessions())
            },
            "vivid_surfaces" => {
                let params: IpcTarget = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id)
                    .map(|target| self.windows[&target].automation_vivid_surfaces())
            },
            "vivid_surface_status" => {
                #[derive(serde::Deserialize)]
                struct Params {
                    window_id: Option<u64>,
                    session_id: u64,
                    context_id: u64,
                    surface_id: u64,
                }
                let params: Params = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id).and_then(|target| {
                    self.windows[&target].automation_vivid_surface(
                        params.session_id,
                        params.context_id,
                        params.surface_id,
                    )
                })
            },
            "vivid_tracks" => {
                let params: IpcTarget = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id)
                    .map(|target| self.windows[&target].automation_vivid_tracks())
            },
            "vivid_track_status" => {
                #[derive(serde::Deserialize)]
                struct Params {
                    window_id: Option<u64>,
                    session_id: u64,
                    context_id: u64,
                    surface_id: u64,
                    track_id: u64,
                }
                let params: Params = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id).and_then(|target| {
                    self.windows[&target].automation_vivid_track(
                        params.session_id,
                        params.context_id,
                        params.surface_id,
                        params.track_id,
                    )
                })
            },
            "vivid_scene_status" => {
                #[derive(serde::Deserialize)]
                struct Params {
                    window_id: Option<u64>,
                    session_id: u64,
                    #[serde(default = "default_vivid_scene_nodes")]
                    maximum_nodes: u64,
                }
                let params: Params = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.window_id).and_then(|target| {
                    self.windows[&target]
                        .automation_vivid_scene(params.session_id, params.maximum_nodes)
                })
            },
            "vivid_trace" => {
                #[derive(serde::Deserialize)]
                struct Around {
                    sequence: u64,
                    #[serde(default = "default_vivid_trace_around_count")]
                    preceding: u16,
                    #[serde(default = "default_vivid_trace_around_count")]
                    following: u16,
                }

                #[derive(serde::Deserialize)]
                struct Params {
                    window_id: Option<u64>,
                    after: Option<u64>,
                    #[serde(default)]
                    tail: bool,
                    before: Option<u64>,
                    around: Option<Around>,
                    #[serde(default = "default_vivid_trace_limit")]
                    limit: u16,
                    #[serde(default)]
                    timeout: u64,
                    #[serde(default)]
                    follow: bool,
                    session_id: Option<u64>,
                    context_id: Option<u64>,
                    surface_id: Option<u64>,
                    track_id: Option<u64>,
                    category: Option<crate::vivid::trace::TraceCategory>,
                    #[serde(default)]
                    recovery_only: bool,
                }
                let params: Params = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let identity_valid = params.context_id.is_none() || params.session_id.is_some();
                let identity_valid = identity_valid
                    && (params.surface_id.is_none() || params.context_id.is_some())
                    && (params.track_id.is_none() || params.surface_id.is_some());
                let selector_count = [
                    params.after.is_some(),
                    params.tail,
                    params.before.is_some(),
                    params.around.is_some(),
                ]
                .into_iter()
                .filter(|selected| *selected)
                .count();
                let around_count = params
                    .around
                    .as_ref()
                    .map(|around| u32::from(around.preceding) + u32::from(around.following));
                let non_forward = params.tail || params.before.is_some() || params.around.is_some();
                if params.limit == 0
                    || params.limit > crate::vivid::trace::MAX_QUERY_EVENTS
                    || !identity_valid
                    || selector_count > 1
                    || (params.follow && non_forward)
                    || around_count.is_some_and(|count| {
                        !(1..=u32::from(crate::vivid::trace::MAX_QUERY_EVENTS)).contains(&count)
                    })
                    || (params.follow && !(1..=24 * 60 * 60 * 1000).contains(&params.timeout))
                {
                    Err(IpcError::new(
                        "invalid_params",
                        "invalid Vivid trace limit, timeout, or identity filter",
                    ))
                } else {
                    let target = match self.resolve_ipc_target(params.window_id) {
                        Ok(target) => target,
                        Err(error) => {
                            request.connection.error(request.id, error);
                            return;
                        },
                    };
                    let filter = crate::vivid::trace::TraceFilter {
                        session_id: params.session_id,
                        context_id: params.context_id,
                        surface_id: params.surface_id,
                        track_id: params.track_id,
                        category: params.category,
                        recovery_only: params.recovery_only,
                    };
                    let selection = if let Some(sequence) = params.after {
                        crate::vivid::trace::TraceSelection::After { sequence }
                    } else if params.tail {
                        crate::vivid::trace::TraceSelection::Tail
                    } else if let Some(sequence) = params.before {
                        crate::vivid::trace::TraceSelection::Before { sequence }
                    } else if let Some(around) = params.around {
                        crate::vivid::trace::TraceSelection::Around {
                            sequence: around.sequence,
                            preceding: around.preceding,
                            following: around.following,
                        }
                    } else {
                        crate::vivid::trace::TraceSelection::FromOldest
                    };
                    let batch = self.windows[&target].automation_vivid_trace(
                        selection,
                        params.limit,
                        filter,
                    );
                    let has_events =
                        batch["events"].as_array().is_some_and(|events| !events.is_empty());
                    if !params.follow || has_events || batch.get("gap").is_some() {
                        Ok(batch)
                    } else {
                        let after_sequence = batch["current_sequence"].as_u64().unwrap_or(0);
                        self.register_wait_for_target(
                            target,
                            params.timeout,
                            WaitKind::VividTrace { after_sequence, limit: params.limit, filter },
                            &request,
                        );
                        return;
                    }
                }
            },
            "get_grid" => {
                let params: IpcGetGrid = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.resolve_ipc_target(params.target.window_id).and_then(|target| {
                    self.windows[&target].automation_grid(
                        params.start_line,
                        params.row_count,
                        params.since_screen,
                    )
                })
            },
            "transcript" => {
                let params: IpcTranscript = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if params.max_bytes == 0
                    || params.max_bytes as usize > crate::automation::TRANSCRIPT_CAPACITY
                {
                    Err(IpcError::new("invalid_params", "max_bytes must be 1 through 1048576"))
                } else {
                    self.resolve_ipc_target(params.target.window_id).and_then(|target| {
                        self.windows[&target]
                            .automation
                            .transcript
                            .lock()
                            .unwrap()
                            .snapshot(params.after_offset, params.max_bytes as usize)
                            .map(|snapshot| snapshot.json())
                    })
                }
            },
            "subscribe" => {
                let params: IpcSubscribe = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let target = if params.all {
                    None
                } else {
                    match self.resolve_ipc_target(params.window_id) {
                        Ok(target) => Some(self.windows[&target].ipc_window_id()),
                        Err(error) => {
                            request.connection.error(request.id, error);
                            return;
                        },
                    }
                };
                let current_sequences = serde_json::Value::Array(
                    self.windows
                        .values()
                        .map(|window| {
                            serde_json::json!({
                                "window_id": window.ipc_window_id(),
                                "screen_sequence": window.automation.screen_sequence,
                                "frame_sequence": window.automation.frame_sequence,
                                "output_offset": window
                                    .automation
                                    .transcript
                                    .lock()
                                    .unwrap()
                                    .end_offset(),
                            })
                        })
                        .collect(),
                );
                let kinds = params.events.into_iter().collect();
                match self.automation.subscribe(
                    request.connection.clone(),
                    request.id,
                    SubscriptionRequest {
                        target,
                        all_windows: params.all,
                        kinds,
                        since_event: params.since_event,
                        current_sequences,
                    },
                ) {
                    Ok(_) => (),
                    Err(error) => request.connection.error(request.id, error),
                }
                return;
            },
            "wait_text" => {
                let params: IpcWaitText = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if params.text.len() > 8192 {
                    Err(IpcError::new("limit_exceeded", "wait pattern exceeds 8 KiB"))
                } else if params.line.is_some() && params.rect.is_some() {
                    Err(IpcError::new(
                        "invalid_params",
                        "wait text accepts at most one of --line and --rect",
                    ))
                } else if params.regex {
                    match compile_regex(&params.text) {
                        Ok(()) => {
                            self.register_wait(
                                params.common.target.window_id,
                                params.common.timeout,
                                WaitKind::Text {
                                    pattern: params.text,
                                    regex: true,
                                    after_screen: params.after_screen,
                                    scope: text_scope(params.line, params.rect),
                                },
                                &request,
                            );
                            return;
                        },
                        Err(error) => Err(error),
                    }
                } else {
                    self.register_wait(
                        params.common.target.window_id,
                        params.common.timeout,
                        WaitKind::Text {
                            pattern: params.text,
                            regex: false,
                            after_screen: params.after_screen,
                            scope: text_scope(params.line, params.rect),
                        },
                        &request,
                    );
                    return;
                }
            },
            "wait_output" => {
                let params: IpcWaitOutput = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let pattern = if params.base64 {
                    use base64::Engine;
                    match base64::engine::general_purpose::STANDARD.decode(&params.pattern) {
                        Ok(pattern) => pattern,
                        Err(error) => {
                            request.connection.error(
                                request.id,
                                IpcError::new(
                                    "invalid_params",
                                    format!("invalid base64 output pattern: {error}"),
                                ),
                            );
                            return;
                        },
                    }
                } else {
                    params.pattern.into_bytes()
                };
                let regex_validation = params
                    .regex
                    .then(|| {
                        std::str::from_utf8(&pattern)
                            .map_err(|error| IpcError::new("regex_invalid", error.to_string()))
                            .and_then(compile_regex)
                    })
                    .transpose();
                if pattern.len() > 8192 {
                    Err(IpcError::new("limit_exceeded", "wait pattern exceeds 8 KiB"))
                } else if let Err(error) = regex_validation {
                    Err(error)
                } else {
                    let target = match self.resolve_ipc_target(params.common.target.window_id) {
                        Ok(target) => target,
                        Err(error) => {
                            request.connection.error(request.id, error);
                            return;
                        },
                    };
                    let transcript = self.windows[&target].automation.transcript.lock().unwrap();
                    let start_offset =
                        params.after_offset.unwrap_or_else(|| transcript.end_offset());
                    if let Err(error) = transcript.range(start_offset, 0) {
                        request.connection.error(request.id, error);
                        return;
                    }
                    drop(transcript);
                    self.register_wait_for_target(
                        target,
                        params.common.timeout,
                        WaitKind::Output { pattern, regex: params.regex, start_offset },
                        &request,
                    );
                    return;
                }
            },
            "wait_screen_change" => {
                let params: IpcWaitSequence = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let target = match self.resolve_ipc_target(params.common.target.window_id) {
                    Ok(target) => target,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let after =
                    params.after_screen.unwrap_or(self.windows[&target].automation.screen_sequence);
                self.register_wait_for_target(
                    target,
                    params.common.timeout,
                    WaitKind::ScreenChange { after },
                    &request,
                );
                return;
            },
            "wait_screen_stable" => {
                let params: IpcWaitStable = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                if params.quiet == 0 || params.quiet > 86_400_000 {
                    Err(IpcError::new(
                        "invalid_params",
                        "quiet duration must be 1 ms through 24 hours",
                    ))
                } else {
                    self.register_wait(
                        params.common.target.window_id,
                        params.common.timeout,
                        WaitKind::ScreenStable {
                            quiet: Duration::from_millis(params.quiet),
                            after_screen: params.after_screen,
                        },
                        &request,
                    );
                    return;
                }
            },
            "wait_frame" => {
                let params: IpcWaitFrame = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let target = match self.resolve_ipc_target(params.common.target.window_id) {
                    Ok(target) => target,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let after =
                    params.after_frame.unwrap_or(self.windows[&target].automation.frame_sequence);
                self.register_wait_for_target(
                    target,
                    params.common.timeout,
                    WaitKind::Frame { after },
                    &request,
                );
                return;
            },
            "wait_exit" => {
                let params: IpcWaitCommon = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.register_exit_wait(params.target.window_id, params.timeout, &request);
                return;
            },
            "wait_prompt" => {
                let params: IpcWaitCommon = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                self.register_wait(
                    params.target.window_id,
                    params.timeout,
                    WaitKind::Prompt,
                    &request,
                );
                return;
            },
            "wait_command_finish" => {
                let params: IpcWaitCommon = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let target = match self.resolve_ipc_target(params.target.window_id) {
                    Ok(target) => target,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                // Only a finish after this registration counts: a command that already
                // finished must never resolve a wait that started after it.
                let after_count = self.windows[&target].automation.shell.finished_count;
                self.register_wait_for_target(
                    target,
                    params.timeout,
                    WaitKind::CommandFinish { after_count, started: Instant::now() },
                    &request,
                );
                return;
            },
            "wait_vivid_track" => {
                #[derive(serde::Deserialize)]
                struct Params {
                    window_id: Option<u64>,
                    session_id: u64,
                    context_id: u64,
                    surface_id: u64,
                    track_id: u64,
                    channel_generation: u64,
                    condition: u64,
                    value: Option<u64>,
                    timeout: u64,
                }
                let params: Params = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                let value_is_valid = match params.condition {
                    1..=4 => params.value.is_some(),
                    5..=9 => params.value.is_none(),
                    _ => false,
                };
                if params.channel_generation == 0 || params.timeout == 0 || !value_is_valid {
                    Err(IpcError::new(
                        "invalid_params",
                        "invalid Vivid track wait identity, generation, condition, value, or timeout",
                    ))
                } else {
                    self.register_wait(
                        params.window_id,
                        params.timeout,
                        WaitKind::VividTrack {
                            session_id: params.session_id,
                            context_id: params.context_id,
                            surface_id: params.surface_id,
                            track_id: params.track_id,
                            channel_generation: params.channel_generation,
                            condition: params.condition,
                            value: params.value,
                        },
                        &request,
                    );
                    return;
                }
            },
            "focus" => {
                let params: IpcTarget = match decode_ipc_params(&request) {
                    Ok(params) => params,
                    Err(error) => {
                        request.connection.error(request.id, error);
                        return;
                    },
                };
                match self.resolve_ipc_target(params.window_id) {
                    Ok(target) => {
                        if self.windows[&target]
                            .automation
                            .waiters
                            .iter()
                            .any(|waiter| matches!(waiter.kind, WaitKind::Focus { .. }))
                        {
                            Err(IpcError::new(
                                "limit_exceeded",
                                "a focus request is already pending for this window",
                            ))
                        } else {
                            let after_focus = self.windows[&target].automation.focus_confirmation;
                            self.windows[&target].request_automation_focus();
                            self.register_wait_for_target(
                                target,
                                2_000,
                                WaitKind::Focus { after_focus },
                                &request,
                            );
                            return;
                        }
                    },
                    Err(error) => Err(error),
                }
            },
            _ => Err(IpcError::new(
                "unsupported",
                format!("unsupported IPC method {:?}", request.method),
            )),
        };

        match result {
            Ok(result) => request.connection.reply(request.id, result),
            Err(error) => request.connection.error(request.id, error),
        }
    }

    #[cfg(any(unix, windows))]
    fn queue_gesture_input(
        &mut self,
        target: WindowId,
        bytes: Vec<u8>,
        path: &crate::cli::IpcMousePath,
        request: &IpcRequest,
    ) {
        let written_bytes = bytes.len();
        let before_frame = self.windows[&target].automation.frame_sequence;
        let token = (!bytes.is_empty()).then(|| self.automation.next_write_token());
        if let Some(token) = token
            && let Err(error) = self.windows[&target].write_to_pty_with_completion(bytes, token)
        {
            request.connection.error(
                request.id,
                IpcError::new("pty_closed", format!("failed to queue mouse gesture: {error}")),
            );
            return;
        }
        self.windows.get_mut(&target).unwrap().automation.waiters.push(Waiter {
            connection: request.connection.clone(),
            request_id: request.id,
            deadline: Instant::now() + Duration::from_millis(path.timeout),
            kind: WaitKind::Gesture {
                after_frame: Some(before_frame),
                pty_token: token,
                pty_complete: token.is_none(),
                written_bytes,
                points: path.points.len(),
                duration_ms: 0,
            },
        });
        self.evaluate_waiters(target);
        self.schedule_automation_timer(target);
    }

    #[cfg(any(unix, windows))]
    fn start_paced_gesture(
        &mut self,
        event_loop: LoopHandle<'_>,
        target: WindowId,
        path: crate::cli::IpcMousePath,
        request: IpcRequest,
    ) {
        if !(2..=1000).contains(&path.points.len())
            || path.points.iter().any(|point| !point.x.is_finite() || !point.y.is_finite())
            || path.duration.is_none_or(|duration| !(1..=30_000).contains(&duration))
            || (path.wait_frame && !(1..=86_400_000).contains(&path.timeout))
        {
            request
                .connection
                .error(request.id, IpcError::new("invalid_params", "invalid paced mouse gesture"));
            return;
        }
        if self.paced_gestures.contains_key(&target) {
            request.connection.error(
                request.id,
                IpcError::new("limit_exceeded", "a paced mouse gesture is already active"),
            );
            return;
        }
        let duration = path.duration.expect("paced gesture has a duration");
        let intervals = path.points.len() as f64;
        let interval = Duration::from_secs_f64(duration as f64 / 1_000.0 / intervals);
        let before_frame = self.windows[&target].automation.frame_sequence;
        // The pacing itself plus whatever the caller is prepared to wait for afterwards.
        let wait_ms = if path.wait_frame { path.timeout } else { 5_000 };
        let deadline =
            Instant::now() + Duration::from_millis(duration) + Duration::from_millis(wait_ms);
        self.paced_gestures.insert(
            target,
            PacedGesture {
                path,
                connection: request.connection,
                request_id: request.id,
                next_action: 0,
                interval,
                next_due: Instant::now(),
                deadline,
                before_frame,
                written_bytes: 0,
            },
        );
        self.advance_paced_gesture(event_loop, target);
        self.schedule_automation_timer(target);
    }

    #[cfg(any(unix, windows))]
    fn advance_paced_gesture(&mut self, event_loop: LoopHandle<'_>, target: WindowId) {
        let Some(mut gesture) = self.paced_gestures.remove(&target) else {
            return;
        };
        if Instant::now() >= gesture.deadline {
            self.release_paced_gesture(event_loop, target, &gesture);
            gesture.connection.error(
                gesture.request_id,
                IpcError::new("timeout", "paced mouse gesture did not complete in time"),
            );
            return;
        }
        if Instant::now() < gesture.next_due {
            // Not due yet. `schedule_automation_timer` owns the timer for this window and accounts
            // for `next_due`, so scheduling one here too would leave two entries on one TimerId,
            // of which `unschedule` only ever removes the first.
            self.paced_gestures.insert(target, gesture);
            return;
        }
        let Some(window_id) = self.windows.get(&target).map(WindowContext::ipc_window_id) else {
            gesture.connection.error(
                gesture.request_id,
                IpcError::new("window_not_found", "paced gesture target closed"),
            );
            return;
        };
        let mouse = paced_mouse_action(&gesture, window_id);
        let bytes = match gesture.path.route {
            crate::cli::IpcInputRoute::Application => {
                self.windows[&target].application_mouse(&mouse)
            },
            crate::cli::IpcInputRoute::Ui => self.windows.get_mut(&target).unwrap().ui_mouse(
                &mouse,
                #[cfg(target_os = "macos")]
                event_loop.winit(),
                &self.proxy,
                &mut self.clipboard,
                &mut self.scheduler,
            ),
        };
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(error) => {
                self.release_paced_gesture(event_loop, target, &gesture);
                gesture.connection.error(gesture.request_id, error);
                return;
            },
        };
        gesture.written_bytes = gesture.written_bytes.saturating_add(bytes.len());
        let final_action = gesture.next_action == gesture.path.points.len();
        if final_action {
            self.finish_paced_gesture(target, gesture, bytes);
            return;
        }
        if let Err(error) = self.windows[&target].write_automation_bytes(bytes) {
            self.release_paced_gesture(event_loop, target, &gesture);
            gesture.connection.error(
                gesture.request_id,
                IpcError::new("pty_closed", format!("failed to queue paced mouse input: {error}")),
            );
            return;
        }
        gesture.next_action = gesture.next_action.saturating_add(1);
        gesture.next_due += gesture.interval;
        self.paced_gestures.insert(target, gesture);
    }

    #[cfg(any(unix, windows))]
    fn finish_paced_gesture(&mut self, target: WindowId, gesture: PacedGesture, bytes: Vec<u8>) {
        let token = (!bytes.is_empty()).then(|| self.automation.next_write_token());
        let pty_complete = token.is_none();
        if let Some(token) = token
            && let Err(error) = self.windows[&target].write_to_pty_with_completion(bytes, token)
        {
            gesture.connection.error(
                gesture.request_id,
                IpcError::new("pty_closed", format!("failed to finish paced gesture: {error}")),
            );
            return;
        }
        let after_frame = gesture.path.wait_frame.then_some(gesture.before_frame);
        let timeout = if gesture.path.wait_frame { gesture.path.timeout } else { 5_000 };
        self.windows.get_mut(&target).unwrap().automation.waiters.push(Waiter {
            connection: gesture.connection,
            request_id: gesture.request_id,
            deadline: Instant::now() + Duration::from_millis(timeout),
            kind: WaitKind::Gesture {
                after_frame,
                pty_token: token,
                pty_complete,
                written_bytes: gesture.written_bytes,
                points: gesture.path.points.len(),
                duration_ms: gesture.path.duration.unwrap_or_default(),
            },
        });
        self.evaluate_waiters(target);
        self.schedule_automation_timer(target);
    }

    #[cfg(any(unix, windows))]
    fn release_paced_gesture(
        &mut self,
        event_loop: LoopHandle<'_>,
        target: WindowId,
        gesture: &PacedGesture,
    ) {
        #[cfg(not(target_os = "macos"))]
        let _ = event_loop;
        if gesture.next_action == 0 || !self.windows.contains_key(&target) {
            return;
        }
        let release = PacedGesture {
            path: gesture.path.clone(),
            connection: gesture.connection.clone(),
            request_id: gesture.request_id,
            next_action: gesture.path.points.len(),
            interval: gesture.interval,
            next_due: Instant::now(),
            deadline: gesture.deadline,
            before_frame: gesture.before_frame,
            written_bytes: gesture.written_bytes,
        };
        let mouse = paced_mouse_action(&release, self.windows[&target].ipc_window_id());
        let bytes = match release.path.route {
            crate::cli::IpcInputRoute::Application => {
                self.windows[&target].application_mouse(&mouse)
            },
            crate::cli::IpcInputRoute::Ui => self.windows.get_mut(&target).unwrap().ui_mouse(
                &mouse,
                #[cfg(target_os = "macos")]
                event_loop.winit(),
                &self.proxy,
                &mut self.clipboard,
                &mut self.scheduler,
            ),
        };
        if let Ok(bytes) = bytes {
            let _ = self.windows[&target].write_automation_bytes(bytes);
        }
    }

    #[cfg(any(unix, windows))]
    fn queue_ipc_input(&mut self, requested: Option<u64>, bytes: Vec<u8>, request: &IpcRequest) {
        if bytes.len() > MAX_INPUT_BYTES + 16 {
            request
                .connection
                .error(request.id, IpcError::new("limit_exceeded", "terminal input exceeds 1 MiB"));
            return;
        }
        if bytes.is_empty() {
            request.connection.reply(request.id, serde_json::json!({"written_bytes": 0}));
            return;
        }
        let target = match self.resolve_ipc_target(requested) {
            Ok(target) => target,
            Err(error) => {
                request.connection.error(request.id, error);
                return;
            },
        };
        let token = self.automation.next_write_token();
        let window = self.windows.get_mut(&target).unwrap();
        if window.client_health() != crate::ClientHealth::Healthy {
            request.connection.error(
                request.id,
                IpcError::new("client_fault", "terminal client is quarantined or recovering"),
            );
            return;
        }
        let length = bytes.len();
        if let Err(error) = window.write_to_pty_with_completion(bytes, token) {
            warn!("failed to queue IPC terminal input: {error}");
            request
                .connection
                .error(request.id, IpcError::new("pty_closed", "failed to queue terminal input"));
            return;
        }
        window.automation.pending_writes.push(PendingWrite {
            token,
            bytes: length,
            connection: request.connection.clone(),
            request_id: request.id,
            deadline: Instant::now() + Duration::from_secs(5),
        });
        self.schedule_automation_timer(target);
    }

    #[cfg(any(unix, windows))]
    fn handle_ipc_disconnect(&mut self, event_loop: LoopHandle<'_>, connection_id: u64) {
        let targets = self
            .paced_gestures
            .iter()
            .filter_map(|(target, gesture)| {
                (gesture.connection.id() == connection_id).then_some(*target)
            })
            .collect::<Vec<_>>();
        for target in targets {
            if let Some(gesture) = self.paced_gestures.remove(&target) {
                self.release_paced_gesture(event_loop, target, &gesture);
            }
        }
        self.automation.disconnect(connection_id);
        self.ipc_connections.remove(&connection_id);
        if self.cli_options.ephemeral
            && self.ephemeral_client_seen
            && self.ipc_connections.is_empty()
        {
            self.ephemeral_quiescent_since.get_or_insert(Instant::now());
        }
        for window in self.windows.values_mut() {
            if window.cancel_automation_connection(connection_id) {
                self.scheduler.unschedule(TimerId::new(Topic::ScreenshotReadback, window.id()));
            }
        }
        let window_ids: Vec<_> = self.windows.keys().copied().collect();
        for window_id in window_ids {
            self.schedule_automation_timer(window_id);
        }
    }

    #[cfg(any(unix, windows))]
    fn register_wait(
        &mut self,
        requested: Option<u64>,
        timeout_ms: u64,
        kind: WaitKind,
        request: &IpcRequest,
    ) {
        match self.resolve_ipc_target(requested) {
            Ok(target) => self.register_wait_for_target(target, timeout_ms, kind, request),
            Err(error) => request.connection.error(request.id, error),
        }
    }

    #[cfg(any(unix, windows))]
    fn register_wait_for_target(
        &mut self,
        target: WindowId,
        timeout_ms: u64,
        kind: WaitKind,
        request: &IpcRequest,
    ) {
        if !(1..=MAX_IPC_WAIT_TIMEOUT_MS).contains(&timeout_ms) {
            request.connection.error(
                request.id,
                IpcError::new("invalid_params", "timeout must be 1 ms through 24 hours"),
            );
            return;
        }
        self.windows.get_mut(&target).unwrap().automation.waiters.push(Waiter {
            connection: request.connection.clone(),
            request_id: request.id,
            deadline: Instant::now() + Duration::from_millis(timeout_ms),
            kind,
        });
        self.evaluate_waiters(target);
        self.schedule_automation_timer(target);
    }

    /// Register an exit wait, completing immediately when the window already exited.
    ///
    /// A child that exits just before `wait exit` arrives leaves no window behind to
    /// wait on: Unix delivers PTY EOF within milliseconds of the reaping, so teardown
    /// usually wins the race against a wait issued from a separate client connection.
    /// Answering from the recorded exit keeps that wait truthful. A window that never
    /// ran still fails resolution, and an ambiguous unqualified wait still must name
    /// its window.
    #[cfg(any(unix, windows))]
    fn register_exit_wait(
        &mut self,
        requested: Option<u64>,
        timeout_ms: u64,
        request: &IpcRequest,
    ) {
        if !(1..=MAX_IPC_WAIT_TIMEOUT_MS).contains(&timeout_ms) {
            request.connection.error(
                request.id,
                IpcError::new("invalid_params", "timeout must be 1 ms through 24 hours"),
            );
            return;
        }
        if self.resolve_ipc_target(requested).is_err() {
            self.prune_exit_records();
            let exited = match requested {
                Some(window_id) => {
                    self.exit_records.iter().find(|record| record.window_id == window_id)
                },
                // Without a named window there is nothing left to wait on only when no
                // window remains at all: resolution already failed, so any live window
                // means the request was ambiguous rather than already satisfied.
                None if self.windows.is_empty() => self.exit_records.back(),
                None => None,
            };
            if let Some(record) = exited {
                request.connection.reply(request.id, exit_wait_reply(record.status));
                return;
            }
        }
        self.register_wait(requested, timeout_ms, WaitKind::Exit, request);
    }

    /// Remember a window's exit for `wait exit` calls that arrive after teardown.
    ///
    /// Only exits with a known status are recorded: a window removed before its child
    /// reported (a forced close racing the reaper) keeps the previous
    /// `window_not_found` rather than answering with a status that was never observed.
    #[cfg(any(unix, windows))]
    fn record_window_exit(&mut self, window_id: u64, status: std::process::ExitStatus) {
        self.prune_exit_records();
        // A reclaimed numeric ID starts a new generation: the fresh exit supersedes any
        // record the previous generation left behind.
        self.exit_records.retain(|record| record.window_id != window_id);
        self.exit_records.push_back(WindowExitRecord {
            window_id,
            status,
            exited_at: Instant::now(),
        });
        while self.exit_records.len() > MAX_EXIT_RECORDS {
            self.exit_records.pop_front();
        }
    }

    /// Drop exit records older than [`EXIT_RECORD_TTL`].
    #[cfg(any(unix, windows))]
    fn prune_exit_records(&mut self) {
        let now = Instant::now();
        while self
            .exit_records
            .front()
            .is_some_and(|record| now.duration_since(record.exited_at) > EXIT_RECORD_TTL)
        {
            self.exit_records.pop_front();
        }
    }

    /// Forget a previous generation's exit when its numeric ID is claimed again.
    ///
    /// A late `wait exit` must answer for the window that just exited, never for an
    /// earlier window that happened to carry the same claimed ID.
    #[cfg(any(unix, windows))]
    fn invalidate_exit_record(&mut self, window_id: u64) {
        self.exit_records.retain(|record| record.window_id != window_id);
    }

    #[cfg(any(unix, windows))]
    fn automation_tick(&mut self, event_loop: LoopHandle<'_>, window_id: WindowId) {
        self.advance_paced_gesture(event_loop, window_id);
        let Some(window) = self.windows.get_mut(&window_id) else {
            return;
        };
        let now = Instant::now();
        let mut index = 0;
        while index < window.automation.pending_writes.len() {
            if window.automation.pending_writes[index].deadline <= now {
                let pending = window.automation.pending_writes.swap_remove(index);
                pending.connection.error(
                    pending.request_id,
                    IpcError::new("timeout", "PTY write did not complete within five seconds"),
                );
            } else {
                index += 1;
            }
        }
        let _ = window;
        self.evaluate_waiters(window_id);
        self.schedule_automation_timer(window_id);
    }

    /// Keep exactly one timer at the nearest automation deadline for this window.
    #[cfg(any(unix, windows))]
    fn schedule_automation_timer(&mut self, window_id: WindowId) {
        let timer_id = TimerId::new(Topic::Automation, window_id);
        self.scheduler.unschedule(timer_id);
        // A paced gesture drives itself off this same timer, so it has to be part of the deadline.
        // It is not held in `waiters` until it finishes, and this function runs on essentially
        // every window and PTY event; leaving it out meant any unrelated terminal output cancelled
        // the gesture's next tick and stranded the request with nothing left to expire it.
        let gesture_due = self
            .paced_gestures
            .get(&window_id)
            .map(|gesture| gesture.next_due.min(gesture.deadline));
        let Some(window) = self.windows.get(&window_id) else {
            return;
        };
        let mut deadline = window
            .automation
            .pending_writes
            .iter()
            .map(|pending| pending.deadline)
            .chain(window.automation.waiters.iter().map(|waiter| waiter.deadline))
            .chain(window.automation.act.deadline())
            .chain(gesture_due)
            .min();
        for waiter in &window.automation.waiters {
            if let WaitKind::ScreenStable { quiet, after_screen } = &waiter.kind {
                let eligible =
                    after_screen.is_none_or(|after| window.automation.screen_sequence > after);
                if eligible {
                    let stable = window.automation.last_screen_change + *quiet;
                    deadline = Some(deadline.map_or(stable, |current| current.min(stable)));
                }
            }
        }
        let Some(deadline) = deadline else {
            return;
        };
        self.scheduler.schedule(
            Event::new(EventType::AutomationTick, window_id),
            deadline.saturating_duration_since(Instant::now()),
            false,
            timer_id,
        );
    }

    /// Apply focus/resize confirmations after batched winit events have updated window state.
    #[cfg(any(unix, windows))]
    fn apply_automation_confirmations(&mut self, window_id: WindowId) {
        let Some(window) = self.windows.get_mut(&window_id) else {
            return;
        };
        window.automation.focus_confirmation = window
            .automation
            .focus_confirmation
            .saturating_add(std::mem::take(&mut window.automation.pending_focus_confirmations));
        let resize_confirmations =
            std::mem::take(&mut window.automation.pending_resize_confirmations);
        window.automation.resize_confirmation =
            window.automation.resize_confirmation.saturating_add(resize_confirmations);
        if resize_confirmations == 0 {
            return;
        }

        let pending = window.automation.waiters.iter().find_map(|waiter| {
            if let WaitKind::Resize {
                columns,
                rows,
                width,
                height,
                after_resize,
                pty_token: None,
                ..
            } = &waiter.kind
                && window.automation.resize_confirmation > *after_resize
                && window.automation_size_matches(*columns, *rows, *width, *height)
            {
                Some(waiter.request_id)
            } else {
                None
            }
        });
        let Some(request_id) = pending else {
            return;
        };
        let token = self.automation.next_write_token();
        match window.write_pty_resize_with_completion(token) {
            Ok(()) => {
                if let Some(waiter) = window
                    .automation
                    .waiters
                    .iter_mut()
                    .find(|waiter| waiter.request_id == request_id)
                    && let WaitKind::Resize { pty_token, .. } = &mut waiter.kind
                {
                    *pty_token = Some(token);
                }
            },
            Err(_) => {
                if let Some(index) = window
                    .automation
                    .waiters
                    .iter()
                    .position(|waiter| waiter.request_id == request_id)
                {
                    let waiter = window.automation.waiters.swap_remove(index);
                    waiter.connection.error(
                        waiter.request_id,
                        IpcError::new("pty_closed", "failed to apply terminal resize"),
                    );
                }
            },
        }
    }

    #[cfg(any(unix, windows))]
    fn evaluate_waiters(&mut self, window_id: WindowId) {
        self.evaluate_guarded_act(window_id);
        let Some(window) = self.windows.get_mut(&window_id) else {
            return;
        };
        let waiters = std::mem::take(&mut window.automation.waiters);
        if waiters.is_empty() {
            return;
        }
        let now = Instant::now();

        // Only `WaitKind::Text` reads the screen, and reading it locks the terminal against the
        // PTY reader. Snapshot on first use, then share it so every text waiter in this pass
        // matches against the same frame.
        let mut visible_text: Option<String> = None;
        let screen_sequence = window.automation.screen_sequence;
        let frame_sequence = window.automation.frame_sequence;
        let last_screen_change = window.automation.last_screen_change;
        let exit_status = window.automation.exit_status;

        for waiter in waiters {
            if !waiter.connection.is_alive() {
                continue;
            }
            if waiter.deadline <= now {
                let error = match &waiter.kind {
                    WaitKind::Resize { columns, rows, width, height, .. } => {
                        let size = window.display.size_info;
                        let pixels = window.display.window.inner_size();
                        IpcError::new(
                            "resize_mismatch",
                            "window did not reach the requested size within five seconds",
                        )
                        .with_data(serde_json::json!({
                            "requested": {
                                "columns": columns,
                                "rows": rows,
                                "width": width,
                                "height": height,
                            },
                            "actual": {
                                "columns": size.columns(),
                                "rows": size.screen_lines(),
                                "width": pixels.width,
                                "height": pixels.height,
                            },
                        }))
                    },
                    WaitKind::Focus { .. } => IpcError::new(
                        "focus_denied",
                        "window system did not confirm focus within two seconds",
                    )
                    .with_data(serde_json::json!({
                        "reason": "operating_system_activation_not_confirmed",
                        "timeout_ms": 2_000,
                        "background_input_available": true,
                    })),
                    WaitKind::Prompt => IpcError::new(
                        "timeout",
                        "no shell prompt observed; the shell must emit OSC 133 integration markers",
                    ),
                    WaitKind::CommandFinish { .. } => IpcError::new(
                        "timeout",
                        "no command finished; type a command first in a shell emitting OSC 133 \
                         markers",
                    ),
                    _ => IpcError::new("timeout", "IPC wait timed out"),
                };
                waiter.connection.error(waiter.request_id, error);
                continue;
            }

            let result = match &waiter.kind {
                WaitKind::Text { pattern, regex, after_screen, scope } => {
                    let eligible = after_screen.is_none_or(|after| screen_sequence > after);
                    if eligible {
                        // The full-viewport snapshot is shared across text waiters in one pass;
                        // a scoped wait reads only its own rectangle instead.
                        let haystack;
                        let haystack = match scope {
                            TextScope::Full => {
                                visible_text.get_or_insert_with(|| window.text(None)).as_bytes()
                            },
                            scoped => {
                                haystack = window.scoped_text(*scoped);
                                haystack.as_bytes()
                            },
                        };
                        pattern_find(haystack, pattern.as_bytes(), *regex).map(|_| {
                            Ok(serde_json::json!({
                                "matched": true,
                                "screen_sequence": screen_sequence,
                            }))
                        })
                    } else {
                        None
                    }
                },
                WaitKind::Prompt => window.automation.shell.at_prompt().then(|| {
                    Ok(serde_json::json!({
                        "ready": true,
                        "generation": window.automation.shell.command_generation,
                    }))
                }),
                WaitKind::CommandFinish { after_count, started } => {
                    let shell = &window.automation.shell;
                    (shell.finished_count > *after_count).then(|| {
                        Ok(serde_json::json!({
                            "status": "completed",
                            "exit_code": shell.last_exit_code,
                            "elapsed_ms": started.elapsed().as_millis(),
                            "generation": shell.command_generation,
                        }))
                    })
                },
                WaitKind::Output { pattern, regex, start_offset } => {
                    let transcript = window.automation.transcript.lock().unwrap();
                    match transcript.range(*start_offset, crate::automation::TRANSCRIPT_CAPACITY) {
                        Ok(bytes) => pattern_find(&bytes, pattern, *regex).map(|(start, end)| {
                            Ok(serde_json::json!({
                                "matched": true,
                                "start_offset": start_offset.saturating_add(start as u64),
                                "end_offset": start_offset.saturating_add(end as u64),
                                "output_offset": transcript.end_offset(),
                            }))
                        }),
                        Err(error) => Some(Err(error)),
                    }
                },
                WaitKind::ScreenChange { after } => (screen_sequence > *after)
                    .then(|| Ok(serde_json::json!({"screen_sequence": screen_sequence}))),
                WaitKind::ScreenStable { quiet, after_screen } => {
                    let eligible = after_screen.is_none_or(|after| screen_sequence > after);
                    (eligible && now.duration_since(last_screen_change) >= *quiet).then(|| {
                        Ok(serde_json::json!({
                            "screen_sequence": screen_sequence,
                            "stable_for_ms": now.duration_since(last_screen_change).as_millis(),
                        }))
                    })
                },
                WaitKind::Frame { after } => (frame_sequence > *after)
                    .then(|| Ok(serde_json::json!({"frame_sequence": frame_sequence}))),
                WaitKind::VividTrack {
                    session_id,
                    context_id,
                    surface_id,
                    track_id,
                    channel_generation,
                    condition,
                    value,
                } => match window.automation_vivid_wait(
                    *session_id,
                    *context_id,
                    *surface_id,
                    *track_id,
                    *channel_generation,
                    *condition,
                    *value,
                ) {
                    crate::vivid::scene::TrackWaitEvaluation::Satisfied(satisfied) => {
                        Some(Ok(serde_json::json!({
                            "session_id": session_id,
                            "context_id": context_id,
                            "surface_id": surface_id,
                            "track_id": track_id,
                            "track_revision": satisfied.revision.get(),
                            "channel_generation": satisfied.channel_generation.get(),
                            "condition": condition,
                            "observed_value": satisfied.observed_value,
                        })))
                    },
                    crate::vivid::scene::TrackWaitEvaluation::Pending => None,
                    crate::vivid::scene::TrackWaitEvaluation::Lost => {
                        Some(Err(IpcError::new("track_lost", "Vivid track was lost")))
                    },
                    crate::vivid::scene::TrackWaitEvaluation::NotVisible => {
                        Some(Err(IpcError::new(
                            "not_visible",
                            "Vivid track has no eligible visible surface placement",
                        )))
                    },
                    crate::vivid::scene::TrackWaitEvaluation::NotFound => {
                        Some(Err(IpcError::new("track_not_found", "Vivid track does not exist")))
                    },
                    crate::vivid::scene::TrackWaitEvaluation::StaleGeneration => {
                        Some(Err(IpcError::new(
                            "stale_channel_generation",
                            "Vivid track wait names a stale channel generation",
                        )))
                    },
                },
                WaitKind::VividTrace { after_sequence, limit, filter } => {
                    let batch = window.automation_vivid_trace(
                        crate::vivid::trace::TraceSelection::After { sequence: *after_sequence },
                        *limit,
                        *filter,
                    );
                    batch["events"]
                        .as_array()
                        .is_some_and(|events| !events.is_empty())
                        .then_some(Ok(batch))
                },
                WaitKind::Exit => exit_status.map(|status| Ok(exit_wait_reply(status))),
                WaitKind::Resize {
                    columns,
                    rows,
                    width,
                    height,
                    after_resize,
                    pty_complete,
                    ..
                } => {
                    let size = window.display.size_info;
                    let pixels = window.display.window.inner_size();
                    let grid_matches = columns.is_none_or(|columns| {
                        size.columns() == usize::from(columns)
                            && rows.is_some_and(|rows| size.screen_lines() == usize::from(rows))
                    });
                    (window.automation.resize_confirmation > *after_resize
                        && *pty_complete
                        && grid_matches
                        && pixels.width == *width
                        && pixels.height == *height)
                        .then(|| {
                            Ok(serde_json::json!({
                                "columns": size.columns(),
                                "rows": size.screen_lines(),
                                "width": pixels.width,
                                "height": pixels.height,
                            }))
                        })
                },
                WaitKind::Gesture {
                    after_frame,
                    pty_complete,
                    written_bytes,
                    points,
                    duration_ms,
                    ..
                } => (*pty_complete
                    && after_frame.is_none_or(|after| window.automation.frame_sequence > after))
                .then(|| {
                    Ok(serde_json::json!({
                        "window_id": window.ipc_window_id(),
                        "written_bytes": written_bytes,
                        "points": points,
                        "duration_ms": duration_ms,
                        "pty_write_completed": true,
                        "frame_sequence": after_frame.map(|_| window.automation.frame_sequence),
                        "application_consumption_observed": false,
                    }))
                }),
                WaitKind::Focus { after_focus } => {
                    (window.automation.focus_confirmation > *after_focus && window.is_focused())
                        .then(|| Ok(serde_json::json!({"focused": true})))
                },
                WaitKind::FileDrop { handle } => {
                    use crate::vivid::file_drop::AutomationDropState;
                    use vivid_protocol::file_drop::FileResultCode;
                    let answer = match window.automation_drop_state(*handle) {
                        AutomationDropState::Pending => None,
                        AutomationDropState::Finished(outcome) => {
                            let result = match outcome.result {
                                FileResultCode::Committed => "committed",
                                FileResultCode::AlreadyCommitted => "already_committed",
                                FileResultCode::Rejected => "rejected",
                                FileResultCode::Cancelled => "cancelled",
                                FileResultCode::HashMismatch => "hash_mismatch",
                                FileResultCode::IoError => "io_error",
                                _ => "unknown",
                            };
                            Some(match outcome.result {
                                FileResultCode::Committed | FileResultCode::AlreadyCommitted => {
                                    Ok(serde_json::json!({
                                        "result": result,
                                        "basename": outcome.final_name,
                                        "bytes": outcome.committed_length,
                                        "sha256": outcome.sha256.map(|digest| {
                                            digest.iter().map(|byte| format!("{byte:02x}"))
                                                .collect::<String>()
                                        }),
                                        // Only to this caller, which started the drop; never in
                                        // status, diagnostics, or logs (spec file-drop §8).
                                        "remote_path": outcome.remote_path,
                                    }))
                                },
                                _ => Err(IpcError::new(
                                    "file_drop_failed",
                                    format!("the receiver reported the drop {result}"),
                                )
                                .with_data(serde_json::json!({"result": result}))),
                            })
                        },
                        AutomationDropState::Cancelled => Some(Err(IpcError::new(
                            "file_drop_cancelled",
                            "the drop was cancelled or timed out before the receiver finished",
                        ))),
                        AutomationDropState::Lost => Some(Err(IpcError::new(
                            "file_drop_lost",
                            "the receiver went away before it reported a result",
                        ))),
                    };
                    if answer.is_some() {
                        window.message_buffer.remove_target(FILE_DROP_MESSAGE_TARGET);
                        window.display.pending_update.dirty = true;
                        window.dirty = true;
                        window.display.window.request_redraw();
                    }
                    answer
                },
            };

            match result {
                Some(Ok(result)) => waiter.connection.reply(waiter.request_id, result),
                Some(Err(error)) => waiter.connection.error(waiter.request_id, error),
                None => window.automation.waiters.push(waiter),
            }
        }
    }
}

/// The `wait exit` success payload for a known exit status.
#[cfg(any(unix, windows))]
fn exit_wait_reply(status: std::process::ExitStatus) -> serde_json::Value {
    serde_json::json!({
        "exited": true,
        "code": status.code(),
        "signal": exit_signal(&status),
        "core_dumped": exit_core_dumped(&status),
    })
}

#[cfg(any(unix, windows))]
fn decode_ipc_params<T: DeserializeOwned>(request: &IpcRequest) -> Result<T, IpcError> {
    serde_json::from_value(request.params.clone()).map_err(|error| {
        IpcError::new("invalid_params", format!("invalid {} parameters: {error}", request.method))
    })
}

#[cfg(any(unix, windows))]
fn default_vivid_scene_nodes() -> u64 {
    64
}

#[cfg(any(unix, windows))]
fn default_vivid_trace_limit() -> u16 {
    128
}

fn default_vivid_trace_around_count() -> u16 {
    64
}

#[cfg(any(unix, windows))]
fn compile_regex(pattern: &str) -> Result<(), IpcError> {
    regex_automata::meta::Regex::new(pattern)
        .map(|_| ())
        .map_err(|error| IpcError::new("regex_invalid", error.to_string()))
}

/// Translate `wait text` scope flags into a match scope.
///
/// The dispatcher rejects a request carrying both scopes; the line-first order here is only a
/// deterministic fallback for direct wire callers.
#[cfg(any(unix, windows))]
fn text_scope(line: Option<i32>, rect: Option<crate::cli::IpcTextRect>) -> TextScope {
    if let Some(line) = line {
        return TextScope::Line(line);
    }
    if let Some(rect) = rect {
        return TextScope::Rect {
            col: rect.col,
            row: rect.row,
            width: rect.width,
            height: rect.height,
        };
    }
    TextScope::Full
}

#[cfg(any(unix, windows))]
fn pattern_find(haystack: &[u8], needle: &[u8], regex: bool) -> Option<(usize, usize)> {
    if regex {
        let pattern = std::str::from_utf8(needle).ok()?;
        let regex = regex_automata::meta::Regex::new(pattern).ok()?;
        regex.find(haystack).map(|found| (found.start(), found.end()))
    } else if needle.is_empty() {
        Some((0, 0))
    } else {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|start| (start, start + needle.len()))
    }
}

impl Processor {
    /// Whether this instance keeps serving after its last window closes.
    ///
    /// A daemon has no window to begin with, and a headless session must outlive the shell it was
    /// started to run so a client can open another window into it.
    fn persists_without_windows(&self) -> bool {
        self.cli_options.daemon || self.cli_options.headless
    }

    /// Create the startup window, if this invocation is meant to have one.
    fn on_init(&mut self, event_loop: LoopHandle<'_>) {
        #[cfg(target_os = "macos")]
        if !self.cli_options.accessory && matches!(event_loop, LoopHandle::Winit(_)) {
            macos::menu::install(self.proxy.clone());
        }

        if self.cli_options.daemon {
            return;
        }

        if let Some(window_options) = self.initial_window_options.take()
            && let Err(err) = self.create_initial_window(event_loop, window_options)
        {
            self.initial_window_error = Some(err);
            event_loop.exit();
            return;
        }

        if !self.cli_options.headless {
            self.start_quiet_update_check();
        }

        info!("Initialisation complete");
    }

    /// Replace update I/O for deterministic host tests before starting an update check.
    #[cfg(feature = "test-util")]
    pub fn set_update_service(&mut self, service: update::UpdateService) {
        self.update_service = service;
    }

    /// Start the configured quiet update check for a graphical embedding host.
    pub fn start_quiet_update_check(&mut self) {
        if self.config.updates.enabled && self.config.updates.startup_check {
            self.start_update_check(false, None, Some(UPDATE_STARTUP_DELAY));
        }
    }

    fn start_update_check(
        &mut self,
        manual: bool,
        window: Option<WindowId>,
        delay: Option<Duration>,
    ) {
        if !self.config.updates.enabled
            || self.update_check_in_flight
            || self.update_download_in_flight
        {
            return;
        }

        self.update_check_in_flight = true;
        self.update_check_manual = manual;
        self.update_check_window = window;
        if let Some(delay) = delay.filter(|_| !self.update_service.uses_virtual_io()) {
            let service = self.update_service.clone();
            let sink = self.proxy.clone();
            let cancel = Arc::clone(&self.update_cancel);
            let spawn =
                thread::Builder::new().name("vivido-update-delay".into()).spawn(move || {
                    thread::sleep(delay);
                    if !cancel.load(Ordering::Relaxed) {
                        service.check(sink, manual);
                    }
                });
            if let Err(error) = spawn {
                self.update_check_in_flight = false;
                self.update_check_manual = false;
                self.update_check_window = None;
                if manual {
                    self.show_update_information(
                        window,
                        "Vivido Update",
                        &format!("Could not start the update check: {error}"),
                    );
                }
            }
        } else {
            self.update_service.check(self.proxy.clone(), manual);
        }
    }

    fn handle_update_event(&mut self, event: UpdateEvent, source: Option<WindowId>) {
        match event {
            UpdateEvent::CheckRequested => self.start_update_check(true, source, None),
            UpdateEvent::Available { manifest, version, bytes, notes_url: _, manual } => {
                self.update_check_in_flight = false;
                self.update_check_manual = false;
                let window = self.update_check_window.take().or(source);
                if manifest.version != version || manifest.asset.bytes != bytes {
                    if manual {
                        self.show_update_information(
                            window,
                            "Vivido Update",
                            "The update response was internally inconsistent.",
                        );
                    }
                    return;
                }
                if !manual && update::read_skipped_version().as_ref() == Some(&version) {
                    return;
                }

                if self.update_ready.as_ref().is_some_and(|installer| installer.version != version)
                {
                    self.update_ready = None;
                }
                self.update_manifest = Some(*manifest);
                if manual {
                    self.handle_install_requested(window);
                } else {
                    self.replace_update_message(
                        None,
                        update_available_message(&version, bytes),
                        MessageType::Info,
                    );
                }
            },
            UpdateEvent::UpToDate { current } => {
                let manual = self.update_check_manual;
                let window = self.update_check_window.take().or(source);
                self.update_check_in_flight = false;
                self.update_check_manual = false;
                if manual {
                    self.show_update_information(
                        window,
                        "Vivido Update",
                        &format!("Vivido {current} is up to date."),
                    );
                }
            },
            UpdateEvent::Progress { version, downloaded, total } => {
                self.update_download_in_flight = true;
                let percent = update_progress_percent(downloaded, total);
                self.replace_update_message(
                    self.update_download_window.or(source),
                    format!("Downloading Vivido {version} — {percent}%"),
                    MessageType::Info,
                );
            },
            UpdateEvent::Ready { version, path } => {
                self.update_download_in_flight = false;
                self.update_ready = Some(ReadyInstaller { version, path });
                let window = self.update_download_window.take().or(source);
                self.offer_ready_installer(window);
            },
            UpdateEvent::InstallRequested => self.handle_install_requested(source),
            UpdateEvent::Skip { version } => self.skip_update(version, source),
            UpdateEvent::Failed { message, manual } => {
                let was_downloading = self.update_download_in_flight;
                let window = if was_downloading {
                    self.update_download_window.take()
                } else {
                    self.update_check_window.take()
                }
                .or(source);
                self.update_check_in_flight = false;
                self.update_check_manual = false;
                self.update_download_in_flight = false;
                if was_downloading && let Some(manifest) = self.update_manifest.as_ref() {
                    let text = update_available_message(&manifest.version, manifest.asset.bytes);
                    self.replace_update_message(window, text, MessageType::Info);
                }
                if manual {
                    self.show_update_information(window, "Vivido Update Failed", &message);
                }
            },
        }
    }

    fn handle_install_requested(&mut self, window: Option<WindowId>) {
        if self.update_check_in_flight
            || self.update_download_in_flight
            || window.is_some_and(|id| !self.windows.contains_key(&id))
        {
            return;
        }
        let Some(manifest) = self.update_manifest.clone() else {
            self.show_update_information(
                window,
                "Vivido Update",
                "No available update is ready to download.",
            );
            return;
        };

        if self.update_ready.as_ref().is_some_and(|installer| installer.version == manifest.version)
        {
            self.offer_ready_installer(window);
            return;
        }

        match update::choose_download(&manifest.version) {
            DownloadChoice::Download => {
                self.update_cancel.store(false, Ordering::Relaxed);
                self.update_download_in_flight = true;
                self.update_download_window = window;
                self.update_service.download(
                    self.proxy.clone(),
                    manifest,
                    Arc::clone(&self.update_cancel),
                );
            },
            DownloadChoice::Skip => self.skip_update(manifest.version, window),
            DownloadChoice::Cancel => {},
        }
    }

    fn skip_update(&mut self, version: semver::Version, window: Option<WindowId>) {
        if let Err(error) = update::write_skipped_version(&version) {
            self.show_update_information(
                window,
                "Vivido Update",
                &format!("Could not save the skipped version: {error}"),
            );
            return;
        }

        if self.update_manifest.as_ref().is_some_and(|manifest| manifest.version == version) {
            self.update_manifest = None;
        }
        if self.update_ready.as_ref().is_some_and(|installer| installer.version == version) {
            self.update_ready = None;
        }
        self.remove_update_message();
    }

    fn offer_ready_installer(&mut self, window: Option<WindowId>) {
        // Keep the verified installer available to a later explicit request if its owner closed
        // during the download. Another window does not inherit that owner's confirmation.
        if window.is_some_and(|id| !self.windows.contains_key(&id)) {
            return;
        }
        let Some(installer) = self.update_ready.as_ref() else { return };
        let version = installer.version.clone();
        let path = installer.path.clone();
        if !update::confirm_install(&version) {
            self.replace_update_message(
                window,
                format!("Vivido {version} is downloaded and ready to install."),
                MessageType::Info,
            );
            return;
        }

        match update::launch_installer(&path) {
            Ok(()) => {
                let _ = self.proxy.send_event(Event::new(EventType::Shutdown, None));
            },
            Err(error) => {
                self.replace_update_message(
                    window,
                    format!("Vivido {version} is downloaded and ready to install."),
                    MessageType::Info,
                );
                self.show_update_information(
                    window,
                    "Vivido Update Failed",
                    &format!("Could not open the installer: {error}"),
                );
            },
        }
    }

    fn replace_update_message(&mut self, target: Option<WindowId>, text: String, ty: MessageType) {
        for (id, window) in &mut self.windows {
            if target.is_some_and(|target| target != *id) {
                continue;
            }
            window.message_buffer.remove_target(UPDATE_MESSAGE_TARGET);
            window.message_buffer.remove_target(UPDATE_INFORMATION_MESSAGE_TARGET);
            let mut message = Message::new(text.clone(), ty);
            message.set_target(UPDATE_MESSAGE_TARGET.into());
            window.message_buffer.push(message);
            // Reserve complete text rows before the next redraw paints the banner.
            window.display.pending_update.dirty = true;
            window.dirty = true;
            window.display.window.request_redraw();
        }
    }

    fn remove_update_message(&mut self) {
        for window in self.windows.values_mut() {
            window.message_buffer.remove_target(UPDATE_MESSAGE_TARGET);
            window.display.pending_update.dirty = true;
            window.dirty = true;
            window.display.window.request_redraw();
        }
    }

    fn show_update_information(&mut self, target: Option<WindowId>, title: &str, message: &str) {
        if target.is_some_and(|id| !self.windows.contains_key(&id)) {
            return;
        }
        #[cfg(any(windows, target_os = "macos"))]
        update::information(title, message);

        #[cfg(not(any(windows, target_os = "macos")))]
        for (id, window) in &mut self.windows {
            if target.is_some_and(|target| target != *id) {
                continue;
            }
            window.message_buffer.remove_target(UPDATE_MESSAGE_TARGET);
            window.message_buffer.remove_target(UPDATE_INFORMATION_MESSAGE_TARGET);
            let mut notice = Message::new(format!("{title}: {message}"), MessageType::Info);
            notice.set_target(UPDATE_INFORMATION_MESSAGE_TARGET.into());
            window.message_buffer.push(notice);
            window.display.pending_update.dirty = true;
            window.dirty = true;
            window.display.window.request_redraw();
        }
    }

    /// Claim automation methods for the embedding host.
    ///
    /// A request naming a claimed method is queued instead of dispatched, so a host can answer it
    /// from state Vivido does not have — its own tabs, splits, or panels — and can take over a
    /// built-in method such as `create_window` to place the new window itself. Claimed names are
    /// advertised by the `hello` handshake alongside Vivido's own.
    ///
    /// The host must drain [`Processor::take_host_requests`] and reply to or error on every request
    /// it takes; an unanswered request leaves its automation client waiting until it disconnects.
    #[cfg(any(unix, windows))]
    pub fn claim_ipc_methods(&mut self, methods: &[&str]) {
        self.host_methods = methods.iter().map(|method| (*method).to_owned()).collect();
        self.host_method_capabilities.clear();
    }

    /// Claim host automation methods and advertise their effect classifications.
    #[cfg(any(unix, windows))]
    pub fn claim_ipc_method_capabilities(&mut self, capabilities: &[MethodCapability]) {
        self.host_methods = capabilities.iter().map(|capability| capability.name.clone()).collect();
        self.host_method_capabilities = capabilities.to_vec();
    }

    /// Take the claimed automation requests received so far, oldest first.
    #[cfg(any(unix, windows))]
    pub fn take_host_requests(&mut self) -> Vec<IpcRequest> {
        std::mem::take(&mut self.host_requests)
    }

    /// Take shell actions accumulated since the previous embedding-host turn.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn take_shell_actions(&mut self) -> Vec<crate::shell::ShellActionRequest> {
        self.shell_actions.drain(..).collect()
    }

    /// Route one winit event through Vivido's embedded event processor.
    ///
    /// An in-process host can use this instead of exposing the processor's window map, clipboard,
    /// scheduler, or individual lifecycle handlers.
    pub fn handle_winit_event(&mut self, event_loop: &ActiveEventLoop, event: WinitEvent<Event>) {
        let event_loop = LoopHandle::Winit(event_loop);
        match event {
            WinitEvent::NewEvents(StartCause::Init) => self.on_init(event_loop),
            WinitEvent::WindowEvent { window_id, event } => {
                self.on_window_event(event_loop, window_id, event);
            },
            WinitEvent::UserEvent(event) => self.on_user_event(event_loop, event),
            WinitEvent::AboutToWait => self.on_about_to_wait(event_loop),
            WinitEvent::LoopExiting => self.on_exiting(),
            _ => (),
        }
    }

    /// Create a terminal whose GPU frame is retained for composition by an in-process host.
    ///
    /// # Errors
    ///
    /// Returns an error if the embedded target, renderer, PTY, or protocol service cannot start.
    pub fn create_embedded_window(
        &mut self,
        size: PhysicalSize<u32>,
        scale_factor: f64,
        options: WindowOptions,
    ) -> Result<u64, Box<dyn Error>> {
        self.create_window(LoopHandle::Embedded { size, scale_factor }, options)
    }

    /// The platform window a public window ID refers to.
    ///
    /// A public ID is assigned independently of the windowing system's ID. The two are not
    /// interchangeable: casting one to the other names a window that does not exist, which a host
    /// sees as a pane that was never attached.
    #[cfg(any(unix, windows))]
    pub fn platform_window_id(&self, ipc_window_id: u64) -> Option<WindowId> {
        self.windows
            .iter()
            .find_map(|(id, window)| (window.ipc_window_id() == ipc_window_id).then_some(*id))
    }

    /// Create an embedded window and return the platform window it became.
    ///
    /// Hosts arrange panes by platform window, so returning the public ID here would hand every
    /// caller a value it has to convert — which is where casting it crept in.
    #[cfg(any(unix, windows))]
    /// # Errors
    ///
    /// Returns an error if pane, renderer, PTY, or protocol-service initialization fails.
    pub fn create_embedded_pane(
        &mut self,
        size: PhysicalSize<u32>,
        scale_factor: f64,
        options: WindowOptions,
    ) -> Result<WindowId, Box<dyn Error>> {
        let public = self.create_embedded_window(size, scale_factor, options)?;
        self.platform_window_id(public)
            .ok_or_else(|| String::from("new pane is missing from the window set").into())
    }

    /// Create a window through the event loop and return the platform window it became.
    #[cfg(any(unix, windows))]
    /// # Errors
    ///
    /// Returns an error if the hosted target, pane, renderer, PTY, or protocol service cannot
    /// start.
    pub fn create_hosted_pane(
        &mut self,
        handle: LoopHandle<'_>,
        options: WindowOptions,
    ) -> Result<WindowId, Box<dyn Error>> {
        let public = self.create_window(handle, options)?;
        self.platform_window_id(public)
            .ok_or_else(|| String::from("new pane is missing from the window set").into())
    }

    /// Deliver one host-translated event to an embedded terminal.
    pub fn handle_embedded_window_event(&mut self, window_id: WindowId, event: WindowEvent) {
        self.on_window_event(
            LoopHandle::Embedded { size: PhysicalSize::new(1, 1), scale_factor: 1.0 },
            window_id,
            event,
        );
    }

    /// Installs host text-clipboard services before creating terminal panes.
    ///
    /// Existing copy, paste, selection, and OSC clipboard policies remain authoritative.
    /// Hosted media clipboard access is unavailable until supplied by a separate adapter.
    ///
    /// # Errors
    /// Returns an error if any pane has already been created.
    pub fn set_host_clipboard(
        &mut self,
        host: Box<dyn crate::clipboard::HostClipboard>,
    ) -> Result<(), IpcError> {
        if !self.windows.is_empty() {
            return Err(IpcError::new(
                "invalid_state",
                "host clipboard must be installed before panes",
            ));
        }
        self.clipboard = Clipboard::hosted(host);
        Ok(())
    }

    /// Scrolls the focused terminal viewport by one page for an assistive client.
    ///
    /// Uses native history navigation independently of application key and mouse bindings.
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    pub fn host_scroll_history(&mut self, window_id: WindowId, up: bool) {
        let Some(window) = self.windows.get_mut(&window_id) else { return };
        window.flush_host_input(&self.proxy, &mut self.clipboard, &mut self.scheduler);
        if window.host_text_focused() {
            let scroll = if up { Scroll::PageUp } else { Scroll::PageDown };
            window.handle_event(
                #[cfg(target_os = "macos")]
                None,
                &self.proxy,
                &mut self.clipboard,
                &mut self.scheduler,
                Event::new(EventType::Scroll(scroll), window_id).into(),
            );
            window.flush_host_input(&self.proxy, &mut self.clipboard, &mut self.scheduler);
        }
    }

    /// Routes a host key through terminal bindings and writes encoded application input.
    ///
    /// The host must deliver keys only to its active pane. No native event loop is required.
    ///
    /// # Errors
    /// Returns an error for an unknown pane, invalid key/modifiers, or a closed PTY.
    #[cfg(any(unix, windows))]
    pub fn host_key_input(
        &mut self,
        window_id: WindowId,
        key: &str,
        mods: &[String],
        repeated: bool,
    ) -> Result<(), IpcError> {
        // One Unicode scalar or a short named key, plus the four supported modifiers.
        if key.len() > 128 || mods.len() > 4 || mods.iter().any(|modifier| modifier.len() > 8) {
            return Err(IpcError::new("invalid_params", "host key exceeds input limits"));
        }
        let window = self
            .windows
            .get_mut(&window_id)
            .ok_or_else(|| IpcError::new("window_not_found", "host pane is missing"))?;
        let params = crate::cli::IpcKey {
            key: key.to_owned(),
            mods: mods.to_vec(),
            repeat: 1,
            route: crate::cli::IpcInputRoute::Ui,
            target: crate::cli::IpcTarget { window_id: Some(window.ipc_window_id()) },
            report: false,
        };
        window.flush_host_input(&self.proxy, &mut self.clipboard, &mut self.scheduler);
        let bytes = window.ui_key(
            &params,
            repeated,
            #[cfg(target_os = "macos")]
            None,
            &self.proxy,
            &mut self.clipboard,
            &mut self.scheduler,
        )?;
        if !bytes.is_empty() {
            window
                .write_automation_bytes(bytes)
                .map_err(|_| IpcError::new("pty_closed", "host input could not reach the PTY"))?;
        }
        Ok(())
    }

    /// Routes host-supplied clipboard text through native paste protection and UI state.
    ///
    /// The host must deliver text only to the active pane. Unlike IME commits,
    /// clipboard text retains unsafe-paste confirmation and bracketed-paste policy.
    ///
    /// # Errors
    /// Returns an error for excess text, an unknown pane, or a closed PTY.
    #[cfg(any(unix, windows))]
    pub fn host_clipboard_paste(
        &mut self,
        window_id: WindowId,
        text: &str,
    ) -> Result<(), IpcError> {
        if text.len() > 1024 * 1024 {
            return Err(IpcError::new("invalid_params", "host clipboard paste exceeds 1 MiB"));
        }
        let window = self
            .windows
            .get_mut(&window_id)
            .ok_or_else(|| IpcError::new("window_not_found", "host pane is missing"))?;
        window.flush_host_input(&self.proxy, &mut self.clipboard, &mut self.scheduler);
        let bytes = window.ui_clipboard_paste(
            text,
            #[cfg(target_os = "macos")]
            None,
            &self.proxy,
            &mut self.clipboard,
            &mut self.scheduler,
        );
        if !bytes.is_empty() {
            window
                .write_automation_bytes(bytes)
                .map_err(|_| IpcError::new("pty_closed", "host paste could not reach the PTY"))?;
        }
        Ok(())
    }

    /// Resize an embedded terminal and immediately update its grid and render target.
    pub fn resize_embedded_window(&mut self, window_id: WindowId, size: PhysicalSize<u32>) {
        let Some(window) = self.windows.get_mut(&window_id) else {
            return;
        };
        if !window.display.window.is_embedded() || window.display.window.inner_size() == size {
            return;
        }
        window.display.window.request_inner_size(size);
        self.handle_embedded_window_event(window_id, WindowEvent::Resized(size));
    }

    /// Resize a headless window from an embedding host and reflow its grid and PTY.
    ///
    /// Headed resizes arrive from the compositor as `Resized`; headless windows have no
    /// compositor, so this runs the same automation-geometry handshake the `set_geometry`
    /// IPC path uses and delivers the reflow event directly.
    #[cfg(any(unix, windows))]
    /// # Errors
    ///
    /// Returns an IPC error for an unknown window, invalid dimensions, or unsupported render size.
    pub fn resize_headless_window(
        &mut self,
        handle: LoopHandle<'_>,
        window_id: WindowId,
        size: PhysicalSize<u32>,
    ) -> Result<serde_json::Value, IpcError> {
        let result = self
            .windows
            .get(&window_id)
            .ok_or_else(|| {
                IpcError::new("window_not_found", "pane is missing from the window set")
            })?
            .request_automation_geometry(None, None, Some(size.width), Some(size.height));
        if result.is_ok() && self.windows[&window_id].display.window.is_headless() {
            self.on_window_event(handle, window_id, WindowEvent::Resized(size));
        }
        result
    }

    /// Show or hide an embedded terminal without changing any other window's lifecycle state.
    pub fn set_embedded_window_visible(&mut self, window_id: WindowId, visible: bool) {
        let Some(window) = self.windows.get_mut(&window_id) else {
            return;
        };
        if !window.display.window.is_embedded() {
            return;
        }
        window.set_automation_visible(visible);
        if visible {
            window.display.window.request_redraw();
        }
    }

    /// Update the focus state observed by one embedded terminal.
    pub fn set_embedded_window_focused(&mut self, window_id: WindowId, focused: bool) {
        if self.windows.get(&window_id).is_some_and(|window| window.display.window.is_embedded()) {
            self.handle_embedded_window_event(window_id, WindowEvent::Focused(focused));
        }
    }

    /// Programs still running in these terminals, one per terminal that has one.
    ///
    /// An embedding host checks this before a user-initiated close of a tab, workspace, or its
    /// whole window, and asks with [`crate::shell::confirm_close`] only when it is not empty.
    #[cfg(any(unix, windows))]
    pub fn running_programs(&self, windows: impl IntoIterator<Item = WindowId>) -> Vec<String> {
        windows
            .into_iter()
            .filter_map(|window_id| self.windows.get(&window_id)?.running_program())
            .collect()
    }

    /// Whether a user-initiated close of one terminal may go ahead.
    ///
    /// Idle terminals close without asking; one running a program asks, parented to its own
    /// window when it has a native one.
    fn confirm_user_close(&self, window_id: WindowId) -> bool {
        #[cfg(any(unix, windows))]
        {
            let Some(window) = self.windows.get(&window_id) else { return true };
            // A headless session has nobody to answer, and a modal dialog would stall its loop.
            if window.display.window.is_headless() {
                return true;
            }
            let programs = self.running_programs([window_id]);
            programs.is_empty()
                || crate::shell::confirm_close(
                    window.display.window.dialog_owner(),
                    &crate::shell::CloseConfirmation {
                        title: "Close this terminal?",
                        subject: "this terminal",
                        action: "Close",
                        programs: &programs,
                    },
                )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = window_id;
            true
        }
    }

    /// Ring the bell exactly as a `\x07` would: automation hears it, and the window flashes,
    /// hints urgency, and runs `bell.command`.
    #[cfg(any(unix, windows))]
    #[cfg_attr(
        not(target_os = "macos"),
        allow(unused_variables, reason = "the binding is used only by macOS application events")
    )]
    fn ring_bell(&mut self, event_loop: LoopHandle<'_>, window_id: WindowId) {
        self.automation.emit(
            self.windows.get(&window_id).map(WindowContext::ipc_window_id),
            "bell",
            serde_json::json!({}),
        );
        if let Some(window_context) = self.windows.get_mut(&window_id) {
            window_context.handle_event(
                #[cfg(target_os = "macos")]
                event_loop.winit(),
                &self.proxy,
                &mut self.clipboard,
                &mut self.scheduler,
                WinitEvent::UserEvent(Event::new(
                    EventType::Terminal(TerminalEvent::Bell),
                    window_id,
                )),
            );
        }
    }

    /// Signal one finished shell command through the configured bell/notification channels.
    ///
    /// The config decides from the window focus and the measured runtime; a finish without a
    /// measured start never signals.
    #[cfg(any(unix, windows))]
    fn signal_command_finished(
        &mut self,
        event_loop: LoopHandle<'_>,
        window_id: WindowId,
        finished: crate::automation::CommandFinished,
    ) {
        let Some(window) = self.windows.get(&window_id) else { return };
        let actions =
            window.config().terminal.command_finish_actions(window.is_focused(), finished.duration);
        if actions.bell {
            self.ring_bell(event_loop, window_id);
        }
        if actions.notify
            && let Some(duration) = finished.duration
            && let Some(window) = self.windows.get_mut(&window_id)
        {
            window.notify_command_finished(finished.exit_code, duration);
        }
    }

    /// Mirror OSC 9;4 progress onto the taskbar buttons and the Dock tile.
    ///
    /// Runs once per loop turn and touches the platform only when a state changed, which also
    /// covers reports, expiry, config reloads, and closed windows without hooking each of them.
    /// The Dock belongs to the application, so it shows the most urgent of every window with a
    /// user-visible surface, embedded panes included; a plain headless session has none.
    fn sync_progress_indicators(&mut self) {
        let now = Instant::now();
        #[cfg(windows)]
        for window_context in self.windows.values_mut() {
            window_context.sync_taskbar_progress(now);
        }
        #[cfg(target_os = "macos")]
        {
            let progress = crate::display::progress::most_urgent(
                self.windows
                    .values()
                    .filter(|window| !window.display.window.is_headless())
                    .filter_map(|window| window.display.progress.current(now)),
            );
            if progress != self.dock_progress {
                crate::display::progress_indicator::set_dock_progress(progress);
                self.dock_progress = progress;
            }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = now;
    }

    /// Draw embedded terminals which requested a frame.
    pub fn draw_pending_embedded_windows(&mut self) -> bool {
        let pending = self
            .windows
            .iter()
            .filter(|(_, window)| {
                window.display.window.is_embedded()
                    && window.display.window.requested_redraw
                    && window.display.window.is_visible() != Some(false)
            })
            .map(|(window_id, _)| *window_id)
            .collect::<Vec<_>>();
        for window_id in &pending {
            self.handle_embedded_window_event(*window_id, WindowEvent::RedrawRequested);
        }
        !pending.is_empty()
    }

    /// Whether an embedded pane needs another rendered frame.
    pub fn has_pending_embedded_redraw(&self) -> bool {
        self.windows.values().any(|window| {
            window.display.window.is_embedded() && window.display.window.requested_redraw
        })
    }

    /// Borrow the current embedded frame, when available.
    pub fn embedded_frame(
        &self,
        window_id: WindowId,
    ) -> Option<crate::display::renderer::EmbeddedFrame<'_>> {
        self.windows.get(&window_id)?.display.embedded_frame()
    }

    /// Return the cursor and input-method state requested by an embedded pane.
    pub fn embedded_input_state(
        &self,
        window_id: WindowId,
    ) -> Option<crate::display::window::EmbeddedInputState> {
        self.windows.get(&window_id)?.display.window.embedded_input_state()
    }
}

impl ApplicationHandler<Event> for Processor {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {}

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if cause != StartCause::Init {
            return;
        }

        self.on_init(LoopHandle::Winit(event_loop));
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        self.on_window_event(LoopHandle::Winit(event_loop), window_id, event);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: Event) {
        self.on_user_event(LoopHandle::Winit(event_loop), event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.on_about_to_wait(LoopHandle::Winit(event_loop));
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.on_exiting();
    }
}

impl Processor {
    // `event_loop` reaches the action layer only on macOS, whose application-level actions need it.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(unused_variables, reason = "the binding is used only by macOS application events")
    )]
    fn on_window_event(
        &mut self,
        event_loop: LoopHandle<'_>,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.config.debug.print_events {
            let class = match &event {
                WindowEvent::KeyboardInput { .. } => "keyboard",
                WindowEvent::Ime(_) => "ime",
                WindowEvent::DroppedFile(_) | WindowEvent::HoveredFile(_) => "file",
                WindowEvent::Resized(_) => "resize",
                WindowEvent::RedrawRequested => "redraw",
                _ => "other",
            };
            info!(target: LOG_TARGET_WINIT, event = "window_event", class;
                "Native window event received");
        }

        // Ignore all events we do not care about.
        if Self::skip_window_event(&event) {
            return;
        }

        // A standalone window's close button asks first when a program is running. Hosted panes
        // never receive it from the user; their host confirms its own closes.
        if matches!(event, WindowEvent::CloseRequested)
            && self.windows.get(&window_id).is_some_and(|window| !window.display.window.is_hosted())
            && !self.confirm_user_close(window_id)
        {
            return;
        }

        let window_context = match self.windows.get_mut(&window_id) {
            Some(window_context) => window_context,
            None => return,
        };

        if let WindowEvent::Resized(size) = &event {
            // Windows can report a nonzero thumbnail-sized client area while the window is
            // minimized. The native subclass records SIZE_MINIMIZED before winit synchronously
            // dispatches this event; `IsIconic` is not yet reliable at this point.
            #[cfg(windows)]
            let minimized = window_context.display.window.is_minimized();
            #[cfg(not(windows))]
            let minimized = false;
            if !is_renderable_resize(*size, minimized) {
                return;
            }
        }

        let is_redraw = matches!(event, WindowEvent::RedrawRequested);
        #[cfg(windows)]
        let is_latency_sensitive = is_latency_sensitive_window_event(&event);
        #[cfg(any(unix, windows))]
        let focus_confirmed = matches!(&event, WindowEvent::Focused(true));
        #[cfg(any(unix, windows))]
        let resize_confirmed = matches!(&event, WindowEvent::Resized(_));
        #[cfg(any(unix, windows))]
        let automation_event = match &event {
            WindowEvent::Focused(focused) => {
                Some(("focus_changed", serde_json::json!({"focused": focused})))
            },
            WindowEvent::Resized(size) => {
                Some(("resized", serde_json::json!({"width": size.width, "height": size.height})))
            },
            WindowEvent::Moved(position) => {
                Some(("moved", serde_json::json!({"x": position.x, "y": position.y})))
            },
            _ => None,
        };

        window_context.handle_event(
            #[cfg(target_os = "macos")]
            event_loop.winit(),
            &self.proxy,
            &mut self.clipboard,
            &mut self.scheduler,
            WinitEvent::WindowEvent { window_id, event },
        );

        #[cfg(any(unix, windows))]
        if focus_confirmed {
            window_context.automation.pending_focus_confirmations =
                window_context.automation.pending_focus_confirmations.saturating_add(1);
        }

        #[cfg(any(unix, windows))]
        if resize_confirmed {
            window_context.automation.pending_resize_confirmations =
                window_context.automation.pending_resize_confirmations.saturating_add(1);
        }

        #[cfg(any(unix, windows))]
        if let Some((kind, data)) = automation_event {
            self.automation.emit(Some(window_context.ipc_window_id()), kind, data);
        }

        let _presented = if is_redraw {
            #[cfg(any(target_os = "macos", windows))]
            {
                // A native redraw may already be queued when a PTY wake presents directly.
                // Consume that request, but keep its damage for the active timer if this frame
                // is too early. Otherwise native and direct frames can alternate unthrottled.
                window_context.display.window.requested_redraw = false;
                window_context.dirty = true;
                window_context
                    .draw_latency_sensitive(&mut self.scheduler)
                    .or_else(|| Some(window_context.draw(&mut self.scheduler)))
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            Some(window_context.draw(&mut self.scheduler))
        } else {
            #[cfg(windows)]
            {
                is_latency_sensitive
                    .then(|| window_context.draw_latency_sensitive(&mut self.scheduler))
                    .flatten()
            }
            #[cfg(not(windows))]
            None
        };
        #[cfg(any(unix, windows))]
        if _presented == Some(true) {
            let ipc_window_id = window_context.ipc_window_id();
            let frame_sequence = window_context.automation.record_frame();
            self.automation.emit(
                Some(ipc_window_id),
                "frame_presented",
                serde_json::json!({"frame_sequence": frame_sequence}),
            );
        }

        #[cfg(any(unix, windows))]
        {
            let _ = window_context;
            self.evaluate_waiters(window_id);
            self.schedule_automation_timer(window_id);
        }
    }

    fn on_user_event(&mut self, event_loop: LoopHandle<'_>, event: Event) {
        if self.config.debug.print_events {
            let class = match &event.payload {
                EventType::Terminal(_) => "terminal",
                #[cfg(any(unix, windows))]
                EventType::IpcRequest(_) => "ipc",
                _ => "host",
            };
            info!(target: LOG_TARGET_WINIT, event = "host_event", class;
                "Host event received");
        }

        // Handle events which don't mandate the WindowId.
        match (event.payload, event.window_id.as_ref()) {
            // The host woke the loop for its own reasons; delivering the event is the whole effect.
            (EventType::HostWakeup, _) => (),
            #[cfg(any(unix, windows))]
            (EventType::IpcRequest(request), _) => self.handle_ipc_request(event_loop, request),
            #[cfg(any(unix, windows))]
            (EventType::IpcConnect(connection_id), _) => {
                self.ipc_connections.insert(connection_id);
                // A live client cancels a pending linger teardown.
                self.ephemeral_client_seen = true;
                self.ephemeral_quiescent_since = None;
            },
            #[cfg(any(unix, windows))]
            (EventType::IpcDisconnect(connection_id), _) => {
                self.handle_ipc_disconnect(event_loop, connection_id);
            },
            #[cfg(any(unix, windows))]
            (EventType::ScreenshotReadback, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.poll_screenshot(&mut self.scheduler, &self.proxy);
                }
            },
            #[cfg(any(unix, windows))]
            (EventType::ScreenshotComplete, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.complete_screenshot();
                }
            },
            #[cfg(any(unix, windows))]
            (EventType::AutomationTick, Some(window_id)) => {
                self.automation_tick(event_loop, *window_id);
            },
            (EventType::ConfigReload(path), _) => {
                // Clear config logs from message bar for all terminals.
                for window_context in self.windows.values_mut() {
                    if !window_context.message_buffer.is_empty() {
                        window_context.message_buffer.remove_target(LOG_TARGET_CONFIG);
                        window_context.display.pending_update.dirty = true;
                    }
                }

                // Load config and update each terminal.
                if let Ok(mut config) = config::reload(&path, &mut self.cli_options) {
                    supply_child_discovery(&mut config, &self.cli_options);
                    self.config = Rc::new(config);

                    // Restart config monitor if imports changed.
                    if let Some(monitor) = self.config_monitor.take() {
                        let paths = &self.config.config_paths;
                        self.config_monitor = if monitor.needs_restart(paths) {
                            monitor.shutdown();
                            ConfigMonitor::new(paths.clone(), self.proxy.clone())
                        } else {
                            Some(monitor)
                        };
                    }

                    for window_context in self.windows.values_mut() {
                        window_context.update_config(self.config.clone());
                        schedule_message_timeout(
                            &window_context.message_buffer,
                            window_context.config(),
                            &mut self.scheduler,
                            window_context.id(),
                        );
                    }
                }
            },
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            (EventType::ShellAction(action), Some(source)) => {
                use crate::shell::{MAX_PENDING_SHELL_ACTIONS, ShellActionRequest};

                if matches!(
                    action,
                    crate::shell::ShellAction::Activate | crate::shell::ShellAction::Resize { .. }
                ) {
                    self.shell_actions.retain(|pending| {
                        pending.source != *source
                            || !matches!(
                                (&pending.action, &action),
                                (
                                    crate::shell::ShellAction::Activate,
                                    crate::shell::ShellAction::Activate
                                ) | (
                                    crate::shell::ShellAction::Resize { .. },
                                    crate::shell::ShellAction::Resize { .. }
                                )
                            )
                    });
                }
                if self.shell_actions.len() == MAX_PENDING_SHELL_ACTIONS {
                    self.shell_actions.pop_front();
                }
                self.shell_actions.push_back(ShellActionRequest { source: *source, action });
            },
            (EventType::ExportScrollback, Some(id)) => {
                if let Some(window) = self.windows.get_mut(id)
                    && let Err(error) = window.start_scrollback_export(self.proxy.clone())
                {
                    let msg = Message::new(
                        format!("Could not export scrollback: {error}"),
                        MessageType::Error,
                    );
                    let _ = self.proxy.send_event(Event::new(EventType::Message(msg), *id));
                }
            },
            (EventType::ScrollbackReady(result), Some(id)) => {
                let Some(source) = self.windows.get_mut(id) else { return };
                source.scrollback_export_pending = false;
                let directory = source.current_directory();
                let result = result.and_then(|document| {
                    let mut options = WindowOptions::default();
                    options.terminal_options.working_directory = directory;
                    let editor =
                        crate::scrollback_export::editor(&document).map_err(|e| e.to_string())?;
                    options.terminal_options.set_command(&editor);
                    self.create_window_with_document(event_loop, options, Some(document))
                        .map_err(|e| e.to_string())
                });
                if let Err(error) = result {
                    let msg = Message::new(
                        format!("Could not open scrollback: {error}"),
                        MessageType::Error,
                    );
                    let _ = self.proxy.send_event(Event::new(EventType::Message(msg), *id));
                }
            },
            // Create a new terminal window.
            (EventType::CreateWindow(options), _) => {
                if self.windows.is_empty() {
                    // Handle initial window creation in daemon mode.
                    if let Err(err) = self.create_initial_window(event_loop, options) {
                        self.initial_window_error = Some(err);
                        event_loop.exit();
                    }
                } else if let Err(err) = self.create_window(event_loop, options) {
                    error!("Could not open window: {err:?}");
                }
            },
            #[cfg(target_os = "macos")]
            (EventType::MacOsMenu(command), _) => {
                let target = self
                    .windows
                    .iter()
                    .find_map(|(id, window)| window.is_focused().then_some(*id))
                    .or_else(|| {
                        if self.windows.len() == 1 {
                            self.windows.keys().next().copied()
                        } else {
                            None
                        }
                    });
                if let Some(window_id) = target
                    && let Some(window_context) = self.windows.get_mut(&window_id)
                {
                    window_context.handle_event(
                        event_loop.winit(),
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        WinitEvent::UserEvent(Event::new(EventType::MacOsMenu(command), window_id)),
                    );
                }
            },
            (EventType::Update(event), source) => self.handle_update_event(event, source.copied()),
            // Shutdown all windows.
            #[cfg(any(unix, windows))]
            (EventType::Shutdown, _) => {
                self.update_cancel.store(true, Ordering::Relaxed);
                event_loop.exit();
            },
            // Process events affecting all windows.
            (payload, None) => {
                let event = WinitEvent::UserEvent(Event::new(payload, None));
                for window_context in self.windows.values_mut() {
                    window_context.handle_event(
                        #[cfg(target_os = "macos")]
                        event_loop.winit(),
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        event.clone(),
                    );
                }
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::Title(title)), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id)
                    && window.apply_progress_title(&title, &mut self.scheduler)
                {
                    self.automation.emit(
                        Some(window.ipc_window_id()),
                        "progress_changed",
                        window.display.progress.automation_json(),
                    );
                }
                self.automation.emit(
                    self.windows.get(window_id).map(WindowContext::ipc_window_id),
                    "title_changed",
                    serde_json::json!({"title": title}),
                );
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.handle_event(
                        #[cfg(target_os = "macos")]
                        event_loop.winit(),
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        WinitEvent::UserEvent(Event::new(
                            EventType::Terminal(TerminalEvent::Title(title)),
                            *window_id,
                        )),
                    );
                }
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::ResetTitle), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id)
                    && window.apply_progress_title("", &mut self.scheduler)
                {
                    self.automation.emit(
                        Some(window.ipc_window_id()),
                        "progress_changed",
                        window.display.progress.automation_json(),
                    );
                }
                let title = self
                    .windows
                    .get(window_id)
                    .map(|window| window.config().window.identity.title.clone());
                self.automation.emit(
                    self.windows.get(window_id).map(WindowContext::ipc_window_id),
                    "title_changed",
                    serde_json::json!({"title": title}),
                );
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.handle_event(
                        #[cfg(target_os = "macos")]
                        event_loop.winit(),
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        WinitEvent::UserEvent(Event::new(
                            EventType::Terminal(TerminalEvent::ResetTitle),
                            *window_id,
                        )),
                    );
                }
            },
            #[cfg(any(unix, windows))]
            (
                EventType::Terminal(TerminalEvent::WorkingDirectory { host, path }),
                Some(window_id),
            ) => {
                self.automation.emit(
                    self.windows.get(window_id).map(WindowContext::ipc_window_id),
                    "directory_changed",
                    serde_json::json!({"directory": path, "host": host}),
                );
                // The terminal itself holds the reported directory; there is no window state
                // to update.
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::ShellIntegration(marker)), Some(window_id)) => {
                let finished = self
                    .windows
                    .get_mut(window_id)
                    .and_then(|window| window.automation.shell.apply(marker, Instant::now()));
                if let Some(finished) = finished {
                    self.signal_command_finished(event_loop, *window_id, finished);
                }
                self.evaluate_waiters(*window_id);
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::Bell), Some(window_id)) => {
                self.ring_bell(event_loop, *window_id);
            },
            (EventType::Terminal(TerminalEvent::Progress(report)), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id)
                    && window.apply_progress(report, &mut self.scheduler)
                {
                    #[cfg(any(unix, windows))]
                    self.automation.emit(
                        Some(window.ipc_window_id()),
                        "progress_changed",
                        window.display.progress.automation_json(),
                    );
                }
            },
            (EventType::RequestClose, Some(window_id)) => {
                if self.confirm_user_close(*window_id)
                    && let Some(window) = self.windows.get_mut(window_id)
                {
                    window.request_close();
                }
            },
            (EventType::ProgressTimeout, Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id)
                    && window.expire_progress(&mut self.scheduler)
                {
                    #[cfg(any(unix, windows))]
                    self.automation.emit(
                        Some(window.ipc_window_id()),
                        "progress_changed",
                        window.display.progress.automation_json(),
                    );
                }
            },
            (
                EventType::Terminal(TerminalEvent::DesktopNotification(notification)),
                Some(window_id),
            ) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.handle_desktop_notification(notification);
                }
            },
            (EventType::NotificationActivated, Some(window_id)) => {
                if let Some(window_context) = self.windows.get(window_id) {
                    window_context.activate_desktop_notification();
                }
            },
            (EventType::Terminal(TerminalEvent::Wakeup), Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    #[cfg(any(target_os = "macos", windows))]
                    window_context.acknowledge_terminal_wakeup();
                    window_context.dirty = true;
                    // Output is how a shell that sends no OSC 7 shows it changed folder.
                    #[cfg(target_os = "macos")]
                    window_context.show_native_title();

                    // Continuous PTY events can starve native redraws and AboutToWait on macOS
                    // and Windows. Present at most once per frame interval while output is live.
                    #[cfg(any(target_os = "macos", windows))]
                    let presented = window_context.draw_latency_sensitive(&mut self.scheduler);
                    #[cfg(not(any(target_os = "macos", windows)))]
                    let presented = None::<bool>;

                    if presented.is_none() && window_context.display.window.has_frame {
                        window_context.display.window.request_redraw();
                    }

                    #[cfg(any(unix, windows))]
                    if presented == Some(true) {
                        let ipc_window_id = window_context.ipc_window_id();
                        let frame_sequence = window_context.automation.record_frame();
                        self.automation.emit(
                            Some(ipc_window_id),
                            "frame_presented",
                            serde_json::json!({"frame_sequence": frame_sequence}),
                        );
                    }
                }
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::PtyOutput { start, end }), Some(window_id)) => {
                if let Some(window) = self.windows.get(window_id) {
                    #[cfg(any(target_os = "macos", windows))]
                    let (start, end) = window.take_pty_output((start, end));
                    self.automation.publish_pty_range(
                        window.ipc_window_id(),
                        &window.automation.transcript,
                        start,
                        end,
                    );
                }
                self.evaluate_waiters(*window_id);
                self.schedule_automation_timer(*window_id);
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::PtyWriteComplete(token)), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id) {
                    window.automation.act.acknowledge(token);
                }
                if let Some(window) = self.windows.get_mut(window_id)
                    && let Some(index) = window
                        .automation
                        .pending_writes
                        .iter()
                        .position(|pending| pending.token == token)
                {
                    let pending = window.automation.pending_writes.swap_remove(index);
                    pending.connection.reply(
                        pending.request_id,
                        serde_json::json!({
                            "window_id": window.ipc_window_id(),
                            "input_sequence": pending.token,
                            "written_bytes": pending.bytes,
                            "pty_write_completed": true,
                            "application_consumption_observed": false,
                        }),
                    );
                }
                if let Some(window) = self.windows.get_mut(window_id)
                    && let Some(waiter) = window.automation.waiters.iter_mut().find(|waiter| {
                        matches!(
                            waiter.kind,
                            WaitKind::Gesture { pty_token: Some(expected), .. } if expected == token
                        )
                    })
                    && let WaitKind::Gesture { pty_complete, .. } = &mut waiter.kind
                {
                    *pty_complete = true;
                }
                self.evaluate_waiters(*window_id);
                self.schedule_automation_timer(*window_id);
            },
            #[cfg(any(target_os = "macos", windows))]
            (EventType::Terminal(TerminalEvent::PtyWriteRefused(token)), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id) {
                    window.automation.act.refuse_input(token);
                    if let Some(index) = window
                        .automation
                        .pending_writes
                        .iter()
                        .position(|write| write.token == token)
                    {
                        let write = window.automation.pending_writes.swap_remove(index);
                        write.connection.error(
                            write.request_id,
                            IpcError::new("input_claimed", "terminal input has an active claimant"),
                        );
                    }
                    if let Some(index) = window.automation.waiters.iter().position(|waiter| {
                        matches!(waiter.kind, WaitKind::Gesture { pty_token: Some(expected), .. } if expected == token)
                    }) {
                        let waiter = window.automation.waiters.swap_remove(index);
                        waiter.connection.error(waiter.request_id, IpcError::new("input_claimed", "terminal input has an active claimant"));
                    }
                }
                self.schedule_automation_timer(*window_id);
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::PtyResizeComplete(token)), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id)
                    && let Some(waiter) = window.automation.waiters.iter_mut().find(|waiter| {
                        matches!(
                            waiter.kind,
                            WaitKind::Resize { pty_token: Some(expected), .. } if expected == token
                        )
                    })
                    && let WaitKind::Resize { pty_complete, .. } = &mut waiter.kind
                {
                    *pty_complete = true;
                }
                self.evaluate_waiters(*window_id);
                self.schedule_automation_timer(*window_id);
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::RecoveryPrompt), Some(window_id)) => {
                let Some(window) = self.windows.get(window_id) else {
                    return;
                };
                let ipc_window_id = window.ipc_window_id();
                // A headless session has nobody to answer a dialog, and a modal one would stall
                // its loop; it gets the same message-bar hint as the other platforms.
                #[cfg(windows)]
                if !window.display.window.is_headless() {
                    let owner =
                        crate::shell::close::owner_hwnd(window.display.window.dialog_owner());
                    let message = win32_string(
                        "Recover this terminal pane?\n\nYes: Reset Terminal\nNo: Restart \
                         Terminal\nCancel: Keep the pane unchanged",
                    );
                    let title = win32_string("Vivido Terminal Recovery");
                    // SAFETY: `owner` is null or this window's live HWND, and both UTF-16 buffers
                    // stay alive and NUL-terminated for the modal call.
                    let choice = unsafe {
                        MessageBoxW(
                            owner,
                            message.as_ptr(),
                            title.as_ptr(),
                            MB_ICONWARNING | MB_YESNOCANCEL | MB_SETFOREGROUND | MB_TASKMODAL,
                        )
                    };
                    let result = match choice {
                        IDYES => self.reset_terminal(ipc_window_id).map(|_| ()),
                        IDNO => self.restart_terminal(ipc_window_id),
                        _ => Ok(()),
                    };
                    if let Err(error) = result
                        && let Some(window) = self.windows.get_mut(window_id)
                    {
                        window.message_buffer.push(Message::new(error.message, MessageType::Error));
                        window.dirty = true;
                        window.display.window.request_redraw();
                    }
                    return;
                }
                if let Some(window) = self.windows.get_mut(window_id) {
                    window.message_buffer.push(Message::new(
                        format!(
                            "Terminal recovery: run `vivido msg reset-terminal --window-id \
                             {ipc_window_id}` or `vivido msg restart-terminal --window-id \
                             {ipc_window_id}`."
                        ),
                        MessageType::Warning,
                    ));
                    window.dirty = true;
                    window.display.window.request_redraw();
                }
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::ClientResetComplete(token)), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id) {
                    if window.clear_progress(&mut self.scheduler) {
                        self.automation.emit(
                            Some(window.ipc_window_id()),
                            "progress_changed",
                            window.display.progress.automation_json(),
                        );
                    }
                    window.complete_client_reset();
                    self.automation.emit(
                        Some(window.ipc_window_id()),
                        "client_recovered",
                        serde_json::json!({"completion": token}),
                    );
                    window.display.window.request_redraw();
                }
                self.evaluate_waiters(*window_id);
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::ClientFault(fault)), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id) {
                    let ipc_window_id = window.ipc_window_id();
                    let quarantined = matches!(
                        fault.class,
                        crate::ClientFaultClass::TerminalParser | crate::ClientFaultClass::PtyIo
                    );
                    window.record_client_fault(fault.clone(), quarantined);
                    if quarantined {
                        window.fail_automation_requests(
                            "client_fault",
                            "terminal client was quarantined after an internal fault",
                        );
                        window.message_buffer.push(Message::new(
                            format!(
                                "Terminal client quarantined (fault {}). Use `vivido msg \
                                 restart-terminal --window-id {ipc_window_id}` to recover.",
                                fault.id
                            ),
                            MessageType::Error,
                        ));
                        window.dirty = true;
                        window.display.window.request_redraw();
                    }
                    self.automation.emit(
                        Some(ipc_window_id),
                        "client_fault",
                        serde_json::json!({
                            "fault_id": fault.id,
                            "class": fault.class.as_str(),
                            "quarantined": quarantined,
                        }),
                    );
                }
            },
            (EventType::VividFrame, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.acknowledge_vivid_frame();
                    window_context.dirty = true;
                    if window_context.display.window.has_frame {
                        window_context.display.window.request_redraw();
                    }
                }
                #[cfg(any(unix, windows))]
                {
                    self.evaluate_waiters(*window_id);
                    self.schedule_automation_timer(*window_id);
                }
            },
            #[cfg(any(unix, windows))]
            (EventType::Terminal(TerminalEvent::ChildExit(status)), Some(window_id)) => {
                if let Some(window) = self.windows.get_mut(window_id) {
                    if window.clear_progress(&mut self.scheduler) {
                        self.automation.emit(
                            Some(window.ipc_window_id()),
                            "progress_changed",
                            window.display.progress.automation_json(),
                        );
                    }
                    window.automation.exit_status = Some(status);
                    self.automation.emit(
                        Some(window.ipc_window_id()),
                        "child_exit",
                        serde_json::json!({
                            "code": status.code(),
                            "signal": exit_signal(&status),
                            "core_dumped": exit_core_dumped(&status),
                        }),
                    );
                    self.evaluate_waiters(*window_id);
                    self.schedule_automation_timer(*window_id);
                }
            },
            (EventType::Terminal(TerminalEvent::Exit), Some(window_id)) => {
                // Remove the closed terminal.
                let window_context = match self.windows.entry(*window_id) {
                    // Don't exit when terminal exits if user asked to hold the window.
                    Entry::Occupied(window_context)
                        if !window_context.get().display.window.hold =>
                    {
                        window_context.remove()
                    },
                    _ => return,
                };
                #[cfg(any(unix, windows))]
                let mut window_context = window_context;

                #[cfg(any(unix, windows))]
                {
                    let ipc_window_id = window_context.ipc_window_id();
                    if let Some(status) = window_context.automation.exit_status {
                        self.record_window_exit(ipc_window_id, status);
                    }
                    window_context.fail_automation_requests("pty_closed", "terminal window closed");
                    self.automation.emit(
                        Some(ipc_window_id),
                        "window_closed",
                        serde_json::json!({"window_id": ipc_window_id}),
                    );
                }

                // Unschedule pending events.
                self.scheduler.unschedule_window(window_context.id());

                // Shutdown if no more terminals are open.
                if self.windows.is_empty() && !self.persists_without_windows() {
                    // Write ref tests of last window to disk.
                    if self.config.debug.ref_test {
                        window_context.write_ref_test_results();
                    }

                    event_loop.exit();
                }
            },
            // NOTE: This event bypasses batching to minimize input latency.
            (EventType::Frame, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.display.window.has_frame = true;

                    // End the frame interval with a direct presentation: native redraws can
                    // remain starved behind continuous PTY and keyboard events.
                    #[cfg(any(target_os = "macos", windows))]
                    let presented = window_context.draw_latency_sensitive(&mut self.scheduler);
                    #[cfg(not(any(target_os = "macos", windows)))]
                    let presented = None::<bool>;

                    if presented.is_none() && window_context.dirty {
                        window_context.display.window.request_redraw();
                    }

                    #[cfg(any(unix, windows))]
                    if presented == Some(true) {
                        let ipc_window_id = window_context.ipc_window_id();
                        let frame_sequence = window_context.automation.record_frame();
                        self.automation.emit(
                            Some(ipc_window_id),
                            "frame_presented",
                            serde_json::json!({"frame_sequence": frame_sequence}),
                        );
                    }
                }
            },
            #[cfg(any(target_os = "macos", windows))]
            (EventType::LatencySensitiveFrame, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.acknowledge_latency_sensitive_frame();
                    let presented = window_context.draw_latency_sensitive(&mut self.scheduler);

                    if presented == Some(true) {
                        let ipc_window_id = window_context.ipc_window_id();
                        let frame_sequence = window_context.automation.record_frame();
                        self.automation.emit(
                            Some(ipc_window_id),
                            "frame_presented",
                            serde_json::json!({"frame_sequence": frame_sequence}),
                        );
                    }
                }
            },
            #[cfg(windows)]
            (EventType::TerminalVividBatch, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    let events = window_context.take_pending_vivid_terminal_events();
                    if events.is_empty() {
                        return;
                    }

                    for event in events {
                        window_context.handle_event(
                            &self.proxy,
                            &mut self.clipboard,
                            &mut self.scheduler,
                            WinitEvent::UserEvent(Event::new(
                                EventType::Terminal(event),
                                *window_id,
                            )),
                        );
                    }

                    // These events normally use WindowContext's batching path. Flush the complete
                    // coalesced batch now so another PTY batch cannot accumulate behind it.
                    window_context.handle_event(
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        WinitEvent::AboutToWait,
                    );
                }
            },
            (EventType::RendererRecovery, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.retry_renderer(&mut self.scheduler);
                }
            },
            (EventType::HiddenRelease, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.release_while_hidden();
                }
            },
            (EventType::VividResizeSettled(generation), Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.settle_vivid_resize(generation);
                }
            },
            (payload, Some(window_id)) => {
                if let Some(window_context) = self.windows.get_mut(window_id) {
                    window_context.handle_event(
                        #[cfg(target_os = "macos")]
                        event_loop.winit(),
                        &self.proxy,
                        &mut self.clipboard,
                        &mut self.scheduler,
                        WinitEvent::UserEvent(Event::new(payload, *window_id)),
                    );
                }
            },
        };
    }

    fn on_about_to_wait(&mut self, event_loop: LoopHandle<'_>) {
        if self.config.debug.print_events {
            info!(target: LOG_TARGET_WINIT, "About to wait");
        }

        // Dispatch event to all windows.
        for window_context in self.windows.values_mut() {
            window_context.handle_event(
                #[cfg(target_os = "macos")]
                event_loop.winit(),
                &self.proxy,
                &mut self.clipboard,
                &mut self.scheduler,
                WinitEvent::AboutToWait,
            );
        }

        #[cfg(target_os = "macos")]
        for window_context in self.windows.values_mut() {
            window_context.display.window.refresh_tab_shortcut_badge();
        }

        self.sync_progress_indicators();

        #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
        for window_context in self.windows.values_mut() {
            window_context.sync_accessibility();
        }

        #[cfg(any(unix, windows))]
        {
            let window_ids: Vec<_> = self.windows.keys().copied().collect();
            for window_id in &window_ids {
                self.apply_automation_confirmations(*window_id);
            }
            // The event carries the changed row indices, which is what `docs/ipc.md` documents as
            // "current row replacements". It also carried a whole rendered grid, which no client in
            // this repository reads, which is absent from the documented payload, and which a
            // client that missed history is told to fetch with `get-grid` instead. Building it here
            // meant rendering and retaining the viewport as JSON on every screen change even with
            // nobody subscribed; the retained trees dominated the process heap.
            let mut changes = Vec::new();
            for window in self.windows.values_mut() {
                if let Some((screen_sequence, rows)) = window.sync_automation_screen() {
                    changes.push((window.ipc_window_id(), screen_sequence, rows));
                }
            }
            for (window_id, screen_sequence, rows) in changes {
                let full = rows.is_none();
                self.automation.emit(
                    Some(window_id),
                    "screen_changed",
                    serde_json::json!({
                        "screen_sequence": screen_sequence,
                        "full": full,
                        "rows": rows,
                    }),
                );
            }
            for window_id in window_ids {
                self.evaluate_waiters(window_id);
                self.schedule_automation_timer(window_id);
            }
        }

        // Update the scheduler after event processing to ensure
        // the event loop deadline is as accurate as possible.
        let control_flow = match self.scheduler.update() {
            Some(instant) => ControlFlow::WaitUntil(instant),
            None => ControlFlow::Wait,
        };
        event_loop.set_control_flow(control_flow);
    }

    fn on_exiting(&mut self) {
        if self.config.debug.print_events {
            info!("Exiting the event loop");
        }

        self.update_cancel.store(true, Ordering::Relaxed);

        #[cfg(any(unix, windows))]
        for window in self.windows.values_mut() {
            window.fail_automation_requests("pty_closed", "Vivido event loop is shutting down");
        }
        self.windows.clear();
        crate::display::renderer::shutdown_window_render_context();

        // SAFETY: The clipboard must be dropped before the event loop, so use the nop clipboard
        // as a safe placeholder.
        self.clipboard = Clipboard::new_nop();
    }
}

/// Vivido events.
#[derive(Debug, Clone)]
pub struct Event {
    /// Limit event to a specific window.
    window_id: Option<WindowId>,

    /// Event payload.
    payload: EventType,
}

impl Event {
    /// Inspect an event before forwarding it to the terminal processor.
    pub fn payload(&self) -> &EventType {
        &self.payload
    }

    /// Create an event optionally addressed to one native window.
    pub fn new<I: Into<Option<WindowId>>>(payload: EventType, window_id: I) -> Self {
        Self { window_id: window_id.into(), payload }
    }
}

impl From<Event> for WinitEvent<Event> {
    fn from(event: Event) -> Self {
        WinitEvent::UserEvent(event)
    }
}

/// The sink was destroyed, so the main loop can no longer be reached.
#[derive(Debug)]
pub struct EventSinkClosed;

/// State owned by [`Processor::run_headless`] in place of winit's `ActiveEventLoop`.
pub struct HeadlessLoop {
    exiting: Cell<bool>,
    idle_wait: Duration,
    /// Geometry every headless window is created at.
    size: PhysicalSize<u32>,
    scale_factor: f64,
}

impl HeadlessLoop {
    /// Create headless loop state with physical dimensions and display scale.
    pub fn new(size: PhysicalSize<u32>, scale_factor: f64) -> Self {
        Self { exiting: Cell::new(false), idle_wait: HEADLESS_IDLE_WAIT, size, scale_factor }
    }

    /// Set the fallback wait when there is no scheduled work. Embedders using a
    /// longer wait should send a host wakeup for input, state changes and shutdown.
    /// Events, redraws, timers and per-pump limits still take precedence.
    #[must_use]
    pub fn with_idle_wait(mut self, idle_wait: Duration) -> Self {
        self.idle_wait = idle_wait;
        self
    }

    /// Whether this loop has been asked to exit.
    pub fn exiting(&self) -> bool {
        self.exiting.get()
    }
}

/// Handle to whichever loop is driving the process.
///
/// Only three windowing-system operations are reachable from the processor — creating a window,
/// exiting, and setting the wake deadline — so headless mode supplies its own for each.
#[derive(Clone, Copy)]
pub enum LoopHandle<'a> {
    /// Use the native winit event loop.
    Winit(&'a ActiveEventLoop),
    /// Use an in-process event channel without a native loop.
    Headless(&'a HeadlessLoop),
    /// Render inside a host-owned pane.
    Embedded {
        /// Physical-pixel dimensions.
        size: PhysicalSize<u32>,
        /// Physical pixels per logical pixel.
        scale_factor: f64,
    },
}

impl<'a> LoopHandle<'a> {
    /// Ask the loop to stop.
    pub fn exit(&self) {
        match self {
            Self::Winit(event_loop) => event_loop.exit(),
            Self::Headless(headless) => headless.exiting.set(true),
            Self::Embedded { .. } => (),
        }
    }

    /// Set the next wake deadline.
    ///
    /// Headless mode derives its own deadline from the scheduler each iteration, so this is a
    /// no-op there rather than stored state that could drift.
    pub fn set_control_flow(&self, control_flow: ControlFlow) {
        if let Self::Winit(event_loop) = self {
            event_loop.set_control_flow(control_flow);
        }
    }

    /// The winit loop, when there is one.
    ///
    /// Only macOS reaches for this, to run application-level actions that have no headless
    /// equivalent; every other platform drives windows entirely through this handle.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(dead_code, reason = "the native event-loop accessor is used only on macOS")
    )]
    pub fn winit(&self) -> Option<&'a ActiveEventLoop> {
        match self {
            Self::Winit(event_loop) => Some(event_loop),
            Self::Headless(_) | Self::Embedded { .. } => None,
        }
    }

    /// Build the window this loop can present.
    ///
    /// # Errors
    ///
    /// Returns an error if the native window, renderer, PTY, or protocol service cannot be
    /// initialized.
    pub fn create_window(
        &self,
        config: &UiConfig,
        identity: &crate::config::window::Identity,
        options: &mut WindowOptions,
    ) -> Result<Window, crate::display::window::Error> {
        match self {
            Self::Winit(event_loop) => Window::new(event_loop, config, identity, options),
            Self::Headless(headless) => Ok(Window::headless(
                config,
                identity,
                options,
                headless.size,
                headless.scale_factor,
            )),
            Self::Embedded { size, scale_factor } => {
                Ok(Window::embedded(config, identity, options, *size, *scale_factor))
            },
        }
    }
}

/// Sink for events destined for the main loop.
///
/// A windowed Vivido wakes winit's event loop through its proxy. A headless one has no windowing
/// system to wake, so it pushes onto a channel that [`Processor::run_headless`] drains.
///
/// The sender is behind a mutex because this is cloned into worker threads and captured by the
/// Vivid service's `Fn() + Send + Sync` wake closure, while `mpsc::Sender` is `!Sync`.
#[derive(Debug, Clone)]
pub enum EventSink {
    /// Use the native winit event loop.
    Winit(EventLoopProxy<Event>),
    /// Use an in-process event channel without a native loop.
    Headless(Arc<Mutex<mpsc::Sender<Event>>>),
}

impl EventSink {
    /// Create a headless sink together with the receiver the main loop drains.
    pub fn headless() -> (Self, mpsc::Receiver<Event>) {
        let (sender, receiver) = mpsc::channel();
        (Self::Headless(Arc::new(Mutex::new(sender))), receiver)
    }

    /// Forward an event to the owning host loop.
    ///
    /// # Errors
    ///
    /// Returns `EventSinkClosed` after the receiving host loop has closed.
    pub fn send_event(&self, event: Event) -> Result<(), EventSinkClosed> {
        match self {
            Self::Winit(proxy) => proxy.send_event(event).map_err(|_| EventSinkClosed),
            Self::Headless(sender) => sender.lock().send(event).map_err(|_| EventSinkClosed),
        }
    }
}

/// Vivido events.
#[derive(Debug, Clone)]
pub enum EventType {
    /// An event from a terminal worker.
    Terminal(TerminalEvent),
    /// An update-service event.
    Update(crate::update::UpdateEvent),
    /// Vivid media requires a new frame.
    VividFrame,
    /// Reload the primary configuration file.
    ConfigReload(PathBuf),
    /// Present a terminal UI message.
    Message(Message),
    /// Change the visible scrollback offset.
    Scroll(Scroll),
    /// Prepare a private scrollback document for this window.
    ExportScrollback,
    /// The private document is ready or its creation failed.
    ScrollbackReady(Result<Arc<tempfile::TempPath>, String>),
    /// Create a terminal window with the supplied options.
    CreateWindow(WindowOptions),
    #[cfg(target_os = "macos")]
    /// A macOS menu command.
    MacOsMenu(MenuCommand),
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    /// An action for the embedding application shell.
    ShellAction(crate::shell::ShellAction),
    #[cfg(any(unix, windows))]
    /// An automation request to dispatch or forward to the host.
    IpcRequest(IpcRequest),
    #[cfg(any(unix, windows))]
    /// A local automation connection opened.
    IpcConnect(u64),
    #[cfg(any(unix, windows))]
    /// A local automation connection closed.
    IpcDisconnect(u64),
    #[cfg(any(unix, windows))]
    /// Poll outstanding GPU screenshot readback.
    ScreenshotReadback,
    #[cfg(any(unix, windows))]
    /// A screenshot capture completed.
    ScreenshotComplete,
    #[cfg(any(unix, windows))]
    /// Evaluate pending automation waits.
    AutomationTick,
    /// Toggle the terminal cursor blink phase.
    BlinkCursor,
    /// Redraw blinking terminal text at its next phase change.
    BlinkText,
    /// Stop blinking after the configured inactivity timeout.
    BlinkCursorTimeout,
    /// Advance to the next terminal search match.
    SearchNext,
    /// A desktop notification was activated.
    NotificationActivated,
    #[cfg(any(unix, windows))]
    /// Stop this host or worker loop.
    Shutdown,
    /// Render a regularly paced frame.
    Frame,
    #[cfg(any(target_os = "macos", windows))]
    /// Render a frame for latency-sensitive media.
    LatencySensitiveFrame,
    /// Drain the bounded, ordered terminal-position updates accumulated by a Windows PTY.
    #[cfg(windows)]
    TerminalVividBatch,
    /// Attempt graphics-device recovery.
    RendererRecovery,
    /// A window has been hidden long enough to give its GPU memory back.
    HiddenRelease,
    /// A Vivid resize generation has finished settling.
    VividResizeSettled(u64),
    /// Dismiss the warning that was visible when this timer was scheduled.
    MessageTimeout(Message),
    /// The window's last OSC 9;4 progress report may have gone stale.
    ProgressTimeout,
    /// A remote receiver committed a dropped file; type its committed path into the PTY.
    ///
    /// This deliberately has no outer-`Processor` arm: the catch-all forwards it into
    /// `WindowContext::handle_event`, which is the only place an `ActionContext` exists.
    VividFileDropPaste,
    /// The user asked to close this terminal; confirm first if a program is running.
    RequestClose,
    /// Wake the loop on behalf of an in-process host. Vivido itself does nothing with it.
    HostWakeup,
}

impl From<TerminalEvent> for EventType {
    fn from(event: TerminalEvent) -> Self {
        Self::Terminal(event)
    }
}

/// Regex search state.
pub struct SearchState {
    /// Search direction.
    pub direction: Direction,

    /// Current position in the search history.
    pub history_index: Option<usize>,

    /// Change in display offset since the beginning of the search.
    display_offset_delta: i32,

    /// Search origin in viewport coordinates relative to original display offset.
    origin: Point,

    /// Focused match during active search.
    focused_match: Option<Match>,

    /// Search regex and history.
    ///
    /// During an active search, the first element is the user's current input.
    ///
    /// While going through history, the [`SearchState::history_index`] will point to the element
    /// in history which is currently being previewed.
    history: VecDeque<String>,

    /// Compiled search automatons.
    dfas: Option<RegexSearch>,
}

impl SearchState {
    /// Search regex text if a search is active.
    pub fn regex(&self) -> Option<&String> {
        self.history_index.and_then(|index| self.history.get(index))
    }

    /// Direction of the search from the search origin.
    pub fn direction(&self) -> Direction {
        self.direction
    }

    /// Focused match during normal incremental search.
    pub fn focused_match(&self) -> Option<&Match> {
        self.focused_match.as_ref()
    }

    /// Clear the focused match.
    pub fn clear_focused_match(&mut self) {
        self.focused_match = None;
    }

    /// Active search dfas.
    pub fn dfas(&mut self) -> Option<&mut RegexSearch> {
        self.dfas.as_mut()
    }

    /// Search regex text if a search is active.
    fn regex_mut(&mut self) -> Option<&mut String> {
        self.history_index.and_then(move |index| self.history.get_mut(index))
    }
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            direction: Direction::Right,
            display_offset_delta: Default::default(),
            focused_match: Default::default(),
            history_index: Default::default(),
            history: Default::default(),
            origin: Default::default(),
            dfas: Default::default(),
        }
    }
}

/// Borrowed terminal and UI resources for processing one input action.
pub struct ActionContext<'a, N, T> {
    /// PTY input notification sink.
    pub notifier: &'a mut N,
    /// Mutable terminal parser and grid state.
    pub terminal: &'a mut Term<T>,
    /// Host clipboard services.
    pub clipboard: &'a mut Clipboard,
    /// Mouse interaction state.
    pub mouse: &'a mut Mouse,
    /// Current touch gesture.
    pub touch: &'a mut TouchPurpose,
    /// Keyboard modifier state.
    pub modifiers: &'a mut Modifiers,
    /// Terminal rendering resources.
    pub display: &'a mut Display,
    /// Messages currently presented by the terminal UI.
    pub message_buffer: &'a mut MessageBuffer,
    /// Configuration used for this action.
    pub config: &'a UiConfig,
    /// Whether the cursor blink timeout has elapsed.
    pub cursor_blink_timed_out: &'a mut bool,
    /// Instant when the bell command last ran.
    pub prev_bell_cmd: &'a mut Option<Instant>,
    #[cfg(target_os = "macos")]
    /// Native event loop available for platform operations.
    pub event_loop: Option<&'a ActiveEventLoop>,
    /// Sink for host events.
    pub event_proxy: &'a EventSink,
    /// Timers scheduled by the terminal UI.
    pub scheduler: &'a mut Scheduler,
    /// Interactive terminal search state.
    pub search_state: &'a mut SearchState,
    /// Whether this state requires a display update.
    pub dirty: &'a mut bool,
    /// Whether the terminal is hidden by another window.
    pub occluded: &'a mut bool,
    /// Keep the host-assigned title instead of client title updates.
    pub preserve_title: bool,
    /// Vivid presenter service for this pane.
    pub vivid_service: &'a VividService,
    #[cfg(not(windows))]
    /// Owned PTY master descriptor borrowed for native queries.
    pub master_fd: RawFd,
    #[cfg(not(windows))]
    /// Process identifier of the terminal shell.
    pub shell_pid: u32,
}

impl<'a, N: Notify + 'a, T: EventListener> input::ActionContext<T> for ActionContext<'a, N, T> {
    fn toggle_microphone(&self) {
        self.vivid_service.toggle_microphone();
    }

    fn next_microphone(&self) {
        self.vivid_service.next_microphone();
    }

    fn send_desktop_input(&self, event: vivid_protocol::input::InputEvent) -> bool {
        self.vivid_service.send_input(event)
    }

    fn overlay_cursor(&self) -> Option<winit::window::CursorIcon> {
        self.vivid_service.overlay_cursor()
    }

    fn overlay_capturing(&self) -> bool {
        self.vivid_service.overlay_capturing()
    }

    fn overlay_keyboard(&self, event: vivid_protocol::overlay::Event, escape: bool) -> bool {
        self.vivid_service.overlay_keyboard(event, escape)
    }

    fn overlay_pointer(
        &self,
        x: f64,
        y: f64,
        button: Option<(u16, bool)>,
        modifiers: u32,
        pressure: Option<f64>,
    ) -> bool {
        self.vivid_service.overlay_pointer(x, y, button, modifiers, pressure)
    }

    fn overlay_wheel(
        &self,
        x: f64,
        y: f64,
        scroll: crate::vivid::overlay::ScrollInput,
        modifiers: u32,
    ) -> bool {
        self.vivid_service.overlay_wheel(x, y, scroll, modifiers)
    }

    fn paste_clipboard_media(&mut self) -> bool {
        use crate::clipboard::ClipboardMedia;
        use crate::vivid::file_drop::LocalDropDisposition;

        let Some(media) = self.clipboard.load_media() else {
            return false;
        };
        self.message_buffer.remove_target(FILE_DROP_MESSAGE_TARGET);
        match media {
            ClipboardMedia::Files(paths) => {
                for path in &paths {
                    match self.vivid_service.handle_pasted_file(path) {
                        LocalDropDisposition::NoBinding => {
                            self.paste(&crate::vivid::file_drop::local_paste_text(path), true);
                        },
                        LocalDropDisposition::Offered => {
                            replace_file_drop_message(
                                self.message_buffer,
                                "Copying file to the remote receiver".into(),
                                MessageType::Warning,
                            );
                        },
                        LocalDropDisposition::Rejected(reason) => {
                            replace_file_drop_message(
                                self.message_buffer,
                                reason.into(),
                                MessageType::Error,
                            );
                        },
                    }
                }
                self.message_buffer_changed();
                true
            },
            ClipboardMedia::Image(png) => {
                let name = crate::clipboard::pasted_image_name();
                match self.vivid_service.handle_pasted_bytes(name, png) {
                    // Without a binding there is nothing to copy the pixels to, so the paste falls
                    // back to whatever text the clipboard also carries.
                    LocalDropDisposition::NoBinding => {
                        self.message_buffer_changed();
                        false
                    },
                    LocalDropDisposition::Offered => {
                        replace_file_drop_message(
                            self.message_buffer,
                            "Copying the pasted image to the remote receiver".into(),
                            MessageType::Warning,
                        );
                        self.message_buffer_changed();
                        true
                    },
                    LocalDropDisposition::Rejected(reason) => {
                        replace_file_drop_message(
                            self.message_buffer,
                            reason.into(),
                            MessageType::Error,
                        );
                        self.message_buffer_changed();
                        true
                    },
                }
            },
        }
    }

    #[inline]
    fn write_to_pty<B: Into<Cow<'static, [u8]>>>(&self, val: B) {
        if let Err(error) = self.notifier.notify(val) {
            debug!("Failed to queue PTY write: {error}");
        }
    }

    #[cfg(any(target_os = "macos", windows))]
    fn terminal_input_enabled(&self) -> bool {
        self.vivid_service.terminal_input_enabled()
    }

    #[cfg(any(target_os = "macos", windows))]
    fn terminal_gesture(&self, gesture: crate::terminal::event_loop::TerminalGesture) {
        if let Err(error) = self.notifier.notify_terminal_gesture(gesture) {
            debug!("Failed to queue terminal input: {error}");
        }
    }

    /// Request a redraw.
    #[inline]
    fn mark_dirty(&mut self) {
        *self.dirty = true;
    }

    #[inline]
    fn size_info(&self) -> SizeInfo {
        self.display.size_info
    }

    fn scroll(&mut self, scroll: Scroll) {
        let old_offset = self.terminal.grid().display_offset() as i32;

        self.terminal.scroll_display(scroll);

        self.vivid_service
            .update_visibility(!*self.occluded, self.terminal.grid().display_offset());

        let lines_changed = old_offset - self.terminal.grid().display_offset() as i32;

        // Keep track of manual display offset changes during search.
        if self.search_active() {
            self.search_state.display_offset_delta += lines_changed;
        }

        // Scrolling extends a held text selection, but a scrollbar drag owns the mouse button.
        // A clearing click can leave an empty selection anchor which must not grow during the drag.
        if !self.display.scrollbar.dragging()
            && (self.mouse.left_button_state == ElementState::Pressed
                || self.mouse.right_button_state == ElementState::Pressed)
        {
            let display_offset = self.terminal.grid().display_offset();
            let point = self.mouse.point(&self.size_info(), display_offset);
            self.update_selection(point, self.mouse.cell_side);
        }

        *self.dirty |= lines_changed != 0;
    }

    fn shell_prompt_scroll(&mut self, direction: Direction) {
        if let Some(scroll) = self.terminal.shell_prompt_scroll(direction) {
            self.scroll(scroll);
        }
    }

    fn select_shell_output(&mut self) {
        let point = self.mouse.point(&self.size_info(), self.terminal.grid().display_offset());
        *self.dirty |= self.terminal.select_shell_output(point);
    }

    // Copy text selection.
    fn copy_selection(&mut self, ty: ClipboardType) {
        let text = match self.terminal.selection_to_string().filter(|s| !s.is_empty()) {
            Some(text) => text,
            None => return,
        };

        if ty == ClipboardType::Selection && self.config.selection.save_to_clipboard {
            self.clipboard.store(ClipboardType::Clipboard, text.clone());
        }
        self.clipboard.store(ty, text);
    }

    fn selection_is_empty(&self) -> bool {
        self.terminal.selection.as_ref().is_none_or(Selection::is_empty)
    }

    fn clear_selection(&mut self) {
        // Clear the selection on the terminal.
        let selection = self.terminal.selection.take();
        // Mark the terminal as dirty when selection wasn't empty.
        *self.dirty |= selection.is_some_and(|s| !s.is_empty());
    }

    fn update_selection(&mut self, mut point: Point, side: Side) {
        let mut selection = match self.terminal.selection.take() {
            Some(selection) => selection,
            None => return,
        };

        // Treat motion over message bar like motion over the last line.
        point.line = min(point.line, self.terminal.bottommost_line());

        // Update selection.
        selection.update(point, side);

        self.terminal.selection = Some(selection);
        *self.dirty = true;
    }

    fn start_selection(&mut self, ty: SelectionType, point: Point, side: Side) {
        self.terminal.selection = Some(Selection::new(ty, point, side));
        *self.dirty = true;

        self.copy_selection(ClipboardType::Selection);
    }

    #[inline]
    fn mouse_mode(&self) -> bool {
        self.terminal.mode().intersects(TermMode::MOUSE_MODE)
    }

    #[inline]
    fn mouse_mut(&mut self) -> &mut Mouse {
        self.mouse
    }

    #[inline]
    fn mouse(&self) -> &Mouse {
        self.mouse
    }

    #[inline]
    fn touch_purpose(&mut self) -> &mut TouchPurpose {
        self.touch
    }

    #[inline]
    fn modifiers(&mut self) -> &mut Modifiers {
        self.modifiers
    }

    #[inline]
    fn window(&mut self) -> &mut Window {
        &mut self.display.window
    }

    #[inline]
    fn display(&mut self) -> &mut Display {
        self.display
    }

    #[inline]
    fn terminal(&self) -> &Term<T> {
        self.terminal
    }

    #[inline]
    fn terminal_mut(&mut self) -> &mut Term<T> {
        self.terminal
    }

    fn spawn_new_instance(&mut self) {
        let mut env_args = env::args();
        let program = env_args.next().unwrap();
        let args = crate::daemon::relaunch_arguments(env_args);

        self.spawn_daemon(&program, &args);
    }

    #[cfg(any(target_os = "linux", windows))]
    fn shell_action(&mut self, action: crate::shell::ShellAction) {
        let window_id = self.display.window.id();
        let _ = self.event_proxy.send_event(Event::new(EventType::ShellAction(action), window_id));
    }

    #[cfg(any(target_os = "linux", windows))]
    fn create_new_tab(&mut self) {
        let mut options = WindowOptions::default();
        options.terminal_options.working_directory =
            self.terminal.working_directory().and_then(reported_working_directory);
        #[cfg(not(windows))]
        if options.terminal_options.working_directory.is_none() {
            options.terminal_options.working_directory =
                foreground_process_path(self.master_fd, self.shell_pid).ok();
        }
        self.shell_action(crate::shell::ShellAction::CreateTab(Box::new(options)));
    }

    fn export_scrollback(&self) {
        let _ = self
            .event_proxy
            .send_event(Event::new(EventType::ExportScrollback, self.display.window.id()));
    }

    #[cfg(not(windows))]
    fn create_new_window(&mut self, #[cfg(target_os = "macos")] tabbing_id: Option<String>) {
        let mut options = WindowOptions::default();
        options.terminal_options.working_directory = self
            .terminal
            .working_directory()
            .and_then(reported_working_directory)
            .or_else(|| foreground_process_path(self.master_fd, self.shell_pid).ok());

        #[cfg(target_os = "macos")]
        {
            options.window_tabbing_id = tabbing_id;
        }

        let _ = self.event_proxy.send_event(Event::new(EventType::CreateWindow(options), None));
    }

    #[cfg(windows)]
    fn create_new_window(&mut self) {
        let mut options = WindowOptions::default();
        options.terminal_options.working_directory =
            self.terminal.working_directory().and_then(reported_working_directory);

        let _ = self.event_proxy.send_event(Event::new(EventType::CreateWindow(options), None));
    }

    fn spawn_daemon<I, S>(&self, program: &str, args: I)
    where
        I: IntoIterator<Item = S> + Debug + Copy,
        S: AsRef<OsStr>,
    {
        #[cfg(not(windows))]
        let result = spawn_daemon(
            program,
            args,
            crate::daemon::foreground_process_path(self.master_fd, self.shell_pid).ok(),
        );
        #[cfg(windows)]
        let result = spawn_daemon(program, args);

        match result {
            Ok(_) => debug!(event = "process_spawned"; "Launched configured process"),
            Err(_) => warn!(event = "process_spawn_failed"; "Unable to launch configured process"),
        }
    }

    fn change_font_size(&mut self, delta: f32) {
        // Round to pick integral px steps, since fonts look better on them.
        let new_size = self.display.font_size.as_px().round() + delta;
        self.display.font_size = FontSize::from_px(new_size);
        let font = self.config.font.clone().with_size(self.display.font_size);
        self.display.pending_update.set_font(font);
    }

    fn reset_font_size(&mut self) {
        let scale_factor = self.display.window.scale_factor as f32;
        self.display.font_size = self.config.font.size().scale(scale_factor);
        self.display
            .pending_update
            .set_font(self.config.font.clone().with_size(self.display.font_size));
    }

    fn request_close(&mut self) {
        // The processor owns the process state the confirmation needs.
        let window_id = self.display.window.id();
        let _ = self.event_proxy.send_event(Event::new(EventType::RequestClose, window_id));
    }

    fn terminal_recovery(&mut self) {
        // The prompt belongs to this window. Without its ID the event fell to the broadcast arm,
        // which hands it to every window's input handler, and those ignore it.
        let window_id = self.display.window.id();
        let _ = self
            .event_proxy
            .send_event(Event::new(EventType::Terminal(TerminalEvent::RecoveryPrompt), window_id));
    }

    fn check_for_updates(&self) {
        let _ = self.event_proxy.send_event(Event::new(
            EventType::Update(UpdateEvent::CheckRequested),
            self.display.window.id(),
        ));
    }

    fn install_update(&self) {
        let _ = self.event_proxy.send_event(Event::new(
            EventType::Update(UpdateEvent::InstallRequested),
            self.display.window.id(),
        ));
    }

    #[inline]
    fn pop_message(&mut self) {
        if !self.message_buffer.is_empty() {
            self.message_buffer.pop();
            self.message_buffer_changed();
        }
    }

    #[inline]
    fn start_search(&mut self, direction: Direction) {
        // Only create new history entry if the previous regex wasn't empty.
        if self.search_state.history.front().is_none_or(|regex| !regex.is_empty()) {
            self.search_state.history.push_front(String::new());
            self.search_state.history.truncate(MAX_SEARCH_HISTORY_SIZE);
        }

        self.search_state.history_index = Some(0);
        self.search_state.direction = direction;
        self.search_state.focused_match = None;

        // Store original search position as origin and reset location.
        let viewport_top = Line(-(self.terminal.grid().display_offset() as i32)) - 1;
        let viewport_bottom = viewport_top + self.terminal.bottommost_line();
        let last_column = self.terminal.last_column();
        self.search_state.origin = match direction {
            Direction::Right => Point::new(viewport_top, Column(0)),
            Direction::Left => Point::new(viewport_bottom, last_column),
        };

        self.display.damage_tracker.frame().mark_fully_damaged();
        self.display.pending_update.dirty = true;
    }

    #[inline]
    fn confirm_search(&mut self) {
        if let Some(focused_match) = &self.search_state.focused_match {
            // Create a selection for the focused match.
            let start = *focused_match.start();
            let end = *focused_match.end();
            self.start_selection(SelectionType::Simple, start, Side::Left);
            self.update_selection(end, Side::Right);
            self.copy_selection(ClipboardType::Selection);
        }

        self.search_state.dfas = None;

        self.exit_search();
    }

    #[inline]
    fn cancel_search(&mut self) {
        self.search_state.dfas = None;
        self.exit_search();
    }

    #[inline]
    fn search_input(&mut self, c: char) {
        match self.search_state.history_index {
            Some(0) => (),
            // When currently in history, replace active regex with history on change.
            Some(index) => {
                self.search_state.history[0] = self.search_state.history[index].clone();
                self.search_state.history_index = Some(0);
            },
            None => return,
        }
        let regex = &mut self.search_state.history[0];

        match c {
            // Handle backspace/ctrl+h.
            '\x08' | '\x7f' => {
                let _ = regex.pop();
            },
            // Add ascii and unicode text.
            ' '..='~' | '\u{a0}'..='\u{10ffff}' => regex.push(c),
            // Ignore non-printable characters.
            _ => return,
        }

        // Clear selection so it does not obstruct any matches.
        self.terminal.selection = None;

        self.update_search();
    }

    #[inline]
    fn search_pop_word(&mut self) {
        if let Some(regex) = self.search_state.regex_mut() {
            *regex = regex.trim_end().to_owned();
            regex.truncate(regex.rfind(' ').map_or(0, |i| i + 1));
            self.update_search();
        }
    }

    /// Go to the previous regex in the search history.
    #[inline]
    fn search_history_previous(&mut self) {
        let index = match &mut self.search_state.history_index {
            None => return,
            Some(index) if *index + 1 >= self.search_state.history.len() => return,
            Some(index) => index,
        };

        *index += 1;
        self.update_search();
    }

    /// Go to the previous regex in the search history.
    #[inline]
    fn search_history_next(&mut self) {
        let index = match &mut self.search_state.history_index {
            Some(0) | None => return,
            Some(index) => index,
        };

        *index -= 1;
        self.update_search();
    }

    #[inline]
    fn advance_search_origin(&mut self, direction: Direction) {
        // Use focused match as new search origin if available.
        if let Some(focused_match) = &self.search_state.focused_match {
            let new_origin = match direction {
                Direction::Right => focused_match.end().add(self.terminal, Boundary::None, 1),
                Direction::Left => focused_match.start().sub(self.terminal, Boundary::None, 1),
            };

            self.terminal.scroll_to_point(new_origin);

            self.search_state.display_offset_delta = 0;
            self.search_state.origin = new_origin;
        }

        // Search for the next match using the supplied direction.
        let search_direction = mem::replace(&mut self.search_state.direction, direction);
        self.goto_match(None);
        self.search_state.direction = search_direction;

        // If we found a match, we set the search origin right in front of it to make sure that
        // after modifications to the regex the search is started without moving the focused match
        // around.
        let focused_match = match &self.search_state.focused_match {
            Some(focused_match) => focused_match,
            None => return,
        };

        // Set new origin to the left/right of the match, depending on search direction.
        let new_origin = match self.search_state.direction {
            Direction::Right => *focused_match.start(),
            Direction::Left => *focused_match.end(),
        };

        // Store the search origin with display offset by checking how far we need to scroll to it.
        let old_display_offset = self.terminal.grid().display_offset() as i32;
        self.terminal.scroll_to_point(new_origin);
        let new_display_offset = self.terminal.grid().display_offset() as i32;
        self.search_state.display_offset_delta = new_display_offset - old_display_offset;

        // Store origin and scroll back to the match.
        self.terminal.scroll_display(Scroll::Delta(-self.search_state.display_offset_delta));
        self.search_state.origin = new_origin;
    }

    #[inline]
    fn search_direction(&self) -> Direction {
        self.search_state.direction
    }

    #[inline]
    fn search_active(&self) -> bool {
        self.search_state.history_index.is_some()
    }

    /// Handle keyboard typing start.
    ///
    /// This will temporarily disable some features like terminal cursor blinking or the mouse
    /// cursor.
    ///
    /// All features are re-enabled again automatically.
    #[inline]
    fn on_typing_start(&mut self) {
        // Disable cursor blinking.
        let timer_id = TimerId::new(Topic::BlinkCursor, self.display.window.id());
        if self.scheduler.unschedule(timer_id).is_some() {
            self.schedule_blinking();

            // Mark the cursor as visible and queue redraw if the cursor was hidden.
            if mem::take(&mut self.display.cursor_hidden) {
                *self.dirty = true;
            }
        } else if *self.cursor_blink_timed_out {
            self.update_cursor_blinking();
        }

        // Hide mouse cursor.
        if self.config.mouse.hide_when_typing && self.display.window.mouse_visible() {
            self.display.window.set_mouse_visible(false);

            // Request hint highlights update, since the mouse may have been hovering a hint.
            self.mouse.hint_highlight_dirty = true
        }
    }

    /// Process a new character for keyboard hints.
    fn hint_input(&mut self, c: char) {
        if let Some(hint) = self.display.hint_state.keyboard_input(self.terminal, c) {
            self.mouse.block_hint_launcher = false;
            self.trigger_hint(&hint);
        }
        *self.dirty = true;
    }

    /// Trigger a hint action.
    fn trigger_hint(&mut self, hint: &HintMatch) {
        if self.mouse.block_hint_launcher {
            return;
        }

        let hint_bounds = hint.bounds();
        let text = match hint.text(self.terminal) {
            Some(text) => text,
            None => return,
        };

        match &hint.action() {
            action @ (HintAction::Command(_) | HintAction::Action(HintInternalAction::Open)) => {
                let directory = self.terminal.reported_directory();
                let Some(argument) =
                    hint_launch_argument(&text, hint.hyperlink().is_some(), directory)
                else {
                    return;
                };
                if let HintAction::Command(command) = action {
                    let mut args =
                        command.args().iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
                    args.push(argument);
                    self.spawn_daemon(command.program(), &args);
                } else {
                    self.open_default_hint(&argument);
                }
            },
            // Copy the text to the clipboard.
            HintAction::Action(HintInternalAction::Copy) => {
                self.clipboard.store(ClipboardType::Clipboard, text);
            },
            // Write the text to the PTY/search.
            HintAction::Action(HintInternalAction::Paste) => self.paste(&text, true),
            // Select the text.
            HintAction::Action(HintInternalAction::Select) => {
                self.start_selection(SelectionType::Simple, *hint_bounds.start(), Side::Left);
                self.update_selection(*hint_bounds.end(), Side::Right);
                self.copy_selection(ClipboardType::Selection);
            },
        }
    }

    /// Handle beginning of terminal text input.
    fn on_terminal_input_start(&mut self) {
        self.on_typing_start();
        self.clear_selection();

        if self.terminal().grid().display_offset() != 0 {
            self.scroll(Scroll::Bottom);
        }
    }

    fn paste_clipboard_text(&mut self, text: &str) {
        // Only text bound for the PTY can run anything: the palette, search, and a focused
        // overlay each take a paste as plain input.
        let reaches_pty = self.display.command_palette().is_none()
            && self.display.clipboard_prompt().is_none()
            && !self.search_active()
            && !self.vivid_service.overlay_focused();
        if reaches_pty
            && self.config.terminal.paste_protection
            && !self.terminal.mode().contains(TermMode::BRACKETED_PASTE)
            && clipboard_prompt::is_unsafe_paste(text)
        {
            let prompt = ClipboardPrompt::new(clipboard_prompt::Request::Paste(text.to_owned()));
            self.display.open_clipboard_prompt(prompt);
            *self.dirty = true;
            return;
        }
        self.paste(text, true);
    }

    fn answer_clipboard_prompt(&mut self, confirm: bool) {
        let Some(prompt) = self.display.close_clipboard_prompt() else { return };
        *self.dirty = true;
        if !confirm {
            return;
        }
        match prompt.into_request() {
            clipboard_prompt::Request::Paste(text) => self.paste(&text, true),
            clipboard_prompt::Request::Read { text, reply, .. }
                if self.terminal.is_focused
                    && self.config.terminal.osc52.0.read != ClipboardAccess::Deny =>
            {
                self.write_to_pty(reply(&text).into_bytes());
            },
            clipboard_prompt::Request::Write { targets, text }
                if self.terminal.is_focused
                    && self.config.terminal.osc52.0.write != ClipboardAccess::Deny =>
            {
                self.store_osc52(&targets, text);
            },
            clipboard_prompt::Request::Read { .. } | clipboard_prompt::Request::Write { .. } => (),
        }
    }

    /// Paste a text into the terminal.
    fn paste(&mut self, text: &str, bracketed: bool) {
        // Nothing is typed behind a clipboard prompt; it is answered with keys, not text.
        if self.display.clipboard_prompt().is_some() {
            return;
        }
        // Pasted text and IME commits go to the open command palette's query, never the PTY.
        if let Some(palette) = self.display.command_palette_mut() {
            palette.insert(text);
            *self.dirty = true;
            return;
        }
        if !self.search_active()
            && self.overlay_keyboard(vivid_protocol::overlay::Event::Text(text.to_owned()), false)
        {
            return;
        }
        if self.search_active() {
            for c in text.chars() {
                self.search_input(c);
            }
        } else {
            self.on_terminal_input_start();
            let payload = if bracketed {
                input::encode_paste(text, self.terminal.mode().contains(TermMode::BRACKETED_PASTE))
            } else {
                // Single-character IME commits are literal input.
                text.as_bytes().to_vec()
            };
            #[cfg(any(target_os = "macos", windows))]
            if self.terminal_input_enabled() {
                use crate::terminal::event_loop::TerminalGesture;
                let gesture = if bracketed {
                    TerminalGesture::paste(text.to_owned(), payload)
                } else {
                    TerminalGesture::text(text.to_owned(), payload)
                };
                self.terminal_gesture(gesture);
                return;
            }
            self.write_to_pty(payload);
        }
    }

    fn message(&self) -> Option<&Message> {
        self.message_buffer.message()
    }

    fn config(&self) -> &UiConfig {
        self.config
    }

    #[cfg(target_os = "macos")]
    fn event_loop(&self) -> Option<&ActiveEventLoop> {
        self.event_loop
    }

    fn clipboard_mut(&mut self) -> &mut Clipboard {
        self.clipboard
    }

    fn scheduler_mut(&mut self) -> &mut Scheduler {
        self.scheduler
    }
}

impl<'a, N: Notify + 'a, T: EventListener> ActionContext<'a, N, T> {
    fn open_default_hint(&self, target: &OsStr) {
        #[cfg(target_os = "macos")]
        self.spawn_daemon("open", [target]);

        #[cfg(not(any(target_os = "macos", windows)))]
        self.spawn_daemon("xdg-open", [target]);

        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use std::ptr::null;
            use windows_sys::Win32::UI::Shell::ShellExecuteW;
            use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

            let target = target.encode_wide().chain([0]).collect::<Vec<_>>();
            // SAFETY: target is a NUL-terminated UTF-16 buffer valid for the call; the other
            // pointer arguments are optional and null. The path is passed directly to the shell.
            let result = unsafe {
                ShellExecuteW(
                    std::ptr::null_mut(),
                    null(),
                    target.as_ptr(),
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                )
            };
            if result as isize <= 32 {
                warn!("Unable to open terminal hint");
            }
        }
    }

    fn store_osc52(&mut self, targets: &[crate::terminal::osc52::Target], text: String) {
        use crate::terminal::osc52::Target;

        let shared: Arc<str> = text.into();
        for &target in targets {
            match target {
                Target::Native(clipboard) => self.clipboard.store(clipboard, shared.as_ref()),
                Target::Buffer(index) => self.terminal.set_osc52_buffer(index, Arc::clone(&shared)),
            }
        }
    }

    fn load_osc52(&mut self, targets: &[crate::terminal::osc52::Target]) -> (String, String) {
        use crate::terminal::osc52::{MAX_TEXT_BYTES, Target};

        for &target in targets {
            let text = match target {
                Target::Native(clipboard) => self.clipboard.load(clipboard),
                Target::Buffer(index) => self.terminal.osc52_buffer(index),
            };
            if let Some(text) = text.filter(|text| !text.is_empty() && text.len() <= MAX_TEXT_BYTES)
            {
                return (target.name(), text);
            }
        }
        (targets.first().map_or_else(|| "selection".into(), |target| target.name()), String::new())
    }

    /// Ask the user about a program's OSC 52 request.
    ///
    /// A request arriving while another prompt waits is dropped as if denied, so a program
    /// repeating OSC 52 gets one prompt rather than a queue of them.
    fn ask_clipboard(&mut self, request: clipboard_prompt::Request) {
        if self.display.open_clipboard_prompt(ClipboardPrompt::new(request)) {
            *self.dirty = true;
        } else {
            debug!("Dropped an OSC 52 request while a clipboard prompt is open");
        }
    }

    /// Recalculate the footer geometry and restart any warning dismissal timer.
    fn message_buffer_changed(&mut self) {
        self.display.pending_update.dirty = true;
        *self.dirty = true;
        schedule_message_timeout(
            self.message_buffer,
            self.config,
            self.scheduler,
            self.display.window.id(),
        );
    }

    fn update_search(&mut self) {
        let regex = match self.search_state.regex() {
            Some(regex) => regex,
            None => return,
        };

        // Hide cursor while typing into the search bar.
        if self.config.mouse.hide_when_typing {
            self.display.window.set_mouse_visible(false);
        }

        if regex.is_empty() {
            // Stop search if there's nothing to search for.
            self.search_reset_state();
            self.search_state.dfas = None;
        } else {
            // Create search dfas for the new regex string.
            self.search_state.dfas = RegexSearch::new(regex).ok();

            // Update search highlighting.
            self.goto_match(MAX_SEARCH_WHILE_TYPING);
        }

        *self.dirty = true;
    }

    /// Reset terminal to the state before search was started.
    fn search_reset_state(&mut self) {
        // Unschedule pending timers.
        let timer_id = TimerId::new(Topic::DelayedSearch, self.display.window.id());
        self.scheduler.unschedule(timer_id);

        // Clear focused match.
        self.search_state.focused_match = None;

        self.search_state.display_offset_delta = 0;
    }

    /// Jump to the first regex match from the search origin.
    fn goto_match(&mut self, mut limit: Option<usize>) {
        let dfas = match &mut self.search_state.dfas {
            Some(dfas) => dfas,
            None => return,
        };

        // Limit search only when enough lines are available to run into the limit.
        limit = limit.filter(|&limit| limit <= self.terminal.total_lines());

        // Jump to the next match.
        let direction = self.search_state.direction;
        let clamped_origin = self.search_state.origin.grid_clamp(self.terminal, Boundary::Grid);
        match self.terminal.search_next(dfas, clamped_origin, direction, Side::Left, limit) {
            Some(regex_match) => {
                let old_offset = self.terminal.grid().display_offset() as i32;

                self.terminal.scroll_to_point(*regex_match.start());

                // Update the focused match.
                self.search_state.focused_match = Some(regex_match);

                // Store number of lines the viewport had to be moved.
                let display_offset = self.terminal.grid().display_offset();
                self.search_state.display_offset_delta += old_offset - display_offset as i32;

                // Since we found a result, we require no delayed re-search.
                let timer_id = TimerId::new(Topic::DelayedSearch, self.display.window.id());
                self.scheduler.unschedule(timer_id);
            },
            // Reset viewport only when we know there is no match, to prevent unnecessary jumping.
            None if limit.is_none() => self.search_reset_state(),
            None => {
                // Schedule delayed search if we ran into our search limit.
                let timer_id = TimerId::new(Topic::DelayedSearch, self.display.window.id());
                if !self.scheduler.scheduled(timer_id) {
                    let event = Event::new(EventType::SearchNext, self.display.window.id());
                    self.scheduler.schedule(event, TYPING_SEARCH_DELAY, false, timer_id);
                }

                // Clear focused match.
                self.search_state.focused_match = None;
            },
        }

        *self.dirty = true;
    }

    /// Cleanup the search state.
    fn exit_search(&mut self) {
        self.display.damage_tracker.frame().mark_fully_damaged();
        self.display.pending_update.dirty = true;
        self.search_state.history_index = None;

        // Clear focused match.
        self.search_state.focused_match = None;
    }

    /// Update the cursor blinking state.
    fn update_cursor_blinking(&mut self) {
        // Get config cursor style.
        let cursor_style = self.config.cursor.style;

        // Check terminal cursor style.
        let terminal_blinking = self.terminal.cursor_style().blinking;
        let mut blinking = cursor_style.blinking_override().unwrap_or(terminal_blinking);
        blinking &= self.terminal().mode().contains(TermMode::SHOW_CURSOR)
            && self.display().ime.preedit().is_none();

        // Update cursor blinking state.
        let window_id = self.display.window.id();
        self.scheduler.unschedule(TimerId::new(Topic::BlinkCursor, window_id));
        self.scheduler.unschedule(TimerId::new(Topic::BlinkTimeout, window_id));

        // Reset blinking timeout.
        *self.cursor_blink_timed_out = false;

        if blinking && self.terminal.is_focused {
            self.schedule_blinking();
            self.schedule_blinking_timeout();
        } else {
            self.display.cursor_hidden = false;
            *self.dirty = true;
        }
    }

    fn schedule_blinking(&mut self) {
        let window_id = self.display.window.id();
        let timer_id = TimerId::new(Topic::BlinkCursor, window_id);
        let event = Event::new(EventType::BlinkCursor, window_id);
        let blinking_interval = Duration::from_millis(self.config.cursor.blink_interval());
        self.scheduler.schedule(event, blinking_interval, true, timer_id);
    }

    fn schedule_blinking_timeout(&mut self) {
        let blinking_timeout = self.config.cursor.blink_timeout();
        if blinking_timeout == Duration::ZERO {
            return;
        }

        let window_id = self.display.window.id();
        let event = Event::new(EventType::BlinkCursorTimeout, window_id);
        let timer_id = TimerId::new(Topic::BlinkTimeout, window_id);

        self.scheduler.schedule(event, blinking_timeout, false, timer_id);
    }
}

/// Identified purpose of the touch input.
#[derive(Default, Debug)]
pub enum TouchPurpose {
    #[default]
    /// No active value or behavior for this variant.
    None,
    /// A touch selection gesture.
    Select(TouchEvent),
    /// Change the visible scrollback offset.
    Scroll(TouchEvent),
    /// An active two-contact zoom gesture.
    Zoom(TouchZoom),
    /// One contact awaiting a second zoom contact.
    ZoomPendingSlot(TouchEvent),
    /// A possible touch tap.
    Tap(TouchEvent),
    /// Contacts that cannot form a supported gesture.
    Invalid(HashSet<u64, RandomState>),
}

/// Touch zooming state.
#[derive(Debug)]
pub struct TouchZoom {
    slots: (TouchEvent, TouchEvent),
    fractions: f32,
}

impl TouchZoom {
    /// Initialize a two-contact zoom gesture.
    pub fn new(slots: (TouchEvent, TouchEvent)) -> Self {
        Self { slots, fractions: Default::default() }
    }

    /// Get slot distance change since last update.
    pub fn font_delta(&mut self, slot: TouchEvent) -> f32 {
        let old_distance = self.distance();

        // Update touch slots.
        if slot.id == self.slots.0.id {
            self.slots.0 = slot;
        } else {
            self.slots.1 = slot;
        }

        // Calculate font change in `FONT_SIZE_STEP` increments.
        let delta = (self.distance() - old_distance) * TOUCH_ZOOM_FACTOR + self.fractions;
        let font_delta = (delta.abs() / FONT_SIZE_STEP).floor() * FONT_SIZE_STEP * delta.signum();
        self.fractions = delta - font_delta;

        font_delta
    }

    /// Get active touch slots.
    pub fn slots(&self) -> (TouchEvent, TouchEvent) {
        self.slots
    }

    /// Calculate distance between slots.
    fn distance(&self) -> f32 {
        let delta_x = self.slots.0.location.x - self.slots.1.location.x;
        let delta_y = self.slots.0.location.y - self.slots.1.location.y;
        delta_x.hypot(delta_y) as f32
    }
}

/// State of the mouse.
#[derive(Debug)]
pub struct Mouse {
    /// Current left mouse-button state.
    pub left_button_state: ElementState,
    /// Current middle mouse-button state.
    pub middle_button_state: ElementState,
    /// Current right mouse-button state.
    pub right_button_state: ElementState,
    /// Instant of the previous mouse click.
    pub last_click_timestamp: Instant,
    /// Button used for the previous click.
    pub last_click_button: MouseButton,
    /// Grid position of the previous click.
    pub last_click_point: Option<Point>,
    /// Current click-count classification.
    pub click_state: ClickState,
    /// Fractional scroll input awaiting a whole step.
    pub accumulated_scroll: AccumulatedScroll,
    /// Side of the grid cell under the pointer.
    pub cell_side: Side,
    /// The mouse-reporting application yielded this left-button gesture to a hint.
    pub(crate) pressed_hint: Option<HintMatch>,
    /// Suppress hint activation during an active selection gesture.
    pub block_hint_launcher: bool,
    /// Whether pointer movement requires hint highlighting to be recomputed.
    pub hint_highlight_dirty: bool,
    /// Whether the pointer lies inside terminal text bounds.
    pub inside_text_area: bool,
    /// Horizontal coordinate.
    pub x: usize,
    /// Vertical coordinate.
    pub y: usize,
}

impl Default for Mouse {
    fn default() -> Mouse {
        Mouse {
            last_click_timestamp: Instant::now(),
            last_click_button: MouseButton::Left,
            last_click_point: None,
            left_button_state: ElementState::Released,
            middle_button_state: ElementState::Released,
            right_button_state: ElementState::Released,
            click_state: ClickState::None,
            cell_side: Side::Left,
            hint_highlight_dirty: Default::default(),
            pressed_hint: None,
            block_hint_launcher: Default::default(),
            inside_text_area: Default::default(),
            accumulated_scroll: Default::default(),
            x: Default::default(),
            y: Default::default(),
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
/// Mouse click count used for selection gestures.
pub enum ClickState {
    /// No active value or behavior for this variant.
    None,
    /// A single mouse click.
    Click,
    /// Two consecutive mouse clicks.
    DoubleClick,
    /// Three consecutive mouse clicks.
    TripleClick,
}

impl Mouse {
    /// Convert mouse pixel coordinates to viewport point.
    ///
    /// If the coordinates are outside of the terminal grid, like positions inside the padding, the
    /// coordinates will be clamped to the closest grid coordinates.
    #[inline]
    pub fn point(&self, size: &SizeInfo, display_offset: usize) -> Point {
        let col = self.x.saturating_sub(size.padding_x() as usize) / (size.cell_width() as usize);
        let col = min(Column(col), size.last_column());

        let line = self.y.saturating_sub(size.padding_y() as usize) / (size.cell_height() as usize);
        let line = min(line, size.bottommost_line().0 as usize);

        term::viewport_to_point(display_offset, Point::new(line, col))
    }
}

/// The amount of scroll accumulated from the pointer events.
#[derive(Default, Debug)]
pub struct AccumulatedScroll {
    /// Scroll we should perform along `x` axis.
    pub x: f64,

    /// Scroll we should perform along `y` axis.
    pub y: f64,
}

impl input::Processor<EventProxy, ActionContext<'_, Notifier, EventProxy>> {
    /// Handle events from winit.
    pub fn handle_event(&mut self, event: WinitEvent<Event>) {
        match event {
            WinitEvent::UserEvent(Event { payload, .. }) => match payload {
                #[cfg(target_os = "macos")]
                EventType::MacOsMenu(command) => self.execute_action(&menu_action(command)),
                EventType::VividFileDropPaste => {
                    let pastes = self.ctx.vivid_service.take_file_drop_pastes();
                    if !pastes.is_empty() {
                        // The typed path is the completion feedback, so retire the transfer
                        // notice rather than leaving it to expire on its own.
                        self.ctx.message_buffer.remove_target(FILE_DROP_MESSAGE_TARGET);
                        self.ctx.message_buffer_changed();
                    }
                    for text in &pastes {
                        // Bracketed, exactly like the local no-binding drop fallback.
                        self.ctx.paste(text, true);
                    }
                },
                EventType::SearchNext => self.ctx.goto_match(None),
                EventType::Scroll(scroll) => self.ctx.scroll(scroll),
                EventType::BlinkCursor => {
                    // Only change state when timeout isn't reached, since we could get
                    // BlinkCursor and BlinkCursorTimeout events at the same time.
                    if !*self.ctx.cursor_blink_timed_out {
                        self.ctx.display.cursor_hidden ^= true;
                        *self.ctx.dirty = true;
                    }
                },
                EventType::BlinkText => *self.ctx.dirty = true,
                EventType::BlinkCursorTimeout => {
                    // Disable blinking after timeout reached.
                    let timer_id = TimerId::new(Topic::BlinkCursor, self.ctx.display.window.id());
                    self.ctx.scheduler.unschedule(timer_id);
                    *self.ctx.cursor_blink_timed_out = true;
                    self.ctx.display.cursor_hidden = false;
                    *self.ctx.dirty = true;
                },
                // Add message only if it's not already queued.
                EventType::Message(message) if !self.ctx.message_buffer.is_queued(&message) => {
                    self.ctx.message_buffer.push(message);
                    self.ctx.message_buffer_changed();
                },
                EventType::MessageTimeout(message)
                    if message.ty() == MessageType::Warning
                        && self.ctx.message_buffer.message() == Some(&message) =>
                {
                    self.ctx.message_buffer.pop();
                    self.ctx.message_buffer_changed();
                },
                EventType::Terminal(event) => match event {
                    TerminalEvent::Title(title) => {
                        if !self.ctx.preserve_title && self.ctx.config.window.dynamic_title {
                            self.ctx.window().set_title(title);
                        }
                    },
                    TerminalEvent::ResetTitle => {
                        let window_config = &self.ctx.config.window;
                        if !self.ctx.preserve_title && window_config.dynamic_title {
                            self.ctx.display.window.set_title(window_config.identity.title.clone());
                        }
                    },
                    // The reported directory lives on the terminal; the IPC processor already
                    // emitted `directory_changed` before dropping the event.
                    TerminalEvent::WorkingDirectory { .. } => (),
                    // Shell markers fold into per-window automation state; the IPC
                    // processor already applied the marker before dropping the event.
                    TerminalEvent::ShellIntegration(_) => (),
                    // Progress is applied by the processor, which also announces it.
                    TerminalEvent::Progress(_) => (),
                    TerminalEvent::Bell => {
                        // Set window urgency hint when window is not focused.
                        let focused = self.ctx.terminal.is_focused;
                        if self.ctx.terminal.mode().contains(TermMode::URGENCY_HINTS) {
                            self.ctx.window().request_bell_attention(focused);
                        }

                        // Ring visual bell.
                        self.ctx.display.visual_bell.ring();

                        // Execute bell command.
                        if let Some(bell_command) = &self.ctx.config.bell.command
                            && self
                                .ctx
                                .prev_bell_cmd
                                .is_none_or(|i| i.elapsed() >= BELL_CMD_COOLDOWN)
                        {
                            self.ctx.spawn_daemon(bell_command.program(), bell_command.args());

                            *self.ctx.prev_bell_cmd = Some(Instant::now());
                        }
                    },
                    TerminalEvent::DesktopNotification(_) => (),
                    TerminalEvent::VividMarker { marker, line, column, alternate } => {
                        self.ctx
                            .vivid_service
                            .handle_terminal_marker(&marker, line, column, alternate);
                        self.ctx.mark_dirty();
                    },
                    TerminalEvent::VividGridScroll { origin, end, lines, history_size } => {
                        self.ctx.vivid_service.handle_grid_scroll(origin, end, lines, history_size);
                        self.ctx.mark_dirty();
                    },
                    TerminalEvent::VividClear => {
                        self.ctx.vivid_service.handle_terminal_clear();
                        self.ctx.mark_dirty();
                    },
                    TerminalEvent::VividScreenSwap { alternate } => {
                        self.ctx.vivid_service.handle_screen_swap(alternate);
                        self.ctx.vivid_service.update_visibility(
                            !*self.ctx.occluded,
                            self.ctx.terminal.grid().display_offset(),
                        );
                        self.ctx.mark_dirty();
                    },
                    TerminalEvent::ClipboardStore(targets, text)
                        if self.ctx.terminal.is_focused =>
                    {
                        let targets = targets.resolve(self.ctx.clipboard.has_selection());
                        match self.ctx.config.terminal.osc52.0.write {
                            ClipboardAccess::Allow => self.ctx.store_osc52(&targets, text),
                            ClipboardAccess::Ask => {
                                self.ctx.ask_clipboard(clipboard_prompt::Request::Write {
                                    targets: targets.into_vec(),
                                    text,
                                })
                            },
                            ClipboardAccess::Deny => (),
                        }
                    },
                    TerminalEvent::ClipboardLoad(targets, reply)
                        if self.ctx.terminal.is_focused =>
                    {
                        let access = self.ctx.config.terminal.osc52.0.read;
                        if access != ClipboardAccess::Deny {
                            let targets = targets.resolve(self.ctx.clipboard.has_selection());
                            let (source, text) = self.ctx.load_osc52(&targets);
                            if access == ClipboardAccess::Ask {
                                self.ctx.ask_clipboard(clipboard_prompt::Request::Read {
                                    source,
                                    text,
                                    reply,
                                });
                            } else {
                                self.ctx.write_to_pty(reply(&text).into_bytes());
                            }
                        }
                    },
                    // An unfocused terminal neither reads nor sets a selection.
                    TerminalEvent::ClipboardStore(..) | TerminalEvent::ClipboardLoad(..) => (),
                    TerminalEvent::ColorRequest(index, format) => {
                        let color = match self.ctx.terminal().colors()[index] {
                            Some(color) => Rgb(color),
                            // Ignore cursor color requests unless it was changed.
                            None if index == NamedColor::Cursor as usize => return,
                            None => self.ctx.display.colors[index],
                        };
                        self.ctx.write_to_pty(format(color.0).into_bytes());
                    },
                    TerminalEvent::ColorReport(format) => {
                        let text = format(&|index| self.ctx.display.colors[index].0);
                        self.ctx.write_to_pty(text.into_bytes());
                    },
                    TerminalEvent::TextAreaSizeRequest(format) => {
                        let text = format(self.ctx.size_info().into());
                        self.ctx.write_to_pty(text.into_bytes());
                    },
                    TerminalEvent::PtyWrite(text) => self.ctx.write_to_pty(text.into_bytes()),
                    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                    TerminalEvent::PtyWriteRefused(_) => {},

                    TerminalEvent::MouseCursorDirty => self.reset_mouse_cursor(),
                    TerminalEvent::CursorBlinkingChange => self.ctx.update_cursor_blinking(),
                    TerminalEvent::Exit | TerminalEvent::ChildExit(_) | TerminalEvent::Wakeup => (),
                    #[cfg(any(unix, windows))]
                    TerminalEvent::PtyOutput { .. }
                    | TerminalEvent::PtyWriteComplete(_)
                    | TerminalEvent::PtyResizeComplete(_)
                    | TerminalEvent::ClientResetComplete(_)
                    | TerminalEvent::ClientFault(_)
                    | TerminalEvent::RecoveryPrompt => (),
                },
                #[cfg(any(unix, windows))]
                EventType::IpcRequest(_)
                | EventType::IpcConnect(_)
                | EventType::IpcDisconnect(_)
                | EventType::ScreenshotReadback
                | EventType::ScreenshotComplete
                | EventType::AutomationTick
                | EventType::Shutdown => (),
                EventType::Message(_)
                | EventType::Update(_)
                | EventType::MessageTimeout(_)
                | EventType::ProgressTimeout
                | EventType::RequestClose
                | EventType::ConfigReload(_)
                | EventType::ExportScrollback
                | EventType::ScrollbackReady(_)
                | EventType::CreateWindow(_)
                | EventType::NotificationActivated
                | EventType::Frame
                | EventType::RendererRecovery
                | EventType::HiddenRelease
                | EventType::HostWakeup
                | EventType::VividResizeSettled(_) => (),
                #[cfg(any(target_os = "macos", windows))]
                EventType::LatencySensitiveFrame => (),
                #[cfg(windows)]
                EventType::TerminalVividBatch => (),
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                EventType::ShellAction(_) => (),
                EventType::VividFrame => (),
            },
            WinitEvent::WindowEvent { event, .. } => {
                match event {
                    WindowEvent::CloseRequested => {
                        // User asked to close the window, so no need to hold it.
                        self.ctx.window().hold = false;
                        self.ctx.terminal.exit();
                    },
                    WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                        let old_scale_factor =
                            mem::replace(&mut self.ctx.window().scale_factor, scale_factor);

                        let display_update_pending = &mut self.ctx.display.pending_update;

                        // Rescale font size for the new factor.
                        self.ctx.display.font_size = crate::display::rescale_font_size(
                            self.ctx.display.font_size,
                            old_scale_factor,
                            scale_factor,
                        );

                        let font = self.ctx.config.font.clone();
                        display_update_pending.set_font(font.with_size(self.ctx.display.font_size));
                    },
                    WindowEvent::Resized(size) => {
                        self.ctx.display.pending_update.set_dimensions(size);
                    },
                    WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                        self.key_input(event);
                    },
                    WindowEvent::ModifiersChanged(modifiers) => self.modifiers_input(modifiers),
                    WindowEvent::MouseInput { state, button, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_input(state, button);
                    },
                    WindowEvent::CursorMoved { position, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_moved(position);
                    },
                    WindowEvent::MouseWheel { delta, phase, .. } => {
                        self.ctx.window().set_mouse_visible(true);
                        self.mouse_wheel_input(delta, phase);
                    },
                    WindowEvent::Touch(touch) => self.touch(touch),
                    WindowEvent::Focused(is_focused) => {
                        self.ctx.vivid_service.set_desktop_input_focus(is_focused);
                        self.ctx.vivid_service.overlay_focus(is_focused);
                        self.ctx.terminal.is_focused = is_focused;

                        // When the unfocused hollow is used we must redraw on focus change.
                        if self.ctx.config.cursor.unfocused_hollow {
                            *self.ctx.dirty = true;
                        }

                        // Reset the urgency hint when gaining focus.
                        if is_focused {
                            self.ctx.window().set_urgent(false);
                        }

                        self.ctx.update_cursor_blinking();
                        self.on_focus_change(is_focused);

                        // Ensure IME is disabled while unfocused.
                        self.ctx.window().set_ime_inhibitor(ImeInhibitor::FOCUS, !is_focused);
                    },
                    WindowEvent::Occluded(occluded) => {
                        *self.ctx.occluded = occluded;
                        self.ctx.vivid_service.update_visibility(
                            !occluded,
                            self.ctx.terminal.grid().display_offset(),
                        );

                        // A hidden window keeps a full swapchain and a set of window-sized
                        // compositing targets it cannot use. Give them back once it is clear the
                        // window is staying hidden, rather than on every flicker of occlusion.
                        let timer_id =
                            TimerId::new(Topic::HiddenRelease, self.ctx.display.window.id());
                        self.ctx.scheduler.unschedule(timer_id);
                        if occluded {
                            self.ctx.scheduler.schedule(
                                Event::new(EventType::HiddenRelease, self.ctx.display.window.id()),
                                HIDDEN_RELEASE_DELAY,
                                false,
                                timer_id,
                            );
                        }
                    },
                    WindowEvent::DroppedFile(path) => {
                        // A drop supersedes the hover overlay. Leaving it at the front of the
                        // queue hides transfer and rejection state behind stale text.
                        self.ctx.message_buffer.remove_target(FILE_DROP_MESSAGE_TARGET);
                        let size = self.ctx.size_info();
                        let display_offset = self.ctx.terminal.grid().display_offset();
                        match self.ctx.vivid_service.handle_file_drop(
                            &path,
                            self.ctx.mouse.x,
                            self.ctx.mouse.y,
                            &size,
                            display_offset,
                        ) {
                            crate::vivid::file_drop::LocalDropDisposition::NoBinding => {
                                self.ctx
                                    .paste(&crate::vivid::file_drop::local_paste_text(&path), true);
                            },
                            crate::vivid::file_drop::LocalDropDisposition::Offered => {
                                replace_file_drop_message(
                                    self.ctx.message_buffer,
                                    "Copying file to the remote receiver".into(),
                                    MessageType::Warning,
                                );
                            },
                            crate::vivid::file_drop::LocalDropDisposition::Rejected(reason) => {
                                replace_file_drop_message(
                                    self.ctx.message_buffer,
                                    reason.into(),
                                    MessageType::Error,
                                );
                            },
                        }
                        self.ctx.message_buffer_changed();
                    },
                    WindowEvent::HoveredFile(_) => {
                        let size = self.ctx.size_info();
                        let display_offset = self.ctx.terminal.grid().display_offset();
                        if let Some(label) = self.ctx.vivid_service.file_drop_hover_label(
                            self.ctx.mouse.x,
                            self.ctx.mouse.y,
                            &size,
                            display_offset,
                        ) {
                            let message = file_drop_message(label.into(), MessageType::Warning);
                            if !self.ctx.message_buffer.is_queued(&message) {
                                replace_file_drop_message(
                                    self.ctx.message_buffer,
                                    label.into(),
                                    MessageType::Warning,
                                );
                                self.ctx.message_buffer_changed();
                            }
                        }
                    },
                    WindowEvent::HoveredFileCancelled => {
                        self.ctx.message_buffer.remove_target(FILE_DROP_MESSAGE_TARGET);
                        self.ctx.message_buffer_changed();
                    },
                    WindowEvent::CursorLeft { .. } => {
                        self.ctx.mouse.inside_text_area = false;

                        if self.ctx.display().scrollbar.set_hover(Instant::now(), false) {
                            *self.ctx.dirty = true;
                            self.ctx.window().request_redraw();
                        }

                        if self.ctx.display().highlighted_hint.is_some() {
                            *self.ctx.dirty = true;
                        }
                    },
                    WindowEvent::Ime(ime) => match ime {
                        Ime::Commit(text) => {
                            if !self.ctx.search_active()
                                && self.ctx.overlay_keyboard(
                                    vivid_protocol::overlay::Event::Text(text.clone()),
                                    false,
                                )
                            {
                                return;
                            }
                            *self.ctx.dirty = true;
                            let bracketed = text.chars().count() > 1;
                            #[cfg(any(target_os = "macos", windows))]
                            if self.ctx.terminal_input_enabled()
                                && !self.ctx.search_active()
                                && self.ctx.display.command_palette().is_none()
                                && self.ctx.display.clipboard_prompt().is_none()
                            {
                                self.ctx.on_terminal_input_start();
                                let legacy = if bracketed {
                                    input::encode_paste(
                                        &text,
                                        self.ctx
                                            .terminal
                                            .mode()
                                            .contains(TermMode::BRACKETED_PASTE),
                                    )
                                } else {
                                    text.as_bytes().to_vec()
                                };
                                self.ctx.terminal_gesture(
                                    crate::terminal::event_loop::TerminalGesture::text(
                                        text, legacy,
                                    ),
                                );
                                self.ctx.update_cursor_blinking();
                                return;
                            }
                            self.ctx.paste(&text, bracketed);
                            self.ctx.update_cursor_blinking();
                        },
                        Ime::Preedit(text, cursor_offset) => {
                            let selection = cursor_offset.and_then(|(start, end)| {
                                Some((u32::try_from(start).ok()?, u32::try_from(end).ok()?))
                            });
                            if !self.ctx.search_active()
                                && self.ctx.overlay_keyboard(
                                    vivid_protocol::overlay::Event::Ime {
                                        preedit: text.clone(),
                                        selection,
                                    },
                                    false,
                                )
                            {
                                return;
                            }
                            let preedit =
                                (!text.is_empty()).then(|| Preedit::new(text, cursor_offset));

                            if self.ctx.display.ime.preedit() != preedit.as_ref() {
                                self.ctx.display.ime.set_preedit(preedit);
                                self.ctx.update_cursor_blinking();
                                *self.ctx.dirty = true;
                            }
                        },
                        Ime::Enabled => {
                            self.ctx.display.ime.set_enabled(true);
                            *self.ctx.dirty = true;
                        },
                        Ime::Disabled => {
                            self.ctx.display.ime.set_enabled(false);
                            *self.ctx.dirty = true;
                        },
                    },
                    WindowEvent::KeyboardInput { is_synthetic: true, .. }
                    | WindowEvent::ActivationTokenDone { .. }
                    | WindowEvent::DoubleTapGesture { .. }
                    | WindowEvent::TouchpadPressure { .. }
                    | WindowEvent::RotationGesture { .. }
                    | WindowEvent::CursorEntered { .. }
                    | WindowEvent::PinchGesture { .. }
                    | WindowEvent::AxisMotion { .. }
                    | WindowEvent::PanGesture { .. }
                    | WindowEvent::Destroyed
                    | WindowEvent::ThemeChanged(_)
                    | WindowEvent::RedrawRequested
                    | WindowEvent::Moved(_) => (),
                }
            },
            WinitEvent::Suspended
            | WinitEvent::NewEvents { .. }
            | WinitEvent::DeviceEvent { .. }
            | WinitEvent::LoopExiting
            | WinitEvent::Resumed
            | WinitEvent::MemoryWarning
            | WinitEvent::AboutToWait => (),
        }
    }
}

fn is_renderable_resize(size: PhysicalSize<u32>, minimized: bool) -> bool {
    !minimized && size.width != 0 && size.height != 0
}

#[derive(Debug, Clone)]
/// Window-scoped terminal events forwarded to the host event sink.
pub struct EventProxy {
    proxy: EventSink,
    pty_writer: Arc<Mutex<Option<Notifier>>>,
    window_id: WindowId,
    #[cfg(any(target_os = "macos", windows))]
    pending_terminal_events: Arc<PendingTerminalEvents>,
}

impl EventProxy {
    /// Route terminal events to the owning window through this host sink.
    pub fn new(proxy: EventSink, window_id: WindowId) -> Self {
        Self {
            proxy,
            window_id,
            pty_writer: Arc::default(),
            #[cfg(any(target_os = "macos", windows))]
            pending_terminal_events: Arc::default(),
        }
    }

    /// Route parser-generated replies to this terminal's I/O worker, independently of rendering.
    /// Install before spawning a worker; replace only after the previous worker has joined.
    pub(crate) fn set_pty_writer(&self, writer: EventLoopSender) {
        *self.pty_writer.lock() = Some(Notifier(writer));
    }

    /// Send an event to the event loop.
    pub fn send_event(&self, event: EventType) {
        let _ = self.proxy.send_event(Event::new(event, self.window_id));
    }

    /// Permit the next terminal-model wake after the UI has started handling this one.
    #[cfg(any(target_os = "macos", windows))]
    pub fn acknowledge_terminal_wakeup(&self) {
        self.pending_terminal_events.wakeup.store(false, Ordering::Release);
    }

    /// Take every transcript span represented by this coalesced PTY-output notification.
    #[cfg(any(target_os = "macos", windows))]
    pub fn take_pty_output(&self, fallback: (u64, u64)) -> (u64, u64) {
        self.pending_terminal_events.output.lock().take().unwrap_or(fallback)
    }

    /// Take the complete ordered Vivid terminal-position batch behind one Windows notification.
    #[cfg(windows)]
    pub fn take_pending_vivid_terminal_events(&self) -> VecDeque<TerminalEvent> {
        self.pending_terminal_events.take_vivid_events()
    }
}

impl EventListener for EventProxy {
    fn send_event(&self, event: TerminalEvent) {
        if let TerminalEvent::PtyWrite(text) = event {
            if let Some(writer) = self.pty_writer.lock().as_ref() {
                if text.is_empty() {
                    return;
                }
                // These replies already contain the parser's answer. A GPU presentation or a
                // busy UI queue must not delay the child waiting for its status/cursor report.
                #[cfg(any(target_os = "linux", target_os = "macos", windows))]
                let result = writer.0.send(crate::terminal::event_loop::Msg::TerminalReply(
                    text.into_bytes().into(),
                ));
                #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
                let result = writer.notify(text.into_bytes());
                if result.is_err() {
                    debug!("Failed to queue terminal reply: PTY worker unavailable");
                }
            } else {
                // A proxy used without a PTY worker retains the ordinary event-listener contract.
                let _ = self
                    .proxy
                    .send_event(Event::new(TerminalEvent::PtyWrite(text).into(), self.window_id));
            }
            return;
        }

        #[cfg(any(target_os = "macos", windows))]
        match event {
            TerminalEvent::Wakeup => {
                // Keep macOS user-event draining bounded while the UI is presenting.
                // WSL commonly exposes `cat` output to ConPTY in very small chunks. Posting a
                // winit user event for every chunk can fill Windows' 10,000-message queue. Winit
                // ignores `PostMessageW` failure after first enqueueing the Rust-side event, so
                // the unpaired tail then remains invisible until unrelated native input arrives.
                if self.pending_terminal_events.wakeup.swap(true, Ordering::AcqRel) {
                    return;
                }

                if self
                    .proxy
                    .send_event(Event::new(
                        EventType::Terminal(TerminalEvent::Wakeup),
                        self.window_id,
                    ))
                    .is_err()
                {
                    self.pending_terminal_events.wakeup.store(false, Ordering::Release);
                }
                return;
            },
            TerminalEvent::PtyOutput { start, end } => {
                let mut output = self.pending_terminal_events.output.lock();
                if let Some((pending_start, pending_end)) = output.as_mut() {
                    *pending_start = (*pending_start).min(start);
                    *pending_end = (*pending_end).max(end);
                    return;
                }
                *output = Some((start, end));
                drop(output);

                let _ = self.proxy.send_event(Event::new(
                    EventType::Terminal(TerminalEvent::PtyOutput { start, end }),
                    self.window_id,
                ));
                return;
            },
            #[cfg(windows)]
            event @ (TerminalEvent::VividGridScroll { .. }
            | TerminalEvent::VividMarker { .. }
            | TerminalEvent::VividClear
            | TerminalEvent::VividScreenSwap { .. }) => {
                if self.pending_terminal_events.push_vivid_event(event) {
                    let _ = self
                        .proxy
                        .send_event(Event::new(EventType::TerminalVividBatch, self.window_id));
                }
                return;
            },
            _ => (),
        }

        let _ = self.proxy.send_event(Event::new(event.into(), self.window_id));
    }
}

#[cfg(any(target_os = "macos", windows))]
#[derive(Debug, Default)]
struct PendingTerminalEvents {
    wakeup: AtomicBool,
    output: Mutex<Option<(u64, u64)>>,
    #[cfg(windows)]
    vivid: Mutex<PendingVividEvents>,
}

/// Maximum ordered Vivid terminal events retained behind one Windows UI notification.
///
/// Authenticated anchors are independently capped at 4,096. Twice that limit leaves room for
/// their ordering barriers while keeping a hostile terminal stream from creating an unbounded
/// producer-to-UI queue.
#[cfg(windows)]
const MAX_PENDING_VIVID_EVENTS: usize = 8_192;

#[cfg(windows)]
#[derive(Debug, Default)]
struct PendingVividEvents {
    events: VecDeque<TerminalEvent>,
    notification_pending: bool,
    overflowed: bool,
}

#[cfg(windows)]
impl PendingTerminalEvents {
    /// Queue one ordered terminal-position update and report whether the UI needs one notification.
    fn push_vivid_event(&self, event: TerminalEvent) -> bool {
        let mut pending = self.vivid.lock();

        if pending.events.len() >= MAX_PENDING_VIVID_EVENTS {
            pending.events.clear();
            pending.events.push_back(TerminalEvent::VividClear);
            if !pending.overflowed {
                warn!(
                    "dropping saturated Windows terminal-position detail and clearing Vivid \
                     anchors"
                );
                pending.overflowed = true;
            }
        }

        let merged = match (pending.events.back_mut(), &event) {
            (
                Some(TerminalEvent::VividGridScroll {
                    origin: pending_origin,
                    end: pending_end,
                    lines: pending_lines,
                    history_size: pending_history_size,
                }),
                TerminalEvent::VividGridScroll { origin, end, lines, history_size },
            ) if *pending_origin == *origin
                && *pending_end == *end
                && pending_lines.signum() == lines.signum() =>
            {
                *pending_lines = pending_lines.saturating_add(*lines);
                *pending_history_size = *history_size;
                true
            },
            _ => false,
        };

        if !merged {
            pending.events.push_back(event);
        }

        if pending.notification_pending {
            false
        } else {
            pending.notification_pending = true;
            true
        }
    }

    fn take_vivid_events(&self) -> VecDeque<TerminalEvent> {
        let mut pending = self.vivid.lock();
        pending.notification_pending = false;
        pending.overflowed = false;
        mem::take(&mut pending.events)
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for Processor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Processor").field("windows", &self.windows.len()).finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for HeadlessLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeadlessLoop").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for LoopHandle<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoopHandle").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for SearchState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchState").finish_non_exhaustive()
    }
}

/// Resolve file hints using the shell's local OSC 7 directory.
fn hint_launch_argument(
    text: &str,
    hyperlink: bool,
    directory: Option<(&str, &str)>,
) -> Option<std::ffi::OsString> {
    use crate::osc_notification::{decode_file_path, parse_working_directory};

    if text.split_at_checked(7).is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case("file://")) {
        let url = text.split(['?', '#']).next()?;
        let report = parse_working_directory(url.as_bytes())?;
        return crate::daemon::is_local_host(&report.host).then(|| text.into());
    }
    let file_path =
        text.get(..5).filter(|prefix| prefix.eq_ignore_ascii_case("file:")).map(|_| &text[5..]);
    let path = if let Some(path) = file_path {
        PathBuf::from(decode_file_path(path)?)
    } else if !text.contains(':')
        && (hyperlink || text.starts_with("./") || text.starts_with("../") || text.contains('/'))
    {
        PathBuf::from(if hyperlink { decode_file_path(text)? } else { text.to_owned() })
    } else {
        return Some(text.into());
    };

    if path.is_absolute() {
        return Some(path.into_os_string());
    }
    let Some((host, cwd)) = directory else {
        return Some(text.into());
    };
    if !crate::daemon::is_local_host(host) {
        return None;
    }
    let cwd = reported_working_directory(cwd)?;
    Some(cwd.join(path).into_os_string())
}

#[cfg(all(test, unix))]
#[test]
fn resolves_file_hints_in_the_reported_local_directory() {
    let directory = Some(("localhost", "/tmp/project"));
    for (text, hyperlink) in [("file:sub/a%20b", false), ("sub/a%20b", true)] {
        let resolved = hint_launch_argument(text, hyperlink, directory).unwrap();
        assert_eq!(resolved, "/tmp/project/sub/a b");
    }
    let remote = Some(("remote.example", "/tmp/project"));
    assert!(hint_launch_argument("file:sub/a", false, remote).is_none());
    assert!(hint_launch_argument("file://remote.example/tmp/a", true, remote).is_none());
    assert_eq!(
        hint_launch_argument("https://example.com/a", true, remote).unwrap(),
        "https://example.com/a",
    );
}

impl<N, T> std::fmt::Debug for ActionContext<'_, N, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionContext").finish_non_exhaustive()
    }
}

#[cfg(all(test, any(target_os = "macos", windows)))]
mod output_event_proxy_tests {
    use super::*;

    #[test]
    fn terminal_wakeups_are_coalesced_until_acknowledged() {
        let (sink, receiver) = EventSink::headless();
        let proxy = EventProxy::new(sink, WindowId::dummy());

        for _ in 0..20_000 {
            EventListener::send_event(&proxy, TerminalEvent::Wakeup);
        }

        assert!(matches!(
            receiver.recv().unwrap().payload,
            EventType::Terminal(TerminalEvent::Wakeup)
        ));
        assert!(receiver.try_recv().is_err());

        proxy.acknowledge_terminal_wakeup();
        EventListener::send_event(&proxy, TerminalEvent::Wakeup);
        assert!(matches!(
            receiver.recv().unwrap().payload,
            EventType::Terminal(TerminalEvent::Wakeup)
        ));
    }

    #[test]
    fn transcript_ranges_are_coalesced_without_losing_bytes() {
        let (sink, receiver) = EventSink::headless();
        let proxy = EventProxy::new(sink, WindowId::dummy());

        for offset in 0..20_000 {
            EventListener::send_event(
                &proxy,
                TerminalEvent::PtyOutput { start: 10 + offset, end: 11 + offset },
            );
        }

        assert!(matches!(
            receiver.recv().unwrap().payload,
            EventType::Terminal(TerminalEvent::PtyOutput { .. })
        ));
        assert!(receiver.try_recv().is_err());
        assert_eq!(proxy.take_pty_output((0, 0)), (10, 20_010));

        EventListener::send_event(&proxy, TerminalEvent::PtyOutput { start: 20_010, end: 20_015 });
        assert!(matches!(
            receiver.recv().unwrap().payload,
            EventType::Terminal(TerminalEvent::PtyOutput { .. })
        ));
        assert_eq!(proxy.take_pty_output((0, 0)), (20_010, 20_015));
    }
}

#[cfg(all(test, windows))]
mod windows_event_proxy_tests {
    use super::*;

    #[test]
    fn wsl_sized_scroll_output_keeps_exit_notification_reachable() {
        let (sink, receiver) = EventSink::headless();
        let proxy = EventProxy::new(sink, WindowId::dummy());

        for offset in 0..20_000_u64 {
            EventListener::send_event(
                &proxy,
                TerminalEvent::VividGridScroll {
                    origin: 0,
                    end: 25,
                    lines: 1,
                    history_size: offset as usize,
                },
            );
            EventListener::send_event(&proxy, TerminalEvent::Wakeup);
            EventListener::send_event(
                &proxy,
                TerminalEvent::PtyOutput { start: offset, end: offset + 1 },
            );
        }
        EventListener::send_event(&proxy, TerminalEvent::Exit);

        let events = receiver.try_iter().map(|event| event.payload).collect::<Vec<_>>();
        assert_eq!(events.len(), 4);
        assert!(matches!(events[0], EventType::TerminalVividBatch));
        assert!(matches!(events[1], EventType::Terminal(TerminalEvent::Wakeup)));
        assert!(matches!(events[2], EventType::Terminal(TerminalEvent::PtyOutput { .. })));
        assert!(matches!(events[3], EventType::Terminal(TerminalEvent::Exit)));

        let vivid_events = proxy.take_pending_vivid_terminal_events();
        assert!(matches!(
            vivid_events.front(),
            Some(TerminalEvent::VividGridScroll {
                origin: 0,
                end: 25,
                lines: 20_000,
                history_size: 19_999,
            })
        ));
        assert_eq!(vivid_events.len(), 1);
    }

    #[test]
    fn vivid_terminal_batch_preserves_marker_and_screen_order() {
        let (sink, receiver) = EventSink::headless();
        let proxy = EventProxy::new(sink, WindowId::dummy());

        EventListener::send_event(
            &proxy,
            TerminalEvent::VividGridScroll { origin: 0, end: 25, lines: 3, history_size: 3 },
        );
        EventListener::send_event(
            &proxy,
            TerminalEvent::VividMarker {
                marker: "anchor".into(),
                line: 4,
                column: 5,
                alternate: false,
            },
        );
        EventListener::send_event(
            &proxy,
            TerminalEvent::VividGridScroll { origin: 0, end: 25, lines: 2, history_size: 5 },
        );
        EventListener::send_event(&proxy, TerminalEvent::VividScreenSwap { alternate: true });

        assert!(matches!(receiver.recv().unwrap().payload, EventType::TerminalVividBatch));
        assert!(receiver.try_recv().is_err());

        let events = proxy.take_pending_vivid_terminal_events().into_iter().collect::<Vec<_>>();
        assert!(matches!(events[0], TerminalEvent::VividGridScroll { lines: 3, .. }));
        assert!(matches!(
            &events[1],
            TerminalEvent::VividMarker { marker, line: 4, column: 5, alternate: false }
                if marker == "anchor"
        ));
        assert!(matches!(events[2], TerminalEvent::VividGridScroll { lines: 2, .. }));
        assert!(matches!(events[3], TerminalEvent::VividScreenSwap { alternate: true }));
    }

    #[test]
    fn saturated_vivid_terminal_batch_is_bounded_and_clears_anchor_state() {
        let (sink, receiver) = EventSink::headless();
        let proxy = EventProxy::new(sink, WindowId::dummy());

        for index in 0..=MAX_PENDING_VIVID_EVENTS {
            EventListener::send_event(
                &proxy,
                TerminalEvent::VividGridScroll {
                    origin: (index % 2) as i32,
                    end: 25,
                    lines: 1,
                    history_size: index,
                },
            );
        }

        assert!(matches!(receiver.recv().unwrap().payload, EventType::TerminalVividBatch));
        assert!(receiver.try_recv().is_err());
        let events = proxy.take_pending_vivid_terminal_events();
        assert!(events.len() <= MAX_PENDING_VIVID_EVENTS);
        assert!(matches!(events.front(), Some(TerminalEvent::VividClear)));
    }
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(windows)]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

#[cfg(unix)]
fn exit_core_dumped(status: &std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.core_dumped()
}

#[cfg(windows)]
fn exit_core_dumped(_status: &std::process::ExitStatus) -> bool {
    false
}

#[cfg(all(test, unix))]
mod ipc_wait_tests {
    use super::pattern_find;

    #[test]
    fn literal_and_regex_wait_matching_report_byte_ranges() {
        assert_eq!(pattern_find(b"before ready> after", b"ready>", false), Some((7, 13)));
        assert_eq!(pattern_find(b"status=1234", br"status=\d+", true), Some((0, 11)));
        assert_eq!(pattern_find("界面 ready".as_bytes(), "界面".as_bytes(), false), Some((0, 6)));
    }
}

#[cfg(test)]
mod file_drop_message_tests {
    use super::{FILE_DROP_MESSAGE_TARGET, file_drop_message, replace_file_drop_message};
    use crate::message_bar::{MessageBuffer, MessageType};

    #[test]
    fn latest_file_drop_state_replaces_the_hover_message() {
        let mut buffer = MessageBuffer::default();
        replace_file_drop_message(&mut buffer, "Copy to remote shell".into(), MessageType::Warning);
        replace_file_drop_message(
            &mut buffer,
            "Copying file to the remote receiver".into(),
            MessageType::Warning,
        );

        let expected =
            file_drop_message("Copying file to the remote receiver".into(), MessageType::Warning);
        assert_eq!(buffer.message(), Some(&expected));
        assert_eq!(
            buffer.message().and_then(|message| message.target()).map(String::as_str),
            Some(FILE_DROP_MESSAGE_TARGET)
        );
    }
}

#[cfg(test)]
mod update_event_tests {
    use semver::Version;

    use super::{update_available_message, update_progress_percent};

    #[test]
    fn update_progress_is_bounded_and_handles_zero_total() {
        assert_eq!(update_progress_percent(0, 0), 0);
        assert_eq!(update_progress_percent(42, 100), 42);
        assert_eq!(update_progress_percent(100, 100), 100);
        assert_eq!(update_progress_percent(u64::MAX, 1), 100);
    }

    #[test]
    fn update_notice_rounds_partial_mebibytes_up() {
        assert_eq!(
            update_available_message(&Version::new(1, 2, 3), 1024 * 1024 + 1),
            "Vivido 1.2.3 is available (2 MiB). Click to review the update."
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "requires an offscreen GPU, a PTY, and private Unix sockets"]
    fn update_banner_reserves_complete_rows_and_releases_them() {
        use super::*;
        use crate::config::ui_config::Program;

        let _gpu = crate::display::renderer::gpu_test_lock();
        for scale in [1.0, 2.0] {
            let (sink, _events) = EventSink::headless();
            let mut processor =
                Processor::new_headless(UiConfig::default(), CliOptions::default(), sink);
            let headless = HeadlessLoop::new(
                PhysicalSize::new((960.0 * scale) as u32, (480.0 * scale) as u32 + 11),
                scale,
            );
            let handle = LoopHandle::Headless(&headless);
            let mut options = WindowOptions::default();
            options.terminal_options.set_command(&Program::Just("/bin/cat".into()));
            processor.create_initial_window(handle, options).expect("headless terminal");
            processor.on_about_to_wait(handle);
            let original = processor.windows.values().next().unwrap().display.size_info;

            let notice = update_available_message(&Version::new(1, 2, 3), 1024 * 1024);
            for text in [notice.clone(), notice.repeat(4)] {
                processor.replace_update_message(None, text, MessageType::Info);
                processor.on_about_to_wait(handle);

                let window = processor.windows.values().next().unwrap();
                let size = window.display.size_info;
                let rows = window.message_buffer.message().unwrap().text(&size).len();
                assert!(rows > 0);
                assert_eq!(size.screen_lines() + rows, original.screen_lines());
                let bottom =
                    size.padding_y() + (size.screen_lines() + rows) as f32 * size.cell_height();
                assert!(bottom <= size.height(), "update banner is clipped at scale {scale}");
            }

            processor.remove_update_message();
            processor.on_about_to_wait(handle);
            assert_eq!(processor.windows.values().next().unwrap().display.size_info, original);
            processor.on_exiting();
        }
    }
}

#[cfg(test)]
mod window_resize_tests {
    use super::is_renderable_resize;
    use winit::dpi::PhysicalSize;

    #[test]
    fn monitor_move_resize_sequence_accepts_physical_size_and_ignores_zero_axes() {
        assert!(is_renderable_resize(PhysicalSize::new(2560, 1600), false));
        assert!(!is_renderable_resize(PhysicalSize::new(0, 1600), false));
        assert!(!is_renderable_resize(PhysicalSize::new(2560, 0), false));
        assert!(!is_renderable_resize(PhysicalSize::new(0, 0), false));
    }

    #[test]
    fn minimized_windows_ignore_nonzero_thumbnail_resizes() {
        assert!(!is_renderable_resize(PhysicalSize::new(160, 24), true));
        assert!(is_renderable_resize(PhysicalSize::new(160, 24), false));
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_menu_tests {
    use super::*;

    #[test]
    fn terminal_menu_commands_reuse_existing_actions() {
        let expected = [
            (MenuCommand::NewWindow, Action::CreateNewWindow),
            (MenuCommand::NewTab, Action::CreateNewTab),
            (MenuCommand::Copy, Action::Copy),
            (MenuCommand::Paste, Action::Paste),
            (MenuCommand::Find, Action::SearchForward),
            (MenuCommand::Clear, Action::ClearHistory),
            (MenuCommand::CheckForUpdates, Action::CheckForUpdates),
        ];

        for (command, action) in expected {
            assert_eq!(menu_action(command), action);
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
mod host_claim_tests {
    use serde_json::json;

    use super::*;
    use crate::polling::ipc::test_connection;

    fn headless_processor() -> Processor {
        let (proxy, _receiver) = EventSink::headless();
        // The receiver is dropped, so any event the processor emits is discarded rather than
        // steering this test; only the claim decision is under examination.
        Processor::new_headless(UiConfig::default(), CliOptions::default(), proxy)
    }

    fn request(
        connection: &crate::polling::ipc::IpcConnection,
        id: u64,
        method: &str,
    ) -> IpcRequest {
        IpcRequest {
            connection: connection.clone(),
            id,
            method: String::from(method),
            params: json!({}),
        }
    }

    #[test]
    fn processors_with_reused_connection_ids_advertise_independent_host_state() {
        let mut first = headless_processor();
        let mut second = headless_processor();
        first.cli_options.headless = true;
        first.cli_options.session = Some("first".into());
        second.cli_options.session = Some("second".into());
        first.claim_ipc_method_capabilities(&[MethodCapability::host(
            "first_layout",
            crate::host::MethodClass::Observe,
            false,
        )]);
        second.claim_ipc_methods(&["second_layout", "first_layout"]);
        // Overlapping names keep each processor's own capability metadata.
        assert_eq!(first.host_method_capabilities.len(), 1);
        assert!(second.host_method_capabilities.is_empty());
        second.claim_ipc_methods(&["second_layout"]);

        for (processor, own, foreign, session) in [
            (&mut first, "first_layout", "second_layout", "first"),
            (&mut second, "second_layout", "first_layout", "second"),
        ] {
            let (connection, frames) = test_connection();
            processor.handle_ipc_request(
                LoopHandle::Embedded { size: PhysicalSize::new(80, 24), scale_factor: 1.0 },
                request(&connection, 1, "hello"),
            );
            let frame = frames.try_recv().unwrap();
            let reply: serde_json::Value = serde_json::from_slice(frame.bytes()).unwrap();
            let result = &reply["result"];
            assert_eq!(result["session"], session);
            assert!(result["methods"].as_array().unwrap().iter().any(|value| value == own));
            assert!(!result["methods"].as_array().unwrap().iter().any(|value| value == foreign));
        }
        second.claim_ipc_methods(&[]);
        assert!(first.host_methods.contains("first_layout"));
        assert_eq!(first.host_method_capabilities.len(), 1);
    }

    /// A claimed method is the host's to answer: Vivido must neither dispatch nor reply to it.
    #[test]
    fn a_claimed_method_is_queued_for_the_host_instead_of_dispatched() {
        let mut processor = headless_processor();
        processor.claim_ipc_methods(&["vvbox_list_tabs", "create_window"]);
        let (connection, frames) = test_connection();
        let loop_handle =
            LoopHandle::Embedded { size: PhysicalSize::new(80, 24), scale_factor: 1.0 };

        processor.handle_ipc_request(loop_handle, request(&connection, 7, "vvbox_list_tabs"));
        processor.handle_ipc_request(loop_handle, request(&connection, 8, "create_window"));

        assert!(frames.try_recv().is_err(), "Vivido answered a request the host claimed");
        let taken = processor.take_host_requests();
        assert_eq!(
            taken.iter().map(|request| (request.id, request.method.as_str())).collect::<Vec<_>>(),
            [(7, "vvbox_list_tabs"), (8, "create_window")],
        );
        assert!(processor.take_host_requests().is_empty(), "draining did not consume the queue");
    }

    /// Claiming one method must not silently capture the rest of the automation surface.
    #[test]
    fn an_unclaimed_method_still_reaches_vivido() {
        let mut processor = headless_processor();
        processor.claim_ipc_methods(&["vvbox_list_tabs"]);
        let (connection, frames) = test_connection();
        let loop_handle =
            LoopHandle::Embedded { size: PhysicalSize::new(80, 24), scale_factor: 1.0 };

        processor.handle_ipc_request(loop_handle, request(&connection, 9, "ping"));

        assert!(frames.try_recv().is_ok(), "Vivido did not answer an unclaimed request");
        assert!(processor.take_host_requests().is_empty());
    }
}

#[cfg(all(test, any(unix, windows)))]
mod ephemeral_tests {
    use super::{EPHEMERAL_LINGER, ephemeral_exit_due, launcher_is_alive, launcher_parent_pid};
    use std::time::{Duration, Instant};

    #[test]
    fn teardown_triggers_cover_linger_and_launcher_death() {
        let now = Instant::now();
        let linger_ago = |secs: u64| now.checked_sub(Duration::from_secs(secs));
        // A dead launcher always tears down, even with clients still connected.
        assert!(ephemeral_exit_due(now, None, true));
        assert!(ephemeral_exit_due(now, linger_ago(0), true));
        // A fresh disconnection is still inside the linger.
        assert!(!ephemeral_exit_due(now, linger_ago(0), false));
        assert!(!ephemeral_exit_due(now, linger_ago(EPHEMERAL_LINGER.as_secs() - 1), false));
        // An expired linger tears down without any launcher signal.
        assert!(ephemeral_exit_due(now, linger_ago(EPHEMERAL_LINGER.as_secs()), false));
        assert!(ephemeral_exit_due(now, linger_ago(EPHEMERAL_LINGER.as_secs() + 1), false));
        // Nothing connected, launcher alive: the session stays up.
        assert!(!ephemeral_exit_due(now, None, false));
    }

    #[test]
    fn launcher_probes_observe_the_current_process() {
        assert_ne!(launcher_parent_pid(), 0, "every test process has a parent");
        assert!(launcher_is_alive(std::process::id()), "the test process is alive");
    }
}

#[cfg(all(test, any(unix, windows)))]
mod exit_wait_tests {
    use serde_json::json;

    use super::*;
    use crate::polling::ipc::{ResponseEnvelope, test_connection};

    fn headless_processor() -> Processor {
        let (proxy, _receiver) = EventSink::headless();
        Processor::new_headless(UiConfig::default(), CliOptions::default(), proxy)
    }

    #[test]
    fn embedded_idle_wait_leaves_other_loops_and_scheduled_work_alone() {
        let mut processor = headless_processor();
        let size = PhysicalSize::new(80, 24);
        let host = HeadlessLoop::new(size, 1.0).with_idle_wait(Duration::from_secs(2));
        let standalone = HeadlessLoop::new(size, 1.0);
        assert_eq!(processor.headless_wait(&host), Duration::from_secs(2));
        assert_eq!(processor.headless_wait(&standalone), HEADLESS_IDLE_WAIT);
        let delay = Duration::from_millis(500);
        processor.scheduler.schedule(
            Event::new(EventType::HostWakeup, None),
            delay,
            false,
            TimerId::new(Topic::Frame, WindowId::dummy()),
        );
        assert!(processor.headless_wait(&host) <= delay);
    }

    fn loop_handle() -> LoopHandle<'static> {
        LoopHandle::Embedded { size: PhysicalSize::new(80, 24), scale_factor: 1.0 }
    }

    fn wait_exit(
        connection: &crate::polling::ipc::IpcConnection,
        id: u64,
        window_id: Option<u64>,
    ) -> IpcRequest {
        let target =
            window_id.map_or_else(|| json!({}), |window_id| json!({ "window_id": window_id }));
        IpcRequest {
            connection: connection.clone(),
            id,
            method: String::from("wait_exit"),
            params: json!({ "timeout": 5_000, "target": target }),
        }
    }

    fn exit_status(code: i32) -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code as u32)
        }
    }

    fn reply(frames: &mpsc::Receiver<crate::polling::ipc::OutputFrame>) -> ResponseEnvelope {
        let frame = frames.recv().expect("wait_exit must answer immediately");
        serde_json::from_slice(frame.bytes()).expect("the reply is a response envelope")
    }

    /// A `wait exit` that arrives after its window is already gone reports the exit.
    #[test]
    fn wait_exit_answers_from_the_record_after_its_window_is_gone() {
        let mut processor = headless_processor();
        processor.record_window_exit(1, exit_status(3));
        let (connection, frames) = test_connection();

        processor.handle_ipc_request(loop_handle(), wait_exit(&connection, 1, Some(1)));
        let named = reply(&frames);
        assert!(named.ok, "a recorded exit must succeed: {named:?}");
        let result = named.result.expect("success carries a result");
        assert_eq!(result["exited"], json!(true));
        assert_eq!(result["code"], json!(3));

        // An unqualified wait with no window left answers from the latest exit too.
        processor.handle_ipc_request(loop_handle(), wait_exit(&connection, 2, None));
        let unqualified = reply(&frames);
        assert!(unqualified.ok, "an unqualified late wait must succeed: {unqualified:?}");
        let result = unqualified.result.expect("success carries a result");
        assert_eq!(result["code"], json!(3));
    }

    /// A window that never ran is still refused, never mistaken for an exit.
    #[test]
    fn wait_exit_still_refuses_windows_that_never_ran() {
        let mut processor = headless_processor();
        processor.record_window_exit(1, exit_status(0));
        let (connection, frames) = test_connection();

        processor.handle_ipc_request(loop_handle(), wait_exit(&connection, 1, Some(424_242)));
        let refused = reply(&frames);
        assert!(!refused.ok, "an unknown window must not read as exited");
        assert_eq!(refused.error.expect("failure carries an error").code, "window_not_found");
    }

    /// Reclaiming a numeric ID drops the previous generation's exit.
    #[test]
    fn a_reclaimed_window_id_drops_the_previous_generations_exit() {
        let mut processor = headless_processor();
        processor.record_window_exit(5, exit_status(0));
        processor.invalidate_exit_record(5);
        let (connection, frames) = test_connection();

        processor.handle_ipc_request(loop_handle(), wait_exit(&connection, 1, Some(5)));
        let refused = reply(&frames);
        assert!(!refused.ok, "a superseded exit must not answer");
        assert_eq!(refused.error.expect("failure carries an error").code, "window_not_found");
    }

    /// Exit records are bounded: the oldest falls off the end.
    #[test]
    fn exit_records_keep_only_the_most_recent_windows() {
        let mut processor = headless_processor();
        for id in 0..=MAX_EXIT_RECORDS as u64 {
            processor.record_window_exit(id, exit_status(0));
        }
        let (connection, frames) = test_connection();

        processor.handle_ipc_request(loop_handle(), wait_exit(&connection, 1, Some(0)));
        assert!(!reply(&frames).ok, "the oldest record must have been evicted");

        processor.handle_ipc_request(
            loop_handle(),
            wait_exit(&connection, 2, Some(MAX_EXIT_RECORDS as u64)),
        );
        assert!(reply(&frames).ok, "the newest record must still answer");
    }
}
