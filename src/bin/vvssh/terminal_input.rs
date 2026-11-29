//! Local macOS end of the opted-in Linux helper transport.

// Rust guideline compliant 2026-10-07

use std::io::{self, ErrorKind, IsTerminal};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use vivido::terminal::event_loop::input_relay::{Frame, LEGACY_CHUNK, SOCKET_FILE};

pub(super) fn local_endpoint() -> Option<PathBuf> {
    if !io::stdin().is_terminal() {
        return None;
    }
    let endpoint = std::env::var("VIVIDO_TERMINAL_INPUT_ENDPOINT").ok()?;
    let path = Path::new(endpoint.strip_prefix("unix:")?);
    path.is_absolute().then(|| path.with_file_name(SOCKET_FILE))
}

pub(super) fn run(command: &mut Command, socket: &Path) -> io::Result<ExitStatus> {
    let fd = io::stdin().as_raw_fd();
    let _raw = RawTerminal::enter(fd)?;
    let mut ssh = command.stdin(Stdio::piped()).spawn()?;
    let outcome = (|| {
        let mut destination =
            ssh.stdin.take().ok_or_else(|| io::Error::other("missing SSH pipe"))?;
        terminal_size(fd)?.write(&mut destination)?;
        Frame::Focus(false).write(&mut destination)?;
        let mut relay = UnixStream::connect(socket)?;
        relay.set_read_timeout(Some(Duration::from_millis(500)))?;
        forward_input(fd, &mut relay, &mut destination, &mut ssh)
    })();
    match outcome {
        Ok(Some(status)) => Ok(status),
        Ok(None) => {
            // Dropping the SSH pipe delivers EOF to the helper and stops the application PTY.
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                if let Some(status) = ssh.try_wait()? {
                    break Ok(status);
                }
                if Instant::now() >= deadline {
                    let _ = ssh.kill();
                    break ssh.wait();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        },
        Err(error) => {
            let _ = ssh.kill();
            let _ = ssh.wait();
            Err(error)
        },
    }
}

fn forward_input(
    fd: libc::c_int,
    relay: &mut UnixStream,
    destination: &mut ChildStdin,
    ssh: &mut Child,
) -> io::Result<Option<ExitStatus>> {
    let mut sources = [
        libc::pollfd { fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: relay.as_raw_fd(), events: libc::POLLIN, revents: 0 },
    ];
    let mut bytes = [0; LEGACY_CHUNK];
    loop {
        if let Some(status) = ssh.try_wait()? {
            return Ok(Some(status));
        }
        // SAFETY: both descriptors and the writable poll array remain live.
        if unsafe { libc::poll(sources.as_mut_ptr(), sources.len() as libc::nfds_t, 25) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // Ordinary bytes sent before attachment precede every framed keyboard gesture.
        if sources[0].revents & libc::POLLIN != 0 {
            // SAFETY: fd is the live terminal and the writable buffer has the requested size.
            let count = unsafe { libc::read(fd, bytes.as_mut_ptr().cast(), bytes.len()) };
            if count <= 0 {
                return if count == 0 { Ok(None) } else { Err(io::Error::last_os_error()) };
            }
            Frame::Legacy(bytes[..count as usize].to_vec()).write(destination)?;
        } else if sources[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return Ok(None);
        }
        if sources[1].revents != 0 {
            let Some(frame) = Frame::read(relay)? else { return Ok(None) };
            frame.write(destination)?;
        }
    }
}

fn terminal_size(fd: libc::c_int) -> io::Result<Frame> {
    let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: size is a writable winsize on the live terminal fd.
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut size) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let columns = size.ws_col.max(2);
    let lines = size.ws_row.max(1);
    Ok(Frame::Size {
        columns,
        lines,
        cell_width: (size.ws_xpixel / columns).max(1),
        cell_height: (size.ws_ypixel / lines).max(1),
    })
}

struct RawTerminal {
    fd: libc::c_int,
    previous: libc::termios,
}

impl RawTerminal {
    fn enter(fd: libc::c_int) -> io::Result<Self> {
        let mut previous = std::mem::MaybeUninit::uninit();
        // SAFETY: previous has space for a termios, and success initializes it.
        if unsafe { libc::tcgetattr(fd, previous.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: tcgetattr succeeded and initialized every field.
        let previous = unsafe { previous.assume_init() };
        let mut raw = previous;
        // SAFETY: raw is initialized and exclusively borrowed, and fd names the terminal.
        unsafe { libc::cfmakeraw(&raw mut raw) };
        // SAFETY: the attribute source and the live terminal fd match the native API.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw const raw) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd, previous })
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        // SAFETY: restoring the saved configuration uses the still-owned terminal and termios.
        let _ = unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &raw const self.previous) };
    }
}
