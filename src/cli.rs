use std::cmp::max;
use std::collections::{BTreeMap, HashMap};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::rc::Rc;

use crate::SerdeReplace;
use clap::{ArgAction, Args, Parser, ValueHint};
#[cfg(any(unix, windows))]
use clap::{Subcommand, ValueEnum};
use log::{LevelFilter, error};
use serde::{Deserialize, Serialize};
use toml::Value;
#[cfg(any(target_os = "macos", windows))]
use winit::raw_window_handle::RawWindowHandle;

use crate::terminal::tty::Options as PtyOptions;

use crate::config::UiConfig;
use crate::config::ui_config::Program;
use crate::config::window::{Class, Identity};
use crate::logging::LOG_TARGET_IPC_CONFIG;

/// CLI options for the main Vivido executable.
#[derive(Parser, Default, Debug)]
#[clap(author, about, version = env!("VERSION"))]
pub struct Options {
    /// Print all events to STDOUT.
    #[clap(long)]
    pub print_events: bool,

    /// Generates ref test.
    #[clap(long, conflicts_with("daemon"))]
    pub ref_test: bool,

    /// Specify alternative configuration file [default:
    /// $XDG_CONFIG_HOME/vivido/vivido.toml].
    #[cfg(not(windows))]
    #[clap(long, value_hint = ValueHint::FilePath)]
    pub config_file: Option<PathBuf>,

    /// Specify alternative configuration file [default:
    /// %USERPROFILE%\.config\vivido\vivido.toml].
    #[cfg(windows)]
    #[clap(long, value_hint = ValueHint::FilePath)]
    pub config_file: Option<PathBuf>,

    /// Local IPC endpoint (a filesystem path on Unix, a named-pipe path on Windows).
    #[cfg(any(unix, windows))]
    #[clap(short = 's', long, value_hint = ValueHint::FilePath)]
    pub socket: Option<PathBuf>,

    /// Run with no window and no compositor, serving IPC in the background.
    ///
    /// Detaches and prints the socket unless `--foreground` is given.
    #[cfg(any(unix, windows))]
    #[clap(long)]
    pub headless: bool,

    /// Name of the headless session, for `--target` on `msg` [default: derived from the PID].
    #[cfg(any(unix, windows))]
    #[clap(long, value_name = "NAME", requires = "headless")]
    pub session: Option<String>,

    /// Stable same-user automation name for a headed instance (default: `vivido-<pid>`).
    #[cfg(any(unix, windows))]
    #[clap(long, value_name = "NAME", conflicts_with_all = ["session", "headless"])]
    pub automation_name: Option<String>,

    /// Keep a headless instance attached to this terminal instead of detaching.
    #[cfg(any(unix, windows))]
    #[clap(long, requires = "headless")]
    pub foreground: bool,

    /// Tear the headless session down when its launcher is gone or its last IPC client
    /// disconnects, so background test runs never leak sessions. Requires `--headless`.
    #[cfg(any(unix, windows))]
    #[clap(long, requires = "headless")]
    pub ephemeral: bool,

    /// Size of the headless window, as COLUMNSxLINES or WIDTHxHEIGHTpx.
    #[cfg(any(unix, windows))]
    #[clap(long, value_name = "SIZE", requires = "headless")]
    pub headless_size: Option<HeadlessSize>,

    /// Reduces the level of verbosity (the min level is -qq).
    #[clap(short, conflicts_with("verbose"), action = ArgAction::Count)]
    quiet: u8,

    /// Increases the level of verbosity (the max level is -vvv).
    #[clap(short, conflicts_with("quiet"), action = ArgAction::Count)]
    verbose: u8,

    /// Do not spawn an initial window.
    #[clap(long)]
    pub daemon: bool,

    /// Run without a Dock icon or menu bar, and never activate over the frontmost application.
    ///
    /// This is the shape for an instance whose windows are panes of another application.
    #[cfg(target_os = "macos")]
    #[clap(long)]
    pub accessory: bool,

    /// CLI options for config overrides.
    #[clap(skip)]
    pub config_options: ParsedOptions,

    /// Options which can be passed via IPC.
    #[clap(flatten)]
    pub window_options: WindowOptions,

    /// Subcommand passed to the CLI.
    #[cfg(any(unix, windows))]
    #[clap(subcommand)]
    pub subcommands: Option<Subcommands>,

    /// Internal inherited readiness handle for a re-executed headless server.
    #[cfg(any(target_os = "macos", windows))]
    #[clap(long = "__headless-server-handle", hide = true)]
    pub headless_server_handle: Option<usize>,

    /// Parent-resolved session name for a re-executed headless server.
    #[cfg(any(target_os = "macos", windows))]
    #[clap(long = "__resolved-session", hide = true)]
    pub resolved_session: Option<String>,
}

impl Options {
    /// Parse process command-line arguments and resolve configuration overrides.
    pub fn new() -> Self {
        let mut options = Self::parse();

        // Parse CLI config overrides.
        options.config_options = options.window_options.config_overrides();

        options
    }

    /// Override configuration file with options from the CLI.
    pub fn override_config(&mut self, config: &mut UiConfig) {
        #[cfg(any(unix, windows))]
        if self.socket.is_some() {
            config.ipc_socket = Some(true);
        }

        config.debug.print_events |= self.print_events;
        config.debug.log_level = max(config.debug.log_level, self.log_level());
        config.debug.ref_test |= self.ref_test;

        if config.debug.print_events {
            config.debug.log_level = max(config.debug.log_level, LevelFilter::Info);
        }

        // Replace CLI options.
        self.config_options.override_config(config);
    }

    /// Logging filter level.
    pub fn log_level(&self) -> LevelFilter {
        match (self.quiet, self.verbose) {
            // Force at least `Info` level for `--print-events`.
            (_, 0) if self.print_events => LevelFilter::Info,

            // Default.
            (0, 0) => LevelFilter::Warn,

            // Verbose.
            (_, 1) => LevelFilter::Info,
            (_, 2) => LevelFilter::Debug,
            (0, _) => LevelFilter::Trace,

            // Quiet.
            (1, _) => LevelFilter::Error,
            (..) => LevelFilter::Off,
        }
    }
}

/// Geometry for a headless window.
///
/// Accepts cells (`120x40`) or physical pixels (`1280x720px`). Cells are the natural unit for a
/// terminal, but a caller driving screenshots usually wants exact pixels.
#[cfg(any(unix, windows))]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum HeadlessSize {
    /// Terminal dimensions expressed in grid cells.
    Cells {
        /// Number of terminal columns.
        columns: u16,
        /// Number of terminal lines.
        lines: u16,
    },
    /// Terminal dimensions expressed in physical pixels.
    Pixels {
        /// Width in this value's coordinate system.
        width: u32,
        /// Height in this value's coordinate system.
        height: u32,
    },
}

#[cfg(any(unix, windows))]
impl std::str::FromStr for HeadlessSize {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let (value, pixels) = match input.strip_suffix("px") {
            Some(value) => (value, true),
            None => (input, false),
        };
        let (width, height) = value
            .split_once(['x', 'X'])
            .ok_or_else(|| format!("expected COLUMNSxLINES or WIDTHxHEIGHTpx, got {input:?}"))?;
        let parse = |field: &str, value: &str| -> Result<u32, String> {
            value
                .trim()
                .parse::<u32>()
                .map_err(|err| format!("invalid {field} in {input:?}: {err}"))
                .and_then(|value| match value {
                    0 => Err(format!("{field} in {input:?} must not be zero")),
                    value => Ok(value),
                })
        };

        let width = parse("width", width)?;
        let height = parse("height", height)?;
        if pixels {
            return Ok(Self::Pixels { width, height });
        }

        let cells = |field: &str, value: u32| {
            u16::try_from(value).map_err(|_| format!("{field} in {input:?} exceeds {}", u16::MAX))
        };
        Ok(Self::Cells { columns: cells("columns", width)?, lines: cells("lines", height)? })
    }
}

#[cfg(any(unix, windows))]
impl HeadlessSize {
    /// Render back to the `COLUMNSxLINES` / `WIDTHxHEIGHTpx` CLI form.
    pub fn as_arg(&self) -> String {
        match *self {
            Self::Cells { columns, lines } => format!("{columns}x{lines}"),
            Self::Pixels { width, height } => format!("{width}x{height}px"),
        }
    }
}

/// Parse the class CLI parameter.
fn parse_class(input: &str) -> Result<Class, String> {
    let (general, instance) = match input.split_once(',') {
        // Warn the user if they've passed too many values.
        Some((_, instance)) if instance.contains(',') => {
            return Err(String::from("Too many parameters"));
        },
        Some((general, instance)) => (general, instance),
        None => (input, input),
    };

    Ok(Class::new(general, instance))
}

/// Which Vivid presentation target a window presents.
#[derive(Serialize, Deserialize, clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum VividTarget {
    /// `terminal-surface-v1`: a grid of cells with a text plane and anchors.
    #[default]
    Terminal,
    /// `desktop-surface-v1`: a virtual desktop in logical pixels, with no grid and no anchors.
    Desktop,
}

/// Terminal specific cli options which can be passed to new windows via IPC.
#[derive(Serialize, Deserialize, Args, Default, Debug, Clone, PartialEq, Eq)]
pub struct TerminalOptions {
    /// Start the shell in the specified working directory.
    #[clap(long, value_hint = ValueHint::FilePath)]
    pub working_directory: Option<PathBuf>,

    /// Remain open after child process exit.
    #[clap(long)]
    pub hold: bool,

    /// Command and args to execute (must be last argument).
    #[clap(short = 'e', long, allow_hyphen_values = true, num_args = 1..)]
    command: Vec<String>,
}

impl TerminalOptions {
    /// Shell override passed through the CLI.
    pub fn command(&self) -> Option<Program> {
        let (program, args) = self.command.split_first()?;
        Some(Program::WithArgs { program: program.clone(), args: args.to_vec() })
    }

    /// Replace the program this window launches instead of the configured shell.
    pub fn set_command(&mut self, command: &Program) {
        self.command = std::iter::once(command.program().to_owned())
            .chain(command.args().iter().cloned())
            .collect();
    }

    /// Override the [`PtyOptions`]'s fields with the [`TerminalOptions`].
    pub fn override_pty_config(&self, pty_config: &mut PtyOptions) {
        if let Some(working_directory) = &self.working_directory {
            if working_directory.is_dir() {
                pty_config.working_directory = Some(working_directory.to_owned());
            } else {
                error!("Invalid working directory: {working_directory:?}");
            }
        }

        if let Some(command) = self.command() {
            pty_config.shell = Some(command.into());
        }

        pty_config.drain_on_exit |= self.hold;
    }
}

impl From<TerminalOptions> for PtyOptions {
    fn from(mut options: TerminalOptions) -> Self {
        PtyOptions {
            working_directory: options.working_directory.take(),
            shell: options.command().map(Into::into),
            drain_on_exit: options.hold,
            env: HashMap::new(),
            shell_integration: true,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            observe_input: false,
            #[cfg(target_os = "macos")]
            separate_input_controller: false,
            #[cfg(target_os = "windows")]
            escape_args: false,
        }
    }
}

/// Window specific cli options which can be passed to new windows via IPC.
#[derive(Serialize, Deserialize, Args, Default, Debug, Clone, PartialEq, Eq)]
pub struct WindowIdentity {
    /// Defines the window title [default: Vivido].
    #[clap(short = 'T', short_alias('t'), long)]
    pub title: Option<String>,

    /// Defines the Wayland app_id [default: Vivido].
    #[clap(long, value_name = "general> | <general>,<instance", value_parser = parse_class)]
    pub class: Option<Class>,
}

impl WindowIdentity {
    /// Override the [`WindowIdentity`]'s fields with the [`WindowOptions`].
    pub fn override_identity_config(&self, identity: &mut Identity) {
        if let Some(title) = &self.title {
            identity.title.clone_from(title);
        }
        if let Some(class) = &self.class {
            identity.class.clone_from(class);
        }
    }
}

/// Available CLI subcommands.
#[cfg(any(unix, windows))]
#[derive(Subcommand, Debug)]
// `Msg` carries the whole message payload while the session verbs carry at most a name. Boxing it
// would only move the same bytes behind a pointer on a path that runs once per process.
pub enum Subcommands {
    /// Send a local automation request.
    Msg(MessageOptions),

    /// List running headless sessions.
    List(ListOptions),

    /// Check discovery, IPC, rendering, and presenter health.
    Doctor(DoctorOptions),

    /// Write a bounded, versioned diagnostic ZIP bundle.
    DebugBundle(DebugBundleOptions),

    /// Shut down a headless session.
    KillSession {
        /// Name of the session to terminate.
        #[clap(short = 't', long = "target", value_name = "NAME")]
        target: String,
    },

    /// Run an automation plan inside an ephemeral headless session, then tear it down.
    Test(IpcTest),
}

/// Parameters to the `test` composite command: a plan plus a session to run it in.
///
/// The runner spawns a fresh headless session, executes the plan with `run-plan` semantics
/// (NDJSON events on stdout, optional JUnit/SARIF), captures bounded sequence and geometry metadata
/// on failure, and shuts the session down — unless `--keep-failed` preserves a failed session for
/// post-mortem inspection.
#[cfg(any(unix, windows))]
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct IpcTest {
    /// JSON plan file, using the `run-plan` schema. Omit this option or pass `-` for stdin.
    #[clap(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub file: Option<PathBuf>,

    /// Session name. Must not already exist; defaults to `vivido-test-<pid>`.
    #[clap(long, value_name = "NAME")]
    pub session: Option<String>,

    /// Size of the session window, as COLUMNSxLINES or WIDTHxHEIGHTpx.
    #[clap(long, value_name = "SIZE", default_value = "100x30")]
    pub headless_size: HeadlessSize,

    /// Use fixed locale, color capabilities, font, scale and a fresh configuration.
    #[clap(long)]
    pub deterministic: bool,

    /// Keep a failed session running and print how to reattach to it.
    #[clap(long)]
    pub keep_failed: bool,

    /// Report format, as in `run-plan`. JUnit and SARIF always write `--output` too.
    #[clap(long, value_enum, default_value = "ndjson")]
    pub report: IpcPlanReport,

    /// Destination file for `--report junit` or `--report sarif`.
    #[clap(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub output: Option<PathBuf>,

    /// Directory for bounded failure metadata (`<step>.metadata.json`).
    #[clap(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub artifacts_dir: Option<PathBuf>,

    /// Set a plan variable, overriding the plan's `vars`. Repeatable as `--set KEY=VALUE`.
    ///
    /// Values appear in the runner's process arguments; prefer plan files or restricted
    /// environments for secrets, which the plan masks in reports via `secrets` regardless.
    #[clap(long = "set", value_name = "KEY=VALUE")]
    pub set: Vec<String>,

    /// Write bounded, content-free geometry and sequence metadata per failed step.
    #[clap(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub on_failure_dump: Option<PathBuf>,

    /// Include terminal pixels, grid, transcript and presenter trace from a trusted fixture.
    /// Plans that declare secrets refuse this option before executing steps.
    #[clap(long, requires = "on_failure_dump")]
    pub include_failure_content: bool,

    /// Shell program for the session's initial window; the headless default when omitted.
    #[clap(last = true, value_name = "SHELL")]
    pub shell: Vec<String>,
}

/// Options for listing discoverable Vivido instances.
#[cfg(any(unix, windows))]
#[derive(Args, Debug, Default)]
pub struct ListOptions {
    /// Include headed instances in addition to headless sessions.
    #[clap(long)]
    pub all: bool,

    /// Emit one bounded JSON document instead of the legacy text format.
    #[clap(long)]
    pub json: bool,
}

/// Options for the non-mutating health check.
#[cfg(any(unix, windows))]
#[derive(Args, Debug)]
pub struct DoctorOptions {
    /// Exact registered automation/session name.
    #[clap(short = 't', long = "target", value_name = "NAME")]
    pub target: String,

    /// Emit structured JSON. Reserved for a future human renderer when omitted.
    #[clap(long, default_value_t = true)]
    pub json: bool,
}

/// Options for creating a local diagnostic bundle.
#[cfg(any(unix, windows))]
#[derive(Args, Debug)]
pub struct DebugBundleOptions {
    /// Exact registered automation/session name.
    #[clap(short = 't', long = "target", value_name = "NAME")]
    pub target: String,

    /// Destination ZIP path. The file is created atomically and never written to stdout.
    #[clap(long, value_hint = ValueHint::FilePath)]
    pub output: PathBuf,

    /// Include a rendered screenshot; potentially sensitive.
    #[clap(long)]
    pub include_screenshot: bool,

    /// Include the structured terminal grid; potentially sensitive.
    #[clap(long)]
    pub include_grid: bool,

    /// Include the retained terminal transcript; potentially sensitive.
    #[clap(long)]
    pub include_transcript: bool,

    /// Include a bounded tail of Vivido's own log; potentially sensitive.
    #[clap(long)]
    pub include_log: bool,
}

/// Insert internal re-exec flags before `-e`, whose variadic values must remain last.
#[cfg(any(target_os = "macos", windows))]
pub fn headless_reexec_args(
    mut arguments: Vec<std::ffi::OsString>,
    readiness_handle: usize,
    session: &str,
) -> Vec<std::ffi::OsString> {
    use std::ffi::{OsStr, OsString};

    let insertion = arguments
        .iter()
        .position(|argument| {
            if argument == OsStr::new("-e") || argument == OsStr::new("--command") {
                return true;
            }
            let argument = argument.to_string_lossy();
            argument.starts_with("--command=")
                || argument.strip_prefix("-e").is_some_and(|value| !value.is_empty())
        })
        .unwrap_or(arguments.len());
    arguments.splice(
        insertion..insertion,
        [
            OsString::from("--__headless-server-handle"),
            OsString::from(readiness_handle.to_string()),
            OsString::from("--__resolved-session"),
            OsString::from(session),
        ],
    );
    arguments
}

/// Send a message to the Vivido socket.
#[cfg(any(unix, windows))]
#[derive(Args, Debug)]
pub struct MessageOptions {
    /// IPC endpoint override (a filesystem path on Unix, a named-pipe path on Windows).
    #[clap(short, long, value_hint = ValueHint::FilePath)]
    pub socket: Option<PathBuf>,

    /// Name of the session to talk to [default: $VIVIDO_SESSION or $VIVIDA_TARGET, else the only
    /// session].
    #[clap(short = 't', long, value_name = "NAME", conflicts_with = "socket")]
    pub target: Option<String>,

    /// Message which should be sent.
    #[clap(subcommand)]
    pub message: SocketMessage,
}

/// Available socket messages.
#[cfg(any(unix, windows))]
#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum SocketMessage {
    /// Create a new window in the same Vivido process.
    CreateWindow(WindowOptions),

    /// Close one window, terminating its terminal without stopping the instance.
    CloseWindow(IpcCloseWindow),

    /// Shut down the Vivido instance, closing every window.
    Quit,

    /// Check IPC liveness.
    Ping,

    /// Reset parser and client-controlled terminal state for one window.
    ResetTerminal(IpcTarget),

    /// Replace one terminal process while preserving its stable window identity.
    RestartTerminal(IpcTarget),

    /// Update the Vivido configuration.
    Config(IpcConfig),

    /// Read runtime Vivido configuration.
    GetConfig(IpcGetConfig),

    /// Type literal text into a terminal.
    Typing(IpcTyping),
    /// Deliver one sequence-guarded input batch and wait for an observation.
    Act {
        /// Read the bounded JSON request from this file (standard input when omitted).
        #[clap(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },

    /// Read the application's semantic cell regions for the current viewport generation.
    SemanticRegions(IpcTarget),

    /// Replace one terminal application's bounded semantic cell regions.
    PublishRegions {
        /// JSON publication containing the observed incarnation and screen sequence (stdin by
        /// default).
        #[clap(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },

    /// Grant a time-limited control lease. The credential is written to a new private file.
    GrantControl {
        /// Grant specification as JSON (stdin by default).
        #[clap(long, value_name = "PATH")]
        file: Option<PathBuf>,
        /// New credential path in the owner's private directory.
        #[clap(long, value_name = "PATH")]
        output: PathBuf,
    },

    /// Revoke a control lease by window, incarnation and lease ID (JSON).
    RevokeControl {
        /// Revocation as JSON (stdin by default).
        #[clap(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },

    /// Run one request over a connection restricted to the supplied lease.
    ScopedControl {
        /// Private lease credential from grant-control.
        #[clap(long, value_name = "PATH")]
        lease: PathBuf,
        /// JSON with method and params (stdin by default).
        #[clap(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },

    /// Read terminal text.
    GetText(IpcGetText),

    /// Find pattern matches with cell and pixel rectangles.
    FindText(IpcFindText),

    /// Run one shell command in a window's working directory and report its result.
    Exec(IpcExec),

    /// Capture the last displayed terminal frame.
    Screenshot(IpcScreenshot),

    /// Print supported automation methods, events, and limits.
    Capabilities,

    /// Execute a bounded JSON automation plan over one IPC connection.
    RunPlan(IpcRunPlan),

    /// Activate, settle, and capture a window in one client operation.
    Capture(IpcCapture),

    /// Send one mode-aware key to a terminal.
    Key(IpcKey),

    /// Paste literal text into a terminal.
    Paste(IpcPaste),

    /// Copy a local file to the remote receiver bound to a window, as a drag would.
    ///
    /// Waits for the receiver's result and prints it as JSON, including the committed path on
    /// the remote host when the receiver reports one. Nothing is typed unless `--type-path` asks.
    DropFile(IpcDropFile),

    /// Send a mouse action to a terminal or Vivido UI.
    Mouse(IpcMouse),

    /// Resize a terminal window.
    Resize(IpcResize),

    /// Move and optionally resize a window's outer frame.
    SetGeometry(IpcSetGeometry),

    /// Map or unmap a window without destroying it.
    SetVisible(IpcSetVisible),

    /// Set a window's stacking level.
    SetLevel(IpcSetLevel),

    /// Request real operating-system focus for a window.
    Focus(IpcTarget),

    /// Send an explicit signal to the foreground process group.
    Signal(IpcSignal),

    /// List all windows in deterministic creation order.
    ListWindows,

    /// Inspect one terminal window.
    Inspect(IpcTarget),

    /// Capture one correlated, metadata-only diagnostic snapshot.
    Diagnose(IpcDiagnose),

    /// Inspect or trace the Vivid presenter.
    Vivid {
        #[clap(subcommand)]
        /// Vivid inspection or wait operation to execute.
        command: IpcVividCommand,
    },

    /// Read a structured terminal grid snapshot or delta.
    GetGrid(IpcGetGrid),

    /// Wait for terminal state or output.
    Wait(IpcWait),

    /// Read retained sanitized PTY output.
    Transcript(IpcTranscript),

    /// Stream automation events until interrupted.
    Subscribe(IpcSubscribe),
}

/// Report format for the client-side `run-plan` composite command.
#[cfg(any(unix, windows))]
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcPlanReport {
    /// NDJSON step events on stdout (the historical output).
    Ndjson,
    /// JUnit XML suite written to `--output`, in addition to the NDJSON events.
    Junit,
    /// SARIF 2.1.0 log written to `--output`, in addition to the NDJSON events.
    Sarif,
}

/// Parameters to the client-side `run-plan` composite command.
#[cfg(any(unix, windows))]
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct IpcRunPlan {
    /// JSON plan file. Omit this option or pass `-` to read standard input.
    #[clap(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub file: Option<PathBuf>,

    /// Validate the plan and advertised methods without executing any step.
    #[clap(long, conflicts_with = "preflight")]
    pub dry_run: bool,

    /// Execute observation steps only and report mutating steps as skipped.
    #[clap(long, conflicts_with = "dry_run")]
    pub preflight: bool,

    /// Report format. JUnit and SARIF always write `--output` and keep the NDJSON events
    /// on stdout.
    #[clap(long, value_enum, default_value = "ndjson")]
    pub report: IpcPlanReport,

    /// Destination file for `--report junit` or `--report sarif`.
    #[clap(long, value_name = "PATH", value_hint = ValueHint::FilePath)]
    pub output: Option<PathBuf>,

    /// Set a plan variable, overriding the plan's `vars`. Repeatable as `--set KEY=VALUE`.
    ///
    /// Values appear in the runner's process arguments; prefer plan files or restricted
    /// environments for secrets, which the plan masks in reports via `secrets` regardless.
    #[clap(long = "set", value_name = "KEY=VALUE")]
    pub set: Vec<String>,

    /// Write bounded, content-free geometry and sequence metadata per failed step.
    #[clap(long, value_name = "DIR", value_hint = ValueHint::DirPath)]
    pub on_failure_dump: Option<PathBuf>,

    /// Include terminal pixels, grid, transcript and presenter trace from a trusted fixture.
    /// Plans that declare secrets refuse this option before executing steps.
    #[clap(long, requires = "on_failure_dump")]
    pub include_failure_content: bool,
}

/// Parameters to the client-side `capture` composite command.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcCapture {
    /// Window ID for the capture.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    pub window_id: Option<u64>,

    /// Select and reveal the pane through an advertised host activation method.
    #[clap(long)]
    pub activate: bool,

    /// Require a frame newer than this sequence before capture.
    #[clap(long)]
    pub after_frame: Option<u64>,

    /// Wait for the terminal screen to remain unchanged; defaults to 250 ms when present.
    #[clap(
        long,
        value_name = "DURATION",
        num_args = 0..=1,
        default_missing_value = "250ms",
        value_parser = parse_ipc_duration
    )]
    pub stable: Option<u64>,

    /// Maximum wait time.
    #[clap(long, default_value = "30s", value_parser = parse_ipc_duration)]
    pub timeout: u64,
}

/// Versioned bounded automation plan consumed by `run-plan`.
#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IpcAutomationPlan {
    /// Version identifier for this value.
    pub version: u16,
    /// Suite name used by JUnit/SARIF reports; defaults to the plan file stem.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Named values substituted as `${name}` throughout the steps. `--set` overrides these.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vars: BTreeMap<String, String>,
    /// Variable names whose values are secrets: they are masked in reports and excerpts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secrets: Vec<String>,
    /// Other plan files whose steps run first, resolved relative to this file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include: Vec<PathBuf>,
    /// Ordered automation-plan steps.
    pub steps: Vec<IpcAutomationPlanStep>,
}

/// One sequential plan step.
#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IpcAutomationPlanStep {
    /// Identifier scoped to this value's owning context.
    pub id: String,
    /// Automation method name.
    pub method: String,
    #[serde(default = "default_plan_params")]
    /// Method parameters encoded as a JSON object.
    pub params: serde_json::Value,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    /// Bindings from reply JSON pointers to plan variable names.
    pub bind: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Optional condition controlling whether the step runs.
    pub when: Option<IpcPlanCondition>,
    #[serde(default)]
    /// Policy applied when this step fails.
    pub on_error: IpcPlanErrorPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    /// Optional post-step verification.
    pub verify: Option<IpcPlanVerification>,
    /// Assertion evaluated against the step's result after a successful action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assert: Option<IpcPlanAssertion>,
}

/// State assertion evaluated after a plan step's action succeeds.
///
/// A step carries at most the checks it needs: terminal-output checks, result-shape checks,
/// or both. Either check failing fails the step exactly like an action error, honoring the
/// step's `on_error` policy.
#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IpcPlanAssertion {
    /// Substring that must appear in terminal text within `timeout_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_contains: Option<String>,
    /// Window the text check reads: a window ID or a `{"$ref": alias}` reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<serde_json::Value>,
    /// How long the text check waits before failing.
    #[serde(default = "default_plan_assert_timeout")]
    pub timeout_ms: u64,
    /// Only inspect this many rows from the bottom of the viewport.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines_from_bottom: Option<u16>,
    /// JSON Pointer into the step's action result whose value must equal `result_equals`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_pointer: Option<String>,
    /// Expected value at `result_pointer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_equals: Option<serde_json::Value>,
}

#[cfg(any(unix, windows))]
const fn default_plan_assert_timeout() -> u64 {
    5_000
}

#[cfg(any(unix, windows))]
fn default_plan_params() -> serde_json::Value {
    serde_json::Value::Object(Default::default())
}

/// Equality condition evaluated against a previously bound plan-local alias.
#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IpcPlanCondition {
    /// Name of the plan variable being compared.
    pub reference: String,
    /// JSON value the referenced variable must equal.
    pub equals: serde_json::Value,
}

/// Failure policy for one plan step.
#[cfg(any(unix, windows))]
#[derive(Debug, Default, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IpcPlanErrorPolicy {
    #[default]
    /// Stop the plan when a step fails.
    Abort,
    /// Continue with subsequent steps after a failure.
    Continue,
}

/// Optional post-action frame confirmation and capture.
#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct IpcPlanVerification {
    /// Target window identifier or an automation-plan reference resolving to one.
    pub window_id: serde_json::Value,
    #[serde(default = "default_true")]
    /// Require the rendered frame to change.
    pub frame_changed: bool,
    #[serde(default)]
    /// Capture a screenshot for verification.
    pub screenshot: bool,
    #[serde(default = "default_ipc_timeout")]
    /// Maximum wait in milliseconds.
    pub timeout: u64,
}

#[cfg(any(unix, windows))]
const fn default_true() -> bool {
    true
}

#[cfg(any(unix, windows))]
// Thirty seconds accommodates shell startup and frame waits while bounding unattended clients.
const DEFAULT_IPC_TIMEOUT_MS: u64 = 30_000;

const fn default_ipc_timeout() -> u64 {
    DEFAULT_IPC_TIMEOUT_MS
}

/// A raw parent handle that can cross the event-loop proxy boundary.
///
/// Winit uses the same wrapper internally for child-window attributes. The handle is only
/// dereferenced by the windowing system on the main event-loop thread.
#[cfg(any(target_os = "macos", windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParentWindowHandle(RawWindowHandle);

#[cfg(any(target_os = "macos", windows))]
impl ParentWindowHandle {
    /// Wrap a raw handle for use as a child window's parent.
    ///
    /// # Safety
    ///
    /// The parent window must remain valid until after every child created with this handle has
    /// been destroyed.
    pub unsafe fn new(handle: RawWindowHandle) -> Self {
        Self(handle)
    }

    #[cfg(windows)]
    pub(crate) fn raw(self) -> RawWindowHandle {
        self.0
    }
}

// SAFETY: The constructor requires the owner to keep the parent alive, and Vivido only uses the
// handle to create the child on the main event-loop thread.
#[cfg(any(target_os = "macos", windows))]
unsafe impl Send for ParentWindowHandle {}
#[cfg(any(target_os = "macos", windows))]
// SAFETY: the constructor requires the parent to outlive children; shared handles are only consumed
// on the event-loop thread.
unsafe impl Sync for ParentWindowHandle {}

/// Subset of options that we pass to 'create-window' IPC subcommand.
#[derive(Serialize, Deserialize, Args, Default, Clone, Debug, PartialEq, Eq)]
pub struct WindowOptions {
    /// Present a `desktop-surface-v1` Vivid target instead of the terminal target.
    ///
    /// A window presents exactly one target profile for its lifetime, because a session has
    /// exactly one presentation target and the two describe different coordinate truths: a
    /// terminal has a grid, cell metrics, and anchors; a desktop has logical pixels and an output
    /// topology. A desktop window carries no shell.
    #[clap(long = "vivid-target", value_name = "TARGET", default_value = "terminal")]
    pub vivid_target: VividTarget,

    /// Stable IPC ID assigned to this window.
    ///
    /// When omitted, Vivido assigns the next ID from a small monotonic per-process counter, which
    /// is what lets a window ID also be an agent-mesh address segment. An ID named here is honored
    /// and the counter steps past it; one outside a one-based `u32` works for automation but
    /// leaves the window with no mesh address.
    #[cfg(any(unix, windows))]
    #[clap(short = 'w', long = "window-id", value_name = "WINDOW_ID")]
    pub ipc_window_id: Option<u64>,

    /// Map the window without taking keyboard focus from the active application.
    ///
    /// A window created as another application's pane must not steal the keyboard from the host
    /// that is about to position it.
    #[clap(long)]
    pub no_activate: bool,

    /// Terminal options which can be passed via IPC.
    #[clap(flatten)]
    pub terminal_options: TerminalOptions,

    #[clap(flatten)]
    /// Window options which could be passed via IPC.
    pub window_identity: WindowIdentity,

    #[clap(skip)]
    #[cfg(target_os = "macos")]
    /// The window tabbing identifier to use when building a window.
    pub window_tabbing_id: Option<String>,

    #[clap(skip)]
    #[serde(skip)]
    #[cfg(any(target_os = "macos", windows))]
    /// Parent window for an in-process embedded pane.
    pub parent_window: Option<ParentWindowHandle>,

    #[clap(skip)]
    #[cfg(not(any(target_os = "macos", windows)))]
    /// `ActivationToken` that we pass to winit.
    pub activation_token: Option<String>,

    /// Override configuration file options [example: 'cursor.style="Beam"'].
    #[clap(short = 'o', long, num_args = 1..)]
    option: Vec<String>,
}

impl WindowOptions {
    /// Get the parsed set of CLI config overrides.
    pub fn config_overrides(&self) -> ParsedOptions {
        ParsedOptions::from_options(&self.option)
    }

    /// Add a config override, as if it had been passed with `-o`.
    #[cfg(any(unix, windows))]
    pub fn push_override(&mut self, option: impl Into<String>) {
        self.option.push(option.into());
    }
}

/// Parameters to the `config` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcConfig {
    /// Configuration file options [example: 'cursor.style="Beam"'].
    #[clap(required = true, value_name = "CONFIG_OPTIONS")]
    pub options: Vec<String>,

    /// Window ID for the new config.
    ///
    /// Use `-1` to apply this change to all windows.
    #[clap(short, long, allow_hyphen_values = true, env = "VIVIDO_WINDOW_ID")]
    pub window_id: Option<i128>,

    /// Clear all runtime configuration changes.
    #[clap(short, long, conflicts_with = "options")]
    pub reset: bool,
}

/// Parameters to the `get-config` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcGetConfig {
    /// Window ID for the config request.
    ///
    /// Use `-1` to get the global config.
    #[clap(short, long, allow_hyphen_values = true, env = "VIVIDO_WINDOW_ID")]
    pub window_id: Option<i128>,
}

/// Parameters to the `typing` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct IpcTyping {
    /// Literal UTF-8 text to write to the terminal PTY.
    #[clap(required = true, value_name = "TEXT", allow_hyphen_values = true)]
    pub text: String,

    /// Window ID for terminal input.
    ///
    /// The focused window is used when no ID is specified.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    pub window_id: Option<u64>,

    /// Print the tagged PTY-write completion as JSON.
    #[clap(long)]
    #[serde(default, skip_serializing)]
    pub report: bool,
}

#[cfg(any(unix, windows))]
impl std::fmt::Debug for IpcTyping {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IpcTyping")
            .field("text", &format_args!("<{} bytes>", self.text.len()))
            .field("window_id", &self.window_id)
            .finish()
    }
}

/// Parameters to the `get-text` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcGetText {
    /// Number of latest physical terminal rows to return.
    ///
    /// The current visible viewport is returned when this is omitted.
    #[clap(long, value_parser = clap::value_parser!(u16).range(1..=1000))]
    #[serde(default)]
    pub rows: Option<u16>,

    /// Window ID for terminal text.
    ///
    /// The focused window is used when no ID is specified.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    #[serde(default)]
    pub window_id: Option<u64>,
}

/// Parameters to the `find-text` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcFindText {
    /// Literal text (or regular expression with `--regex`) to locate on the visible viewport.
    #[clap(long)]
    pub pattern: String,

    /// Treat the pattern as a regular expression instead of literal text.
    #[clap(long, default_value_t = false)]
    #[serde(default)]
    pub regex: bool,

    /// Window ID to search. Every window is searched when omitted.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    #[serde(default)]
    pub window_id: Option<u64>,

    /// Maximum matches returned per window, 1 through 100.
    #[clap(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(1..=100))]
    #[serde(default = "default_find_text_matches")]
    pub max_matches: u16,
}

#[cfg(any(unix, windows))]
const fn default_find_text_matches() -> u16 {
    50
}

/// Parameters to the `exec` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcExec {
    /// Shell command to run in the target window's working directory.
    #[clap(long)]
    pub command: String,

    /// Window whose working directory scopes the command.
    ///
    /// The focused window is used when no ID is specified.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    #[serde(default)]
    pub window_id: Option<u64>,

    /// Maximum wait for completion.
    #[clap(long, default_value = "60s", value_parser = parse_ipc_duration)]
    #[serde(default = "default_exec_timeout")]
    pub timeout: u64,
}

#[cfg(any(unix, windows))]
const fn default_exec_timeout() -> u64 {
    crate::exec::DEFAULT_EXEC_TIMEOUT_MS
}

/// Parameters to the `screenshot` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcScreenshot {
    /// Window ID for the screenshot.
    ///
    /// The focused window is used when no ID is specified.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    #[serde(default)]
    pub window_id: Option<u64>,

    /// Print capture metadata together with the private PNG path.
    #[clap(long)]
    #[serde(default, skip_serializing)]
    pub json: bool,
}

/// Common target selection for IPC commands.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcTarget {
    /// Window ID. The focused window is used when this is omitted.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    #[serde(default)]
    pub window_id: Option<u64>,
}

/// Parameters to the `close-window` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcCloseWindow {
    /// Window ID. The focused window is used when this is omitted.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    #[serde(default)]
    pub window_id: Option<u64>,

    /// Kill the child process group first, for children that ignore hangup.
    #[clap(short, long)]
    #[serde(default)]
    pub force: bool,
}

/// Parameters for a correlated diagnostic snapshot.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcDiagnose {
    /// Window ID. The focused window is used when this is omitted.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID")]
    pub window_id: Option<u64>,

    /// Maximum recent Vivid trace events to include.
    #[clap(long, default_value_t = 128, value_parser = clap::value_parser!(u16).range(1..=512))]
    pub trace_limit: u16,
}

/// Complete Vivid track identity used by inspection and waits.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcVividTrackIdentity {
    #[clap(long)]
    /// Session component of the complete Vivid owner identity.
    pub session_id: u64,
    #[clap(long)]
    /// Context component of the complete Vivid owner identity.
    pub context_id: u64,
    #[clap(long)]
    /// Surface component of the complete Vivid owner identity.
    pub surface_id: u64,
    #[clap(long)]
    /// Track component of the complete Vivid owner identity.
    pub track_id: u64,
}

/// Complete Vivid surface identity.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcVividSurfaceIdentity {
    #[clap(long)]
    /// Session component of the complete Vivid owner identity.
    pub session_id: u64,
    #[clap(long)]
    /// Context component of the complete Vivid owner identity.
    pub context_id: u64,
    #[clap(long)]
    /// Surface component of the complete Vivid owner identity.
    pub surface_id: u64,
}

/// Vivid presenter automation commands.
#[cfg(any(unix, windows))]
#[derive(Subcommand, Debug, Clone, PartialEq)]
pub enum IpcVividCommand {
    /// Inspect live Vivid sessions.
    Sessions(IpcTarget),
    /// Inspect owned Vivid surfaces.
    Surfaces(IpcTarget),
    /// Inspect one fully addressed Vivid surface.
    SurfaceStatus {
        #[clap(flatten)]
        /// Complete identity of the addressed object.
        identity: IpcVividSurfaceIdentity,
        #[clap(flatten)]
        /// Terminal window selection for this request.
        target: IpcTarget,
    },
    /// Inspect owned Vivid tracks.
    Tracks(IpcTarget),
    /// Inspect one fully addressed Vivid track.
    TrackStatus {
        #[clap(flatten)]
        /// Complete identity of the addressed object.
        identity: IpcVividTrackIdentity,
        #[clap(flatten)]
        /// Terminal window selection for this request.
        target: IpcTarget,
    },
    /// Inspect one owned Vivid scene.
    SceneStatus {
        #[clap(long)]
        /// Session component of the complete Vivid owner identity.
        session_id: u64,
        #[clap(flatten)]
        /// Terminal window selection for this request.
        target: IpcTarget,
    },
    /// Query bounded Vivid trace records.
    Trace(IpcVividTrace),
}

/// Vivid trace categories exposed to automation.
#[cfg(any(unix, windows))]
#[derive(ValueEnum, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IpcVividTraceCategory {
    /// Connection and authentication activity.
    Connection,
    /// Owned resource creation, closure, reset, and restart activity.
    Lifecycle,
    /// Flow-control activity.
    Flow,
    /// Media playback activity.
    Playback,
    /// Resource recovery activity.
    Recovery,
    /// Media decoding activity.
    Decode,
    /// Media rendering activity.
    Render,
}

/// Parameters for a bounded Vivid trace query or follow loop.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcVividTrace {
    #[clap(flatten)]
    #[serde(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
    #[clap(long, conflicts_with_all = ["tail", "before", "around"])]
    /// Exclusive lower sequence bound.
    pub after: Option<u64>,
    #[clap(long, conflicts_with_all = ["after", "before", "around"])]
    /// Select the most recent matching records.
    pub tail: bool,
    #[clap(long, conflicts_with_all = ["after", "tail", "around"])]
    /// Exclusive upper sequence bound.
    pub before: Option<u64>,
    #[clap(long, conflicts_with_all = ["after", "tail", "before", "follow"])]
    #[serde(skip_serializing)]
    /// Sequence around which to center the query.
    pub around: Option<u64>,
    #[clap(
        long,
        requires = "around",
        default_value_t = 64,
        value_parser = clap::value_parser!(u16).range(0..=512)
    )]
    #[serde(skip_serializing)]
    /// Number of preceding records to include.
    pub preceding: u16,
    #[clap(
        long,
        requires = "around",
        default_value_t = 64,
        value_parser = clap::value_parser!(u16).range(0..=512)
    )]
    #[serde(skip_serializing)]
    /// Number of following records to include.
    pub following: u16,
    #[clap(long, default_value_t = 128, value_parser = clap::value_parser!(u16).range(1..=512))]
    /// Maximum number of records to return.
    pub limit: u16,
    #[clap(long, default_value = "30s", value_parser = parse_ipc_duration)]
    /// Maximum wait in milliseconds.
    pub timeout: u64,
    #[clap(long, conflicts_with_all = ["tail", "before", "around"])]
    /// Continue waiting for newly available records.
    pub follow: bool,
    #[clap(long)]
    /// Session component of the complete Vivid owner identity.
    pub session_id: Option<u64>,
    #[clap(long, requires = "session_id")]
    /// Context component of the complete Vivid owner identity.
    pub context_id: Option<u64>,
    #[clap(long, requires = "context_id")]
    /// Surface component of the complete Vivid owner identity.
    pub surface_id: Option<u64>,
    #[clap(long, requires = "surface_id")]
    /// Track component of the complete Vivid owner identity.
    pub track_id: Option<u64>,
    #[clap(long, value_enum)]
    /// Optional trace-category filter.
    pub category: Option<IpcVividTraceCategory>,
    #[clap(long)]
    /// Restrict trace output to recovery-related events.
    pub recovery_only: bool,
}

/// Route for injected input.
#[cfg(any(unix, windows))]
#[derive(ValueEnum, Serialize, Deserialize, Default, Debug, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IpcInputRoute {
    /// Bypass Vivido bindings and encode input for the terminal application.
    #[default]
    Application,
    /// Process input through Vivido's normal UI input pipeline.
    Ui,
}

/// Parameters to the `key` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcKey {
    /// Unicode scalar or named key (Enter, Escape, ArrowUp, F1, and so on).
    #[clap(value_name = "KEY")]
    pub key: String,

    /// Comma-separated Ctrl, Alt, Shift, and Super modifiers.
    #[clap(long, value_delimiter = ',')]
    pub mods: Vec<String>,

    /// Number of key presses to send.
    #[clap(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=1000))]
    pub repeat: u16,

    /// Input routing mode.
    #[clap(long, value_enum, default_value_t)]
    pub route: IpcInputRoute,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,

    /// Print the tagged PTY-write completion as JSON.
    #[clap(long)]
    #[serde(default, skip_serializing)]
    pub report: bool,
}

/// Parameters to the `paste` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct IpcPaste {
    /// Literal UTF-8 text to paste.
    #[clap(required = true, value_name = "TEXT", allow_hyphen_values = true)]
    pub text: String,

    /// Input routing mode.
    #[clap(long, value_enum, default_value_t)]
    pub route: IpcInputRoute,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,

    /// Print the tagged PTY-write completion as JSON.
    #[clap(long)]
    #[serde(default, skip_serializing)]
    pub report: bool,
}

#[cfg(any(unix, windows))]
impl std::fmt::Debug for IpcPaste {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IpcPaste")
            .field("text", &format_args!("<{} bytes>", self.text.len()))
            .field("route", &self.route)
            .field("target", &self.target)
            .finish()
    }
}

/// Parameters to the `drop-file` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcDropFile {
    /// The local file to copy. Vivido opens it itself, as it does a dragged file; only its name
    /// and length reach the receiver.
    #[clap(required = true, value_name = "PATH")]
    pub path: PathBuf,

    /// Drop onto the surface at this cell, `COLUMN,ROW`, for a receiver bound to one surface
    /// (a remote desktop, say). Without it the window's whole-window binding receives the file.
    #[clap(long, value_name = "COLUMN,ROW", value_parser = parse_drop_cell)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<(u16, u16)>,

    /// Type the committed remote path into the terminal afterwards, exactly as a drag would.
    /// Off by default: the typed text lands in whatever has focus.
    #[clap(long)]
    #[serde(default)]
    pub type_path: bool,

    /// How long to wait for the receiver's result (for example 30s or 10m).
    #[clap(long, default_value = "10m", value_parser = parse_ipc_duration)]
    pub timeout: u64,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

#[cfg(any(unix, windows))]
fn parse_drop_cell(value: &str) -> Result<(u16, u16), String> {
    let (column, row) =
        value.split_once(',').ok_or_else(|| "expected COLUMN,ROW, e.g. 10,4".to_owned())?;
    let parse = |text: &str| text.trim().parse::<u16>().map_err(|error| error.to_string());
    Ok((parse(column)?, parse(row)?))
}

/// Mouse coordinate and modifier arguments.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
pub struct IpcMousePosition {
    /// Zero-based terminal cell column.
    #[clap(long, requires = "cell_row", conflicts_with_all = ["x", "y"])]
    pub cell_column: Option<u32>,

    /// Zero-based terminal cell row.
    #[clap(long, requires = "cell_column", conflicts_with_all = ["x", "y"])]
    pub cell_row: Option<u32>,

    /// Physical-pixel X coordinate in the client area.
    #[clap(long, requires = "y", conflicts_with_all = ["cell_column", "cell_row"])]
    pub x: Option<f64>,

    /// Physical-pixel Y coordinate in the client area.
    #[clap(long, requires = "x", conflicts_with_all = ["cell_column", "cell_row"])]
    pub y: Option<f64>,

    /// Horizontal fraction of the current client area, from 0 through 1.
    #[clap(
        long,
        requires = "relative_y",
        conflicts_with_all = ["cell_column", "cell_row", "x", "y"]
    )]
    pub relative_x: Option<f64>,

    /// Vertical fraction of the current client area, from 0 through 1.
    #[clap(
        long,
        requires = "relative_x",
        conflicts_with_all = ["cell_column", "cell_row", "x", "y"]
    )]
    pub relative_y: Option<f64>,

    /// Comma-separated Ctrl, Alt, Shift, and Super modifiers.
    #[clap(long, value_delimiter = ',')]
    pub mods: Vec<String>,

    /// Input routing mode.
    #[clap(long, value_enum, default_value_t)]
    pub route: IpcInputRoute,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Mouse button accepted by IPC.
#[cfg(any(unix, windows))]
#[derive(ValueEnum, Serialize, Deserialize, Default, Debug, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IpcMouseButton {
    #[default]
    /// The left direction, cell edge, or mouse button.
    Left,
    /// The middle mouse button.
    Middle,
    /// The right direction, cell edge, or mouse button.
    Right,
}

/// Mouse arguments requiring a button.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct IpcMouseButtonAction {
    /// Mouse button.
    #[clap(long, value_enum, default_value_t)]
    pub button: IpcMouseButton,

    #[clap(flatten)]
    /// Coordinates and routing information for this mouse action.
    pub position: IpcMousePosition,
}

/// Mouse scrolling arguments.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct IpcMouseScroll {
    /// Vertical scroll amount; positive values scroll up.
    #[clap(long, default_value_t = 0.0)]
    pub vertical: f64,

    /// Horizontal scroll amount; positive values scroll left.
    #[clap(long, default_value_t = 0.0)]
    pub horizontal: f64,

    #[clap(flatten)]
    /// Coordinates and routing information for this mouse action.
    pub position: IpcMousePosition,
}

/// Available mouse actions.
#[cfg(any(unix, windows))]
#[derive(Subcommand, Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum IpcMouseAction {
    /// Move the mouse pointer.
    Move(IpcMousePosition),
    /// A single mouse click.
    Click(IpcMouseButtonAction),
    /// Two consecutive mouse clicks.
    DoubleClick(IpcMouseButtonAction),
    /// Press a mouse button.
    Down(IpcMouseButtonAction),
    /// Release a mouse button.
    Up(IpcMouseButtonAction),
    /// Move with a mouse button held.
    Drag(IpcMouseButtonAction),
    /// Draw one bounded press/move/release gesture.
    Path(IpcMousePath),
    /// Change the visible scrollback offset.
    Scroll(IpcMouseScroll),
}

/// One physical-pixel point in a pointer path.
#[cfg(any(unix, windows))]
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct IpcMousePoint {
    /// Horizontal coordinate.
    pub x: f64,
    /// Vertical coordinate.
    pub y: f64,
}

#[cfg(any(unix, windows))]
impl std::str::FromStr for IpcMousePoint {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (x, y) =
            value.split_once(',').ok_or_else(|| String::from("mouse point must be X,Y"))?;
        let x = x.parse::<f64>().map_err(|_| String::from("mouse point X is not a number"))?;
        let y = y.parse::<f64>().map_err(|_| String::from("mouse point Y is not a number"))?;
        if !x.is_finite() || !y.is_finite() {
            return Err(String::from("mouse point coordinates must be finite"));
        }
        Ok(Self { x, y })
    }
}

/// Parameters for one complete physical-pixel pointer gesture.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct IpcMousePath {
    /// Ordered physical-pixel points, each written as X,Y.
    #[clap(long = "point", required = true, num_args = 2..=1000, value_name = "X,Y")]
    pub points: Vec<IpcMousePoint>,

    /// Mouse button held for the gesture.
    #[clap(long, value_enum, default_value_t)]
    pub button: IpcMouseButton,

    /// Comma-separated Ctrl, Alt, Shift, and Super modifiers.
    #[clap(long, value_delimiter = ',')]
    pub mods: Vec<String>,

    /// Input routing mode.
    #[clap(long, value_enum, default_value_t)]
    pub route: IpcInputRoute,

    /// Pace the complete gesture across this duration; omission preserves one-write delivery.
    #[clap(long, value_name = "DURATION", value_parser = parse_ipc_duration)]
    #[serde(default)]
    pub duration: Option<u64>,

    /// Wait for a frame newer than the pre-gesture frame before replying.
    #[clap(long)]
    #[serde(default)]
    pub wait_frame: bool,

    /// Maximum frame wait after the gesture.
    #[clap(long, default_value = "30s", value_parser = parse_ipc_duration)]
    #[serde(default = "default_ipc_timeout")]
    pub timeout: u64,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Parameters to the `mouse` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct IpcMouse {
    #[clap(subcommand)]
    /// Action to execute.
    pub action: IpcMouseAction,
}

/// Parameters to the `resize` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcResize {
    /// Exact terminal grid column count.
    #[clap(long, requires = "rows", conflicts_with_all = ["width", "height"], value_parser = clap::value_parser!(u16).range(2..))]
    pub columns: Option<u16>,

    /// Exact terminal grid row count.
    #[clap(long, requires = "columns", conflicts_with_all = ["width", "height"], value_parser = clap::value_parser!(u16).range(1..))]
    pub rows: Option<u16>,

    /// Exact physical client width in pixels.
    #[clap(long, requires = "height", conflicts_with_all = ["columns", "rows"], value_parser = clap::value_parser!(u32).range(1..))]
    pub width: Option<u32>,

    /// Exact physical client height in pixels.
    #[clap(long, requires = "width", conflicts_with_all = ["columns", "rows"], value_parser = clap::value_parser!(u32).range(1..))]
    pub height: Option<u32>,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Parameters to the `set-geometry` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcSetGeometry {
    /// Physical-pixel X coordinate of the outer frame's top-left corner.
    #[clap(long, requires = "y", allow_hyphen_values = true)]
    pub x: Option<i32>,

    /// Physical-pixel Y coordinate of the outer frame's top-left corner.
    #[clap(long, requires = "x", allow_hyphen_values = true)]
    pub y: Option<i32>,

    /// Exact physical client width in pixels.
    #[clap(long, requires = "height", value_parser = clap::value_parser!(u32).range(1..))]
    pub width: Option<u32>,

    /// Exact physical client height in pixels.
    #[clap(long, requires = "width", value_parser = clap::value_parser!(u32).range(1..))]
    pub height: Option<u32>,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Parameters to the `set_geometry_batch` IPC method.
///
/// Several geometry updates applied in one request, so a layout owner moving a whole window full
/// of panes commits them in a single pass instead of one window at a time. This method has no CLI
/// subcommand: it exists for the automation protocol.
#[cfg(any(unix, windows))]
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcSetGeometryBatch {
    /// The per-window geometry updates to apply together, in order.
    pub items: Vec<IpcSetGeometry>,
}

/// Parameters to the `set-visible` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcSetVisible {
    /// Map the window when true, unmap it when false.
    #[clap(long, action = ArgAction::Set, value_name = "BOOL")]
    pub visible: bool,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Window stacking level accepted by IPC.
#[cfg(any(unix, windows))]
#[derive(ValueEnum, Serialize, Deserialize, Default, Debug, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IpcWindowLevel {
    /// Ordered with ordinary windows by activation.
    #[default]
    Normal,
    /// Ordered above ordinary windows, including other applications'.
    AlwaysOnTop,
    /// Ordered below ordinary windows.
    AlwaysOnBottom,
}

#[cfg(any(unix, windows))]
impl From<IpcWindowLevel> for winit::window::WindowLevel {
    fn from(level: IpcWindowLevel) -> Self {
        match level {
            IpcWindowLevel::Normal => Self::Normal,
            IpcWindowLevel::AlwaysOnTop => Self::AlwaysOnTop,
            IpcWindowLevel::AlwaysOnBottom => Self::AlwaysOnBottom,
        }
    }
}

/// Parameters to the `set-level` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcSetLevel {
    /// Stacking level.
    #[clap(value_enum)]
    pub level: IpcWindowLevel,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Explicit Unix signals accepted by IPC.
#[cfg(any(unix, windows))]
#[derive(ValueEnum, Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
pub enum IpcSignalName {
    /// Send SIGINT.
    Int,
    /// Send SIGTERM.
    Term,
    /// Send SIGHUP.
    Hup,
    /// Send SIGQUIT.
    Quit,
    /// Send SIGTSTP.
    Tstp,
    /// Send SIGCONT.
    Cont,
    /// Send SIGWINCH.
    Winch,
    /// Send SIGKILL.
    Kill,
    /// Stop the addressed process or media playback.
    Stop,
}

/// Parameters to the `signal` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcSignal {
    /// Signal name without a SIG prefix.
    #[clap(value_enum, ignore_case = true)]
    pub signal: IpcSignalName,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Parameters to the `get-grid` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcGetGrid {
    /// First signed physical grid line in retained scrollback/live-screen coordinates.
    #[clap(
        long,
        allow_hyphen_values = true,
        requires = "row_count",
        conflicts_with = "since_screen"
    )]
    pub start_line: Option<i32>,

    /// Number of physical rows to return.
    #[clap(long, requires = "start_line", conflicts_with = "since_screen", value_parser = clap::value_parser!(u16).range(1..=1000))]
    pub row_count: Option<u16>,

    /// Return current viewport row replacements changed after this screen sequence.
    #[clap(long)]
    pub since_screen: Option<u64>,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

#[cfg(any(unix, windows))]
fn parse_ipc_duration(value: &str) -> Result<u64, String> {
    let value = value.trim();
    let (number, multiplier) = if let Some(number) = value.strip_suffix("ms") {
        (number, 1)
    } else if let Some(number) = value.strip_suffix('s') {
        (number, 1_000)
    } else if let Some(number) = value.strip_suffix('m') {
        (number, 60_000)
    } else if let Some(number) = value.strip_suffix('h') {
        (number, 3_600_000)
    } else {
        (value, 1)
    };
    let number = number.parse::<u64>().map_err(|_| format!("invalid duration {value:?}"))?;
    let milliseconds =
        number.checked_mul(multiplier).ok_or_else(|| format!("duration {value:?} is too large"))?;
    if (1..=86_400_000).contains(&milliseconds) {
        Ok(milliseconds)
    } else {
        Err(String::from("duration must be between 1ms and 24h"))
    }
}

/// Common timeout for wait commands, represented as milliseconds on the wire.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcWaitCommon {
    /// Maximum wait (for example 500ms, 30s, 2m, or 1h).
    #[clap(long, default_value = "30s", value_parser = parse_ipc_duration)]
    pub timeout: u64,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Viewport rectangle for scoped text waits, as `COL,ROW,WIDTH,HEIGHT` zero-based from the
/// visible top-left.
#[cfg(any(unix, windows))]
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpcTextRect {
    /// Grid column coordinate.
    pub col: u16,
    /// Grid row coordinate.
    pub row: u16,
    /// Width in this value's coordinate system.
    pub width: u16,
    /// Height in this value's coordinate system.
    pub height: u16,
}

#[cfg(any(unix, windows))]
impl std::str::FromStr for IpcTextRect {
    type Err = String;

    fn from_str(rect: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = rect.split(',').collect();
        let [col, row, width, height] = parts.as_slice() else {
            return Err(String::from("rect must be COL,ROW,WIDTH,HEIGHT"));
        };
        let parse = |part: &&str, name: &str| {
            part.parse::<u16>().map_err(|_| format!("rect {name} must be 0 through 65535"))
        };
        let rect = Self {
            col: parse(col, "col")?,
            row: parse(row, "row")?,
            width: parse(width, "width")?,
            height: parse(height, "height")?,
        };
        if rect.width == 0 || rect.width > 1000 || rect.height == 0 || rect.height > 1000 {
            return Err(String::from("rect width and height must be 1 through 1000"));
        }
        Ok(rect)
    }
}

/// Text wait parameters.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcWaitText {
    /// Text content carried by this value.
    pub text: String,
    #[clap(long)]
    #[serde(default)]
    /// Interpret the pattern as a regular expression.
    pub regex: bool,
    #[clap(long)]
    #[serde(default)]
    /// Require a screen sequence newer than this value.
    pub after_screen: Option<u64>,
    /// Restrict matching to one viewport row: 0 is the top row, -1 the bottom row.
    #[clap(long, conflicts_with = "rect", allow_hyphen_values = true)]
    #[serde(default)]
    pub line: Option<i32>,
    /// Restrict matching to a viewport rectangle as COL,ROW,WIDTH,HEIGHT.
    #[clap(long, value_name = "COL,ROW,WIDTH,HEIGHT", conflicts_with = "line")]
    #[serde(default)]
    pub rect: Option<IpcTextRect>,
    #[clap(flatten)]
    /// Window selection and timeout shared by this wait.
    pub common: IpcWaitCommon,
}

/// Output wait parameters.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcWaitOutput {
    /// Text or encoded bytes to match.
    pub pattern: String,
    #[clap(long, conflicts_with = "base64")]
    /// Interpret the pattern as a regular expression.
    pub regex: bool,
    #[clap(long, conflicts_with = "regex")]
    /// Interpret the pattern as base64-encoded bytes.
    pub base64: bool,
    #[clap(long)]
    /// Exclusive transcript byte offset from which to inspect output.
    pub after_offset: Option<u64>,
    #[clap(flatten)]
    /// Window selection and timeout shared by this wait.
    pub common: IpcWaitCommon,
}

/// Screen/frame sequence wait parameters.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcWaitSequence {
    #[clap(long)]
    /// Require a screen sequence newer than this value.
    pub after_screen: Option<u64>,
    #[clap(flatten)]
    /// Window selection and timeout shared by this wait.
    pub common: IpcWaitCommon,
}

/// Screen stability wait parameters.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcWaitStable {
    /// Required period without semantic screen changes.
    #[clap(long, default_value = "250ms", value_parser = parse_ipc_duration)]
    pub quiet: u64,
    #[clap(long)]
    /// Require a screen sequence newer than this value.
    pub after_screen: Option<u64>,
    #[clap(flatten)]
    /// Window selection and timeout shared by this wait.
    pub common: IpcWaitCommon,
}

/// Frame wait parameters.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcWaitFrame {
    #[clap(long)]
    /// Require a frame sequence newer than this value.
    pub after_frame: Option<u64>,
    #[clap(flatten)]
    /// Window selection and timeout shared by this wait.
    pub common: IpcWaitCommon,
}

/// Available wait conditions.
#[cfg(any(unix, windows))]
#[derive(Subcommand, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IpcWaitCondition {
    /// Wait for terminal text.
    Text(IpcWaitText),
    /// Wait for transcript output.
    Output(IpcWaitOutput),
    /// Wait for a newer screen sequence.
    ScreenChange(IpcWaitSequence),
    /// Wait for the screen to remain unchanged.
    ScreenStable(IpcWaitStable),
    /// Wait for the next presented terminal frame.
    Frame(IpcWaitFrame),
    /// Wait for an addressed Vivid track condition.
    VividTrack(IpcWaitVividTrack),
    /// Wait for the terminal process to exit.
    Exit(IpcWaitCommon),
    /// Block until the shell sits at a prompt. Requires OSC 133 shell integration; a shell
    /// that never emits markers never resolves this wait.
    Prompt(IpcWaitCommon),
    /// Block until the running command finishes, reporting its exit code. Resolves on the
    /// next finish after registration, never on a command that already finished.
    CommandFinish(IpcWaitCommon),
}

/// Named Vivid track conditions. The IPC v2 wire retains its registered numeric values.
#[cfg(any(unix, windows))]
#[derive(ValueEnum, Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IpcVividWaitCondition {
    /// Wait for a revision newer than the supplied value.
    RevisionAfter,
    /// Wait for the requested track milestones.
    Milestones,
    /// Wait for a newer presentation sequence.
    PresentationAfter,
    /// Wait for a later presentation timestamp.
    PtsAfter,
    /// Wait for the playback clock to start.
    ClockStarted,
    /// Wait for buffered playback to end.
    BufferedEnded,
    /// Wait for channel acceptance.
    ChannelAccepted,
    /// Wait for channel detachment.
    ChannelDetached,
    /// Wait for the addressed track to be lost.
    TrackLost,
}

#[cfg(any(unix, windows))]
impl IpcVividWaitCondition {
    /// Return this condition's numeric wire identifier.
    pub fn wire_value(self) -> u64 {
        match self {
            Self::RevisionAfter => 1,
            Self::Milestones => 2,
            Self::PresentationAfter => 3,
            Self::PtsAfter => 4,
            Self::ClockStarted => 5,
            Self::BufferedEnded => 6,
            Self::ChannelAccepted => 7,
            Self::ChannelDetached => 8,
            Self::TrackLost => 9,
        }
    }

    /// Whether this condition requires an accompanying comparison value.
    pub fn requires_value(self) -> bool {
        matches!(
            self,
            Self::RevisionAfter | Self::Milestones | Self::PresentationAfter | Self::PtsAfter
        )
    }
}

/// Parameters for a generation-scoped Vivid track wait.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcWaitVividTrack {
    #[clap(value_enum)]
    /// Condition that completes this wait.
    pub condition: IpcVividWaitCondition,

    #[clap(flatten)]
    /// Complete identity of the addressed object.
    pub identity: IpcVividTrackIdentity,

    #[clap(long)]
    /// Expected generation of the addressed media channel.
    pub channel_generation: u64,

    /// Threshold or milestone mask for value-bearing conditions.
    #[clap(long)]
    pub value: Option<u64>,

    #[clap(long, default_value = "30s", value_parser = parse_ipc_duration)]
    /// Maximum wait in milliseconds.
    pub timeout: u64,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Parameters to the `wait` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcWait {
    #[clap(subcommand)]
    /// Condition that completes this wait.
    pub condition: IpcWaitCondition,
}

/// Parameters to the `transcript` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IpcTranscript {
    /// First retained byte offset. Omit to request the newest bytes.
    #[clap(long)]
    pub after_offset: Option<u64>,

    /// Maximum returned byte count.
    #[clap(long, default_value_t = 65_536, value_parser = clap::value_parser!(u32).range(1..=1_048_576))]
    pub max_bytes: u32,

    /// Write exact decoded bytes instead of JSON metadata.
    #[clap(long)]
    pub raw: bool,

    #[clap(flatten)]
    /// Terminal window selection for this request.
    pub target: IpcTarget,
}

/// Parameters to the `subscribe` IPC subcommand.
#[cfg(any(unix, windows))]
#[derive(Args, Serialize, Deserialize, Default, Debug, Clone, PartialEq, Eq)]
pub struct IpcSubscribe {
    /// Window ID. The focused window is used when omitted.
    #[clap(short, long, env = "VIVIDO_WINDOW_ID", conflicts_with = "all")]
    pub window_id: Option<u64>,

    /// Subscribe to every window and process lifecycle event.
    #[clap(long, conflicts_with = "window_id")]
    pub all: bool,

    /// Comma-separated event kinds. Omit for all kinds.
    #[clap(long, value_delimiter = ',')]
    pub events: Vec<String>,

    /// Replay matching events newer than this global event sequence.
    #[clap(long)]
    pub since_event: Option<u64>,
}

/// Parsed CLI config overrides.
#[derive(Debug, Default)]
pub struct ParsedOptions {
    config_options: Vec<(String, Value)>,
}

impl ParsedOptions {
    /// Parse CLI config overrides.
    pub fn from_options(options: &[String]) -> Self {
        let mut config_options = Vec::new();

        for option in options {
            let parsed = match toml::from_str(option) {
                Ok(parsed) => parsed,
                Err(err) => {
                    eprintln!("Ignoring invalid CLI option '{option}': {err}");
                    continue;
                },
            };
            config_options.push((option.clone(), parsed));
        }

        Self { config_options }
    }

    /// Apply CLI config overrides, removing broken ones.
    pub fn override_config(&mut self, config: &mut UiConfig) {
        let mut i = 0;
        while i < self.config_options.len() {
            let (option, parsed) = &self.config_options[i];
            match config.replace(parsed.clone()) {
                Err(err) => {
                    error!(
                        target: LOG_TARGET_IPC_CONFIG,
                        "Unable to override option '{option}': {err}"
                    );
                    self.config_options.swap_remove(i);
                },
                Ok(_) => i += 1,
            }
        }
    }

    /// Apply CLI config overrides to a CoW config.
    pub fn override_config_rc(&mut self, config: Rc<UiConfig>) -> Rc<UiConfig> {
        // Skip clone without write requirement.
        if self.config_options.is_empty() {
            return config;
        }

        // Override cloned config.
        let mut config = (*config).clone();
        self.override_config(&mut config);

        Rc::new(config)
    }
}

impl Deref for ParsedOptions {
    type Target = Vec<(String, Value)>;

    fn deref(&self) -> &Self::Target {
        &self.config_options
    }
}

impl DerefMut for ParsedOptions {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.config_options
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(unix, not(target_os = "macos")))]
    use std::fs::File;
    #[cfg(all(unix, not(target_os = "macos")))]
    use std::io::{Read, Write};

    use std::ffi::OsString;

    use clap::{Command, CommandFactory, FromArgMatches};
    #[cfg(all(unix, not(target_os = "macos")))]
    use clap_complete::Shell;
    use toml::Table;

    /// Parse as the binary does, minus environment fallbacks: `VIVIDO_WINDOW_ID` is set whenever
    /// the tests run inside a Vivido window and would otherwise fill every omitted `--window-id`.
    fn parse_options<I, T>(arguments: I) -> Result<Options, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        fn without_env(command: Command) -> Command {
            command.mut_args(|arg| arg.env(None)).mut_subcommands(without_env)
        }

        let mut matches = without_env(Options::command()).try_get_matches_from(arguments)?;
        Options::from_arg_matches_mut(&mut matches)
    }

    #[test]
    fn dynamic_title_ignoring_options_by_default() {
        let mut config = UiConfig::default();
        let old_dynamic_title = config.window.dynamic_title;

        Options::default().override_config(&mut config);

        assert_eq!(old_dynamic_title, config.window.dynamic_title);
    }

    #[test]
    fn dynamic_title_not_overridden_by_config() {
        let mut config = UiConfig::default();

        config.window.identity.title = "foo".to_owned();
        Options::default().override_config(&mut config);

        assert!(config.window.dynamic_title);
    }

    #[test]
    fn valid_option_as_value() {
        // Test with a single field.
        let value: Value = toml::from_str("field=true").unwrap();

        let mut table = Table::new();
        table.insert(String::from("field"), Value::Boolean(true));

        assert_eq!(value, Value::Table(table));

        // Test with nested fields
        let value: Value = toml::from_str("parent.field=true").unwrap();

        let mut parent_table = Table::new();
        parent_table.insert(String::from("field"), Value::Boolean(true));
        let mut table = Table::new();
        table.insert(String::from("parent"), Value::Table(parent_table));

        assert_eq!(value, Value::Table(table));
    }

    #[test]
    fn invalid_option_as_value() {
        let value = toml::from_str::<Value>("}");
        assert!(value.is_err());
    }

    #[test]
    fn float_option_as_value() {
        let value: Value = toml::from_str("float=3.4").unwrap();

        let mut expected = Table::new();
        expected.insert(String::from("float"), Value::Float(3.4));

        assert_eq!(value, Value::Table(expected));
    }

    #[test]
    fn parse_instance_class() {
        let class = parse_class("one").unwrap();
        assert_eq!(class.general, "one");
        assert_eq!(class.instance, "one");
    }

    #[test]
    fn parse_general_class() {
        let class = parse_class("one,two").unwrap();
        assert_eq!(class.general, "one");
        assert_eq!(class.instance, "two");
    }

    #[test]
    fn parse_invalid_class() {
        let class = parse_class("one,two,three");
        assert!(class.is_err());
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn headless_reexec_preserves_fully_populated_options() {
        let original = [
            "--headless",
            "--session",
            "build",
            "--headless-size",
            "1024x768px",
            "--print-events",
            "--hold",
            "--title",
            "agent",
            "-o",
            "window.padding.x=7",
            "-e",
            "powershell.exe",
            "-NoLogo",
        ];
        let mut arguments = vec![std::ffi::OsString::from("vivido")];
        arguments.extend(headless_reexec_args(
            original.into_iter().map(Into::into).collect(),
            1234,
            "build",
        ));
        let options = parse_options(arguments).unwrap();

        assert!(options.headless);
        assert_eq!(options.session.as_deref(), Some("build"));
        assert_eq!(options.headless_size, Some(HeadlessSize::Pixels { width: 1024, height: 768 }));
        assert!(options.print_events);
        assert!(options.window_options.terminal_options.hold);
        assert_eq!(options.window_options.window_identity.title.as_deref(), Some("agent"));
        assert_eq!(options.window_options.option, ["window.padding.x=7"]);
        assert_eq!(options.window_options.terminal_options.command, ["powershell.exe", "-NoLogo"]);
        assert_eq!(options.headless_server_handle, Some(1234));
        assert_eq!(options.resolved_session.as_deref(), Some("build"));
        assert!(options.subcommands.is_none());

        let arguments = headless_reexec_args(
            ["--headless", "--command=powershell.exe", "-NoLogo"]
                .into_iter()
                .map(Into::into)
                .collect(),
            5678,
            "attached-command",
        );
        let handle_index =
            arguments.iter().position(|argument| argument == "--__headless-server-handle").unwrap();
        let command_index =
            arguments.iter().position(|argument| argument == "--command=powershell.exe").unwrap();
        assert!(handle_index < command_index, "internal flags must precede an attached command");
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_drop_file_message() {
        let options = parse_options([
            "vivido",
            "msg",
            "drop-file",
            "build/firmware.bin",
            "--window-id",
            "12",
            "--at",
            "10,4",
            "--type-path",
            "--timeout",
            "30s",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::DropFile(IpcDropFile {
                path: PathBuf::from("build/firmware.bin"),
                at: Some((10, 4)),
                type_path: true,
                timeout: 30_000,
                target: IpcTarget { window_id: Some(12) },
            })
        );

        // Defaults: the whole-window binding, nothing typed, ten minutes.
        let options =
            parse_options(["vivido", "msg", "drop-file", "/tmp/x", "--window-id", "1"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::DropFile(params) = message.message else {
            panic!("expected drop-file");
        };
        assert_eq!((params.at, params.type_path, params.timeout), (None, false, 600_000));

        for bad in ["10", "a,b", "10,-1", "70000,1"] {
            assert!(parse_drop_cell(bad).is_err(), "{bad}");
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_typing_message() {
        let options =
            parse_options(["vivido", "msg", "typing", "--window-id", "42", "echo hello"]).unwrap();

        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::Typing(IpcTyping {
                text: String::from("echo hello"),
                window_id: Some(42),
                report: false,
            })
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_vivid_trace_historical_selectors() {
        let options = parse_options([
            "vivido",
            "msg",
            "vivid",
            "trace",
            "--around",
            "420",
            "--preceding",
            "64",
            "--following",
            "16",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Vivid { command: IpcVividCommand::Trace(trace) } = message.message
        else {
            panic!("expected Vivid trace command");
        };
        assert_eq!(trace.around, Some(420));
        assert_eq!(trace.preceding, 64);
        assert_eq!(trace.following, 16);

        assert!(parse_options(["vivido", "msg", "vivid", "trace", "--tail"]).is_ok());
        assert!(parse_options(["vivido", "msg", "vivid", "trace"]).is_ok());

        assert!(
            parse_options(["vivido", "msg", "vivid", "trace", "--tail", "--before", "420",])
                .is_err()
        );
        assert!(
            parse_options(["vivido", "msg", "vivid", "trace", "--around", "420", "--follow",])
                .is_err()
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_assigned_window_ids() {
        let options = parse_options(["vivido", "--window-id", "1234"]).unwrap();
        assert_eq!(options.window_options.ipc_window_id, Some(1234));

        let options =
            parse_options(["vivido", "msg", "create-window", "--window-id", "5678"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::CreateWindow(window_options) = message.message else {
            panic!("expected create-window message");
        };
        assert_eq!(window_options.ipc_window_id, Some(5678));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_close_window() {
        let options =
            parse_options(["vivido", "msg", "close-window", "-w", "2", "--force"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::CloseWindow(IpcCloseWindow { window_id: Some(2), force: true })
        );

        let options = parse_options(["vivido", "msg", "close-window"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::CloseWindow(IpcCloseWindow { window_id: None, force: false })
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_test_runner() {
        let options = parse_options([
            "vivido",
            "test",
            "--session",
            "smoke",
            "--keep-failed",
            "--report",
            "junit",
            "--output",
            "results.xml",
            "--file",
            "plan.json",
            "--headless-size",
            "120x40",
            "--artifacts-dir",
            "artifacts",
            "--",
            "sh",
            "-c",
            "echo hi",
        ])
        .unwrap();
        let Some(Subcommands::Test(test)) = options.subcommands else {
            panic!("expected test subcommand");
        };
        assert_eq!(
            test,
            IpcTest {
                file: Some(PathBuf::from("plan.json")),
                session: Some(String::from("smoke")),
                headless_size: HeadlessSize::Cells { columns: 120, lines: 40 },
                keep_failed: true,
                deterministic: false,
                report: IpcPlanReport::Junit,
                output: Some(PathBuf::from("results.xml")),
                artifacts_dir: Some(PathBuf::from("artifacts")),
                shell: vec![String::from("sh"), String::from("-c"), String::from("echo hi"),],
                set: Vec::new(),
                on_failure_dump: None,
                include_failure_content: false,
            }
        );

        // Defaults: generated session name, headless default shell, NDJSON report.
        let options = parse_options(["vivido", "test"]).unwrap();
        let Some(Subcommands::Test(test)) = options.subcommands else {
            panic!("expected test subcommand");
        };
        assert_eq!(test.session, None);
        assert!(!test.keep_failed);
        assert_eq!(test.report, IpcPlanReport::Ndjson);
        assert_eq!(test.headless_size, HeadlessSize::Cells { columns: 100, lines: 30 });
        assert!(test.shell.is_empty());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_ephemeral_headless_session() {
        let options =
            parse_options(["vivido", "--headless", "--ephemeral", "--session", "temp_test"])
                .unwrap();
        assert!(options.headless);
        assert!(options.ephemeral);
        assert_eq!(options.session.as_deref(), Some("temp_test"));

        // Ephemeral teardown only means something for a headless session.
        assert!(parse_options(["vivido", "--ephemeral"]).is_err());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_semantic_waits() {
        let options =
            parse_options(["vivido", "msg", "wait", "prompt", "--timeout", "5s"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Wait(wait) = message.message else {
            panic!("expected wait message");
        };
        assert_eq!(
            wait.condition,
            IpcWaitCondition::Prompt(IpcWaitCommon {
                timeout: 5_000,
                target: IpcTarget::default()
            })
        );

        let options = parse_options([
            "vivido",
            "msg",
            "wait",
            "command-finish",
            "--window-id",
            "3",
            "--timeout",
            "30s",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Wait(wait) = message.message else {
            panic!("expected wait message");
        };
        assert_eq!(
            wait.condition,
            IpcWaitCondition::CommandFinish(IpcWaitCommon {
                timeout: 30_000,
                target: IpcTarget { window_id: Some(3) },
            })
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_scoped_text_waits() {
        let options =
            parse_options(["vivido", "msg", "wait", "text", "PS>", "--line", "-1"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Wait(wait) = message.message else {
            panic!("expected wait message");
        };
        let IpcWaitCondition::Text(text) = wait.condition else {
            panic!("expected text wait");
        };
        assert_eq!(text.line, Some(-1));
        assert_eq!(text.rect, None);

        let options = parse_options([
            "vivido",
            "msg",
            "wait",
            "text",
            "Submit",
            "--rect",
            "40,12,6,1",
            "--regex",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Wait(wait) = message.message else {
            panic!("expected wait message");
        };
        let IpcWaitCondition::Text(text) = wait.condition else {
            panic!("expected text wait");
        };
        assert_eq!(text.rect, Some(IpcTextRect { col: 40, row: 12, width: 6, height: 1 }));
        assert!(text.regex);

        // A wait reads one scope: line and rect conflict.
        assert!(
            parse_options([
                "vivido", "msg", "wait", "text", "x", "--line", "2", "--rect", "0,0,4,4",
            ])
            .is_err()
        );
        assert!(
            parse_options(["vivido", "msg", "wait", "text", "x", "--rect", "0,0,0,4"]).is_err()
        );
        assert!("10,10,80,24".parse::<IpcTextRect>().is_ok());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn typing_debug_redacts_input() {
        let typing = IpcTyping { text: String::from("secret"), window_id: Some(42), report: false };
        let debug = format!("{typing:?}");

        assert!(!debug.contains("secret"));
        assert!(debug.contains("6 bytes"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_window_layout_messages() {
        let options = parse_options([
            "vivido",
            "msg",
            "set-geometry",
            "--x",
            "-100",
            "--y",
            "24",
            "--width",
            "800",
            "--height",
            "600",
            "--window-id",
            "42",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::SetGeometry(IpcSetGeometry {
                x: Some(-100),
                y: Some(24),
                width: Some(800),
                height: Some(600),
                target: IpcTarget { window_id: Some(42) },
            })
        );

        let options = parse_options([
            "vivido",
            "msg",
            "set-visible",
            "--visible",
            "false",
            "--window-id",
            "42",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::SetVisible(IpcSetVisible {
                visible: false,
                target: IpcTarget { window_id: Some(42) },
            })
        );

        let options =
            parse_options(["vivido", "msg", "set-level", "always-on-top", "--window-id", "42"])
                .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::SetLevel(IpcSetLevel {
                level: IpcWindowLevel::AlwaysOnTop,
                target: IpcTarget { window_id: Some(42) },
            })
        );

        // A lone coordinate is not a position.
        assert!(parse_options(["vivido", "msg", "set-geometry", "--x", "10"]).is_err());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_capture_messages() {
        let options =
            parse_options(["vivido", "msg", "get-text", "--rows", "1000", "--window-id", "42"])
                .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::GetText(IpcGetText { rows: Some(1000), window_id: Some(42) })
        );

        let options = parse_options(["vivido", "msg", "screenshot", "--window-id", "42"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::Screenshot(IpcScreenshot { window_id: Some(42), json: false })
        );

        let options = parse_options([
            "vivido",
            "msg",
            "mouse",
            "path",
            "--point",
            "10,20",
            "30,40",
            "--route",
            "ui",
            "--window-id",
            "42",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Mouse(IpcMouse { action: IpcMouseAction::Path(path) }) = message.message
        else {
            panic!("expected mouse path");
        };
        assert_eq!(path.points.len(), 2);
        assert_eq!(path.points[0], IpcMousePoint { x: 10.0, y: 20.0 });
        assert_eq!(path.target.window_id, Some(42));
        assert_eq!(path.duration, None);
        assert!(!path.wait_frame);

        let options = parse_options([
            "vivido",
            "msg",
            "mouse",
            "path",
            "--point",
            "10,20",
            "30,40",
            "--duration",
            "250ms",
            "--wait-frame",
            "--timeout",
            "2s",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Mouse(IpcMouse { action: IpcMouseAction::Path(path) }) = message.message
        else {
            panic!("expected mouse path");
        };
        assert_eq!(path.duration, Some(250));
        assert!(path.wait_frame);
        assert_eq!(path.timeout, 2_000);

        let options = parse_options([
            "vivido",
            "msg",
            "mouse",
            "click",
            "--relative-x",
            "0.5",
            "--relative-y",
            "1",
            "--route",
            "ui",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Mouse(IpcMouse { action: IpcMouseAction::Click(click) }) =
            message.message
        else {
            panic!("expected mouse click");
        };
        assert_eq!(click.position.relative_x, Some(0.5));
        assert_eq!(click.position.relative_y, Some(1.0));

        let options =
            parse_options(["vivido", "msg", "run-plan", "--file", "plan.json", "--preflight"])
                .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert!(matches!(
            message.message,
            SocketMessage::RunPlan(IpcRunPlan { preflight: true, .. })
        ));

        let options = parse_options([
            "vivido",
            "msg",
            "capture",
            "--window-id",
            "42",
            "--activate",
            "--stable",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::Capture(IpcCapture {
                window_id: Some(42),
                activate: true,
                after_frame: None,
                stable: Some(250),
                timeout: 30_000,
            })
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn capture_rows_are_bounded() {
        assert!(parse_options(["vivido", "msg", "get-text", "--rows", "0"]).is_err());
        assert!(parse_options(["vivido", "msg", "get-text", "--rows", "1001"]).is_err());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_find_text_message() {
        let options = parse_options([
            "vivido",
            "msg",
            "find-text",
            "--pattern",
            "Submit",
            "--window-id",
            "42",
            "--regex",
            "--max-matches",
            "10",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::FindText(IpcFindText {
                pattern: "Submit".to_owned(),
                regex: true,
                window_id: Some(42),
                max_matches: 10,
            })
        );

        // Defaults search literally across every window, fifty matches per window.
        let options = parse_options(["vivido", "msg", "find-text", "--pattern", "x"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::FindText(IpcFindText {
                pattern: "x".to_owned(),
                regex: false,
                window_id: None,
                max_matches: 50,
            })
        );

        assert!(
            parse_options(["vivido", "msg", "find-text", "--pattern", "x", "--max-matches", "0"])
                .is_err()
        );
        assert!(
            parse_options(["vivido", "msg", "find-text", "--pattern", "x", "--max-matches", "101"])
                .is_err()
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_plan_set_flags() {
        let options = parse_options([
            "vivido",
            "msg",
            "run-plan",
            "--file",
            "plan.json",
            "--set",
            "USER=root",
            "--set",
            "TOKEN=hunter2",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::RunPlan(plan) = message.message else {
            panic!("expected run-plan message");
        };
        assert_eq!(plan.file, Some(PathBuf::from("plan.json")));
        assert_eq!(plan.set, ["USER=root".to_owned(), "TOKEN=hunter2".to_owned()]);
        assert_eq!(plan.on_failure_dump, None);

        let options =
            parse_options(["vivido", "msg", "run-plan", "--on-failure-dump", "dumps"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::RunPlan(plan) = message.message else {
            panic!("expected run-plan message");
        };
        assert_eq!(plan.on_failure_dump, Some(PathBuf::from("dumps")));

        let options = parse_options(["vivido", "test", "--set", "A=1", "--", "sh"]).unwrap();
        let Some(Subcommands::Test(test)) = options.subcommands else {
            panic!("expected test subcommand");
        };
        assert_eq!(test.set, ["A=1".to_owned()]);
        assert_eq!(test.shell, ["sh".to_owned()]);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_exec_message() {
        let options = parse_options([
            "vivido",
            "msg",
            "exec",
            "--window-id",
            "7",
            "--command",
            "cargo check",
            "--timeout",
            "5s",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::Exec(IpcExec {
                command: "cargo check".to_owned(),
                window_id: Some(7),
                timeout: 5_000,
            })
        );

        // Defaults wait one minute in the focused window.
        let options = parse_options(["vivido", "msg", "exec", "--command", "true"]).unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        assert_eq!(
            message.message,
            SocketMessage::Exec(IpcExec {
                command: "true".to_owned(),
                window_id: None,
                timeout: 60_000,
            })
        );
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn parse_agent_control_and_wait_commands() {
        let options = parse_options([
            "vivido",
            "msg",
            "key",
            "Enter",
            "--mods",
            "Ctrl,Shift",
            "--repeat",
            "3",
            "--route",
            "application",
            "--window-id",
            "42",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Key(key) = message.message else {
            panic!("expected key message");
        };
        assert_eq!(key.key, "Enter");
        assert_eq!(key.mods, ["Ctrl", "Shift"]);
        assert_eq!(key.repeat, 3);
        assert_eq!(key.target.window_id, Some(42));

        let options = parse_options([
            "vivido",
            "msg",
            "wait",
            "screen-stable",
            "--quiet",
            "500ms",
            "--timeout",
            "2m",
        ])
        .unwrap();
        let Some(Subcommands::Msg(message)) = options.subcommands else {
            panic!("expected msg subcommand");
        };
        let SocketMessage::Wait(wait) = message.message else {
            panic!("expected wait message");
        };
        let IpcWaitCondition::ScreenStable(wait) = wait.condition else {
            panic!("expected screen-stable wait");
        };
        assert_eq!(wait.quiet, 500);
        assert_eq!(wait.common.timeout, 120_000);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn agent_cli_limits_are_rejected() {
        assert!(parse_options(["vivido", "msg", "key", "a", "--repeat", "1001"]).is_err());
        assert!(parse_options(["vivido", "msg", "wait", "frame", "--timeout", "0ms"]).is_err());
        assert!(parse_options(["vivido", "msg", "wait", "frame", "--timeout", "25h"]).is_err());
    }

    // clap_complete emits even hidden macOS/Windows re-exec options, so the checked-in public shell
    // completions are generated from Linux where those internal implementation details do not
    // exist.
    //
    // A new subcommand or flag makes this fail until the files are regenerated. That is the point,
    // but the failure reads as a wall of shell script, so: rerun with
    // `VIVIDO_GENERATE_COMPLETIONS=1` and commit `extra/completions/` with the change that caused
    // it.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn completions() {
        let mut clap = Options::command();

        for (shell, file) in
            &[(Shell::Bash, "vivido.bash"), (Shell::Fish, "vivido.fish"), (Shell::Zsh, "_vivido")]
        {
            let mut generated = Vec::new();
            clap_complete::generate(*shell, &mut clap, "vivido", &mut generated);
            let generated = String::from_utf8_lossy(&generated);

            let path =
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("extra/completions").join(file);
            if std::env::var_os("VIVIDO_GENERATE_COMPLETIONS").is_some() {
                File::create(&path).unwrap().write_all(generated.as_bytes()).unwrap();
                continue;
            }

            let mut completion = String::new();
            let mut file = File::open(path).unwrap();
            file.read_to_string(&mut completion).unwrap();

            assert_eq!(generated, completion);
        }
    }
}
