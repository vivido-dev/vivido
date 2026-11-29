//! Windows ConPTY lifecycle, shell setup, and asynchronous terminal pipe adapters.

use std::ffi::OsStr;
use std::io::{self, Result};
use std::iter::once;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

use crate::terminal::event::{OnResize, WindowSize};
use crate::terminal::tty::windows::child::ChildExitWatcher;
use crate::terminal::tty::{
    ChildEvent, EventedPty, EventedReadWrite, IntegratedShell, Options, Shell,
};

mod blocking;
mod child;
mod conpty;
mod powershell;
mod runtime;

use blocking::{UnblockedReader, UnblockedWriter};
use conpty::Conpty as Backend;
use miow::pipe::{AnonRead, AnonWrite};
use polling::{Event, Poller};

/// Poller token reserved for child-process lifecycle events.
pub const PTY_CHILD_EVENT_TOKEN: usize = 1;
/// Poller token reserved for PTY reads and writes.
pub const PTY_READ_WRITE_TOKEN: usize = 2;

type ReadPipe = UnblockedReader<AnonRead>;
type WritePipe = UnblockedWriter<AnonWrite>;

/// ConPTY together with the conout pipe it must outlive.
///
/// `ClosePseudoConsole` blocks until the conout pipe is drained, and deadlocks if the pipe has
/// already been dropped. Owning both in one value, in this field order, makes Rust's
/// declaration-order drop run the close before the pipe is released, whatever the field order
/// of any surrounding struct is.
struct ConptyBackend {
    conpty: Backend,
    conout: ReadPipe,
}

/// Owned Windows pseudoconsole, pipes, and child-process watcher.
pub struct Pty {
    backend: ConptyBackend,
    conin: WritePipe,
    child_watcher: ChildExitWatcher,
    shell_integration: Option<IntegratedShell>,
    _environment: Option<super::TerminfoGuard>,
}

/// Create a pseudoconsole and apply terminal defaults to its child environment.
///
/// # Errors
///
/// Returns an I/O error if console, pipe, environment, or child-process initialization fails.
pub fn new(config: &Options, window_size: WindowSize, _window_id: u64) -> Result<Pty> {
    let mut config = with_shell_environment(config);
    let environment = super::setup_env();
    environment.apply_options(&mut config.env);
    let shell_integration = powershell::configure(&mut config);
    let mut pty = conpty::new(&config, window_size)?;
    pty.shell_integration = shell_integration;
    pty._environment = Some(environment);
    Ok(pty)
}

/// Advertise the program Vivido launched as the interactive shell.
///
/// Windows keeps `COMSPEC` pointed at `cmd.exe` even when a terminal launches PowerShell (or
/// another shell). Programs such as vvmux therefore need the conventional `SHELL` value to carry
/// the user's terminal choice across their own PTY boundary.
fn with_shell_environment(config: &Options) -> Options {
    let mut config = config.clone();
    let shell = config
        .shell
        .as_ref()
        .map_or_else(|| "powershell".to_owned(), |shell| shell.program.clone());
    config.env.retain(|name, _| !name.eq_ignore_ascii_case("SHELL"));
    config.env.insert("SHELL".into(), shell);
    config
}

impl Pty {
    fn new(
        backend: impl Into<Backend>,
        conout: impl Into<ReadPipe>,
        conin: impl Into<WritePipe>,
        child_watcher: ChildExitWatcher,
    ) -> Self {
        Self {
            backend: ConptyBackend { conpty: backend.into(), conout: conout.into() },
            conin: conin.into(),
            child_watcher,
            shell_integration: None,
            _environment: None,
        }
    }

    /// Borrow the watcher for this PTY’s child process.
    pub fn child_watcher(&self) -> &ChildExitWatcher {
        &self.child_watcher
    }

    /// The shell started with Vivido's integration loaded, if any.
    pub fn shell_integration(&self) -> Option<IntegratedShell> {
        self.shell_integration
    }
}

fn with_key(mut event: Event, key: usize) -> Event {
    event.key = key;
    event
}

impl EventedReadWrite for Pty {
    type Reader = ReadPipe;
    type Writer = WritePipe;

    #[inline]
    unsafe fn register(
        &mut self,
        poll: &Arc<Poller>,
        interest: polling::Event,
        poll_opts: polling::PollMode,
    ) -> io::Result<()> {
        self.conin.register(poll, with_key(interest, PTY_READ_WRITE_TOKEN), poll_opts);
        self.backend.conout.register(poll, with_key(interest, PTY_READ_WRITE_TOKEN), poll_opts);
        self.child_watcher.register(poll, with_key(interest, PTY_CHILD_EVENT_TOKEN));

        Ok(())
    }

    #[inline]
    fn reregister(
        &mut self,
        poll: &Arc<Poller>,
        interest: polling::Event,
        poll_opts: polling::PollMode,
    ) -> io::Result<()> {
        self.conin.register(poll, with_key(interest, PTY_READ_WRITE_TOKEN), poll_opts);
        self.backend.conout.register(poll, with_key(interest, PTY_READ_WRITE_TOKEN), poll_opts);
        self.child_watcher.register(poll, with_key(interest, PTY_CHILD_EVENT_TOKEN));

        Ok(())
    }

    #[inline]
    fn deregister(&mut self, _poll: &Arc<Poller>) -> io::Result<()> {
        self.conin.deregister();
        self.backend.conout.deregister();
        self.child_watcher.deregister();

        Ok(())
    }

    #[inline]
    fn reader(&mut self) -> &mut Self::Reader {
        &mut self.backend.conout
    }

    #[inline]
    fn writer(&mut self) -> &mut Self::Writer {
        &mut self.conin
    }
}

impl EventedPty for Pty {
    fn owns_ssh_input_peer(&self, pid: u32) -> bool {
        self.child_watcher.is_live_process(pid)
    }

    fn next_child_event(&mut self) -> Option<ChildEvent> {
        match self.child_watcher.event_rx().try_recv() {
            Ok(ev) => Some(ev),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(ChildEvent::Exited(None)),
        }
    }
}

impl OnResize for Pty {
    fn on_resize(&mut self, window_size: WindowSize) {
        self.backend.conpty.on_resize(window_size)
    }
}

// Modified per stdlib implementation.
// https://github.com/rust-lang/rust/blob/6707bf0f59485cf054ac1095725df43220e4be20/library/std/src/sys/args/windows.rs#L174
fn push_escaped_arg(cmd: &mut String, arg: &str) {
    let arg_bytes = arg.as_bytes();
    let quote = arg_bytes.iter().any(|c| *c == b' ' || *c == b'\t') || arg_bytes.is_empty();
    if quote {
        cmd.push('"');
    }

    let mut backslashes: usize = 0;
    for x in arg.chars() {
        if x == '\\' {
            backslashes += 1;
        } else {
            if x == '"' {
                // Add n+1 backslashes to total 2n+1 before internal '"'.
                cmd.extend((0..=backslashes).map(|_| '\\'));
            }
            backslashes = 0;
        }
        cmd.push(x);
    }

    if quote {
        // Add n backslashes to total 2n before ending '"'.
        cmd.extend((0..backslashes).map(|_| '\\'));
        cmd.push('"');
    }
}

fn cmdline(config: &Options) -> String {
    let default_shell = Shell::new("powershell".to_owned(), Vec::new());
    let shell = config.shell.as_ref().unwrap_or(&default_shell);

    let mut cmd = String::new();
    cmd.push_str(&shell.program);

    for arg in &shell.args {
        cmd.push(' ');
        if config.escape_args {
            push_escaped_arg(&mut cmd, arg);
        } else {
            cmd.push_str(arg)
        }
    }
    cmd
}

/// Converts the string slice into a Windows-standard representation for "W"-
/// suffixed function variants, which accept UTF-16 encoded string values.
pub fn win32_string<S: AsRef<OsStr> + ?Sized>(value: &S) -> Vec<u16> {
    OsStr::new(value).encode_wide().chain(once(0)).collect()
}

impl std::fmt::Debug for Pty {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Pty").finish_non_exhaustive()
    }
}
#[cfg(test)]
mod test {
    use crate::terminal::tty::windows::{cmdline, push_escaped_arg, with_shell_environment};
    use crate::terminal::tty::{Options, Shell};

    #[test]
    fn test_escape() {
        let test_set = vec![
            // Basic cases - no escaping needed
            ("abc", "abc"),
            // Cases requiring quotes (space/tab)
            ("", "\"\""),
            (" ", "\" \""),
            ("ab c", "\"ab c\""),
            ("ab\tc", "\"ab\tc\""),
            // Cases with backslashes only (no spaces, no quotes) - no quotes added
            ("ab\\c", "ab\\c"),
            // Cases with quotes only (no spaces) - quotes escaped but no outer quotes
            ("ab\"c", "ab\\\"c"),
            ("\"", "\\\""),
            ("a\"b\"c", "a\\\"b\\\"c"),
            // Cases requiring both quotes and escaping (contains spaces)
            ("ab \"c", "\"ab \\\"c\""),
            ("a \"b\" c", "\"a \\\"b\\\" c\""),
            // Complex real-world cases
            ("C:\\Program Files\\", "\"C:\\Program Files\\\\\""),
            ("C:\\Program Files\\a.txt", "\"C:\\Program Files\\a.txt\""),
            (
                r#"sh -c "cd /home/user; ARG='abc' \""'${SHELL:-sh}" -i -c '"'echo hello'""#,
                r#""sh -c \"cd /home/user; ARG='abc' \\\"\"'${SHELL:-sh}\" -i -c '\"'echo hello'\"""#,
            ),
        ];

        for (input, expected) in test_set {
            let mut escaped_arg = String::new();
            push_escaped_arg(&mut escaped_arg, input);
            assert_eq!(escaped_arg, expected, "Failed for input: {}", input);
        }
    }

    #[test]
    fn test_cmdline() {
        let mut options = Options {
            shell: Some(Shell {
                program: "echo".to_string(),
                args: vec!["hello world".to_string()],
            }),
            working_directory: None,
            drain_on_exit: true,
            env: Default::default(),
            shell_integration: false,
            escape_args: false,
        };
        assert_eq!(cmdline(&options), "echo hello world");

        options.escape_args = true;
        assert_eq!(cmdline(&options), "echo \"hello world\"");
    }

    #[test]
    fn shell_environment_tracks_the_program_vivido_launches() {
        let mut options = Options {
            shell: Some(Shell {
                program: "pwsh.exe".to_string(),
                args: vec!["-NoLogo".to_string()],
            }),
            working_directory: None,
            drain_on_exit: false,
            env: [("Shell".to_string(), "stale.exe".to_string())].into_iter().collect(),
            shell_integration: false,
            escape_args: false,
        };

        options = with_shell_environment(&options);

        assert_eq!(options.env.get("SHELL").map(String::as_str), Some("pwsh.exe"));
        assert_eq!(options.env.keys().filter(|name| name.eq_ignore_ascii_case("SHELL")).count(), 1);
        assert_eq!(options.shell.unwrap().args, ["-NoLogo"]);
    }

    #[test]
    fn default_windows_shell_is_advertised_too() {
        let options = with_shell_environment(&Options::default());
        assert_eq!(options.env.get("SHELL").map(String::as_str), Some("powershell"));
    }
}
