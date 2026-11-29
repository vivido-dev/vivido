//! The native helper owns an application's PTY and typed-input endpoint.

// Rust guideline compliant 2026-10-07

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

use crate::automation::Transcript;
use crate::display::SizeInfo;
use crate::terminal::event::{Event, EventListener, WindowSize};
use crate::terminal::event_loop::input_relay::{Frame, LEGACY_CHUNK, SshInput};
use crate::terminal::event_loop::{EventLoop, EventLoopSender, Msg, TerminalGesture};
use crate::terminal::sync::FairMutex;
use crate::terminal::term::{Config, Term};
use crate::terminal::tty::{self, Options, Shell};
use crate::vivid::VividService;

const ADMISSION_TIMEOUT: Duration = Duration::from_secs(2);

/// Applies the restriction in the short-lived Linux helper probe process.
pub fn supported() -> bool {
    tty::test_input_restriction()
}

#[derive(Clone)]
struct ChildExit(mpsc::Sender<i32>);

impl EventListener for ChildExit {
    fn send_event(&self, event: Event) {
        let code = match event {
            Event::ChildExit(status) => status.code().unwrap_or(1),
            Event::ClientFault(_) => 1,
            _ => return,
        };
        let _ = self.0.send(code);
    }
}

/// Runs a pipe-driven owner for one application PTY.
///
/// # Errors
///
/// Returns an error when launch, I/O, or the private frame protocol fails.
pub fn run(mut command: Vec<OsString>, _pane: bool) -> io::Result<u8> {
    if command.is_empty() || io::IsTerminal::is_terminal(&io::stdin()) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "the SSH helper requires a command and a pipe",
        ));
    }
    let program = command.remove(0);
    let utf8 = |value: OsString| {
        value
            .into_string()
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "non-UTF-8 command"))
    };
    let shell =
        Shell::new(utf8(program)?, command.into_iter().map(utf8).collect::<io::Result<_>>()?);
    let mut startup = io::stdin();
    let (size, focused) = match (Frame::read(&mut startup)?, Frame::read(&mut startup)?) {
        (
            Some(Frame::Size { columns, lines, cell_width, cell_height }),
            Some(Frame::Focus(focused)),
        ) => (geometry(columns, lines, cell_width, cell_height)?, focused),
        _ => return Err(io::Error::new(ErrorKind::InvalidData, "invalid SSH keyboard preface")),
    };
    let dimensions = dimensions(size);
    let mut options = Options {
        shell: Some(shell),
        #[cfg(target_os = "macos")]
        separate_input_controller: _pane,
        ..Options::default()
    };
    let service = if tty::input_protection_available() {
        let mut service = VividService::start_with_wake(dimensions.into(), Arc::new(|_| {}))?;
        let endpoint = service.prepare_terminal_input()?.to_owned();
        options.observe_input = true;
        options.env.insert(tty::TERMINAL_INPUT_ENDPOINT_ENV.into(), endpoint);
        options
            .env
            .insert("VIVIDO_TERMINAL_INPUT_ROOT_SECRET".into(), service.root_secret().into());
        service.set_desktop_input_focus(focused);
        Some(service)
    } else {
        None
    };

    let pty = tty::new(&options, size, 1)?;
    let mut master = pty.file().try_clone()?;
    let (outcome, finished) = mpsc::channel();
    let events = ChildExit(outcome.clone());
    let term = Term::new(Config::default(), &dimensions, events.clone());
    let mut io_worker = EventLoop::new(
        Arc::new(FairMutex::new(term)),
        events,
        pty,
        false,
        false,
        Arc::new(Mutex::new(Transcript::default())),
    )?;
    io_worker.use_external_reader();
    let worker = io_worker.channel();
    let service = service
        .map(|mut service| {
            service.attach_terminal_input(worker.clone())?;
            Ok::<_, io::Error>(Arc::new(service))
        })
        .transpose()?;
    let io_worker = io_worker.spawn();
    let input_worker = worker.clone();
    let input_service = service.as_ref().map(Arc::downgrade);
    std::thread::Builder::new().name("vvssh-keyboard-in".into()).spawn(move || {
        let result = forward_input(&mut startup, &input_worker, input_service.as_ref(), _pane);
        if let Some(service) = input_service.as_ref().and_then(Weak::upgrade) {
            service.set_desktop_input_focus(false);
        }
        let _ = input_worker.send(Msg::Shutdown);
        let _ = outcome.send(if result.is_ok() { 0 } else { 1 });
    })?;
    let result = forward_output(&mut master, &finished);
    let _ = worker.send(Msg::Shutdown);
    drop(io_worker.join());
    drop(service);
    result
}

fn forward_input(
    source: &mut impl Read,
    worker: &EventLoopSender,
    service: Option<&Weak<VividService>>,
    pane: bool,
) -> io::Result<()> {
    while let Some(frame) = Frame::read(source)? {
        let input = match frame {
            Frame::Focus(focused) => {
                if let Some(service) = service.and_then(Weak::upgrade) {
                    service.set_desktop_input_focus(focused);
                }
                continue;
            },
            Frame::Size { columns, lines, cell_width, cell_height } => {
                let window_size = geometry(columns, lines, cell_width, cell_height)?;
                worker
                    .send(Msg::Resize { window_size, completion: None })
                    .map_err(io::Error::other)?;
                if let Some(service) = service.and_then(Weak::upgrade)
                    && let Some(generation) = service.update_metrics(dimensions(window_size).into())
                {
                    // The pipe helper has no display frame to publish queued geometry changes.
                    service.flush_display_change(Some(generation));
                }
                continue;
            },
            Frame::Legacy(bytes) if (1..=LEGACY_CHUNK).contains(&bytes.len()) => {
                if pane {
                    SshInput::LegacyAfterRevocation(bytes)
                } else {
                    SshInput::Legacy(bytes)
                }
            },
            Frame::Reply(bytes) if (1..=LEGACY_CHUNK).contains(&bytes.len()) => {
                SshInput::Reply(bytes)
            },
            frame => SshInput::Gesture(TerminalGesture::from_relay(frame)?),
        };
        let (admission, accepted) = mpsc::sync_channel(1);
        worker.send(Msg::SshInput { input, admission }).map_err(io::Error::other)?;
        accepted.recv_timeout(ADMISSION_TIMEOUT).map_err(io::Error::other)?;
    }
    Ok(())
}

fn geometry(columns: u16, lines: u16, cell_width: u16, cell_height: u16) -> io::Result<WindowSize> {
    if columns == 0
        || lines == 0
        || columns > 1024
        || lines > 1024
        || cell_width == 0
        || cell_height == 0
        || columns.checked_mul(cell_width).is_none()
        || lines.checked_mul(cell_height).is_none()
    {
        return Err(io::Error::new(ErrorKind::InvalidData, "invalid SSH terminal geometry"));
    }
    Ok(WindowSize { num_lines: lines, num_cols: columns, cell_width, cell_height })
}

fn dimensions(size: WindowSize) -> SizeInfo {
    SizeInfo::new(
        f32::from(size.num_cols) * f32::from(size.cell_width),
        f32::from(size.num_lines) * f32::from(size.cell_height),
        f32::from(size.cell_width),
        f32::from(size.cell_height),
        0.,
        0.,
        false,
    )
}

fn forward_output(master: &mut File, finished: &mpsc::Receiver<i32>) -> io::Result<u8> {
    let mut sink = io::stdout().lock();
    let mut bytes = [0; 8192];
    let mut poll = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let mut status = None;
    loop {
        status = status.or_else(|| finished.try_recv().ok());
        match master.read(&mut bytes) {
            Ok(count) if count != 0 => {
                sink.write_all(&bytes[..count])?;
                sink.flush()?;
            },
            Ok(_) => return Ok(status.and_then(|code| u8::try_from(code).ok()).unwrap_or(0)),
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                if let Some(code) = status {
                    return Ok(u8::try_from(code).unwrap_or(1));
                }
                // SAFETY: the poll descriptor points to the live, separately owned PTY master.
                if unsafe { libc::poll(&raw mut poll, 1, 50) } < 0
                    && io::Error::last_os_error().kind() != ErrorKind::Interrupted
                {
                    return Err(io::Error::last_os_error());
                }
            },
            Err(error) if error.kind() == ErrorKind::Interrupted => {},
            Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                let code = status.or_else(|| finished.recv_timeout(Duration::from_secs(1)).ok());
                return Ok(code.and_then(|code| u8::try_from(code).ok()).unwrap_or(1));
            },
            Err(error) => return Err(error),
        }
    }
}
