//! Real macOS PTYs and kernel-identified local peers for the input observation boundary.

// Rust guideline compliant 2026-10-07

use std::os::unix::net::{UnixListener, UnixStream};
use std::time::Duration;

use rustix_openpty::rustix::termios::{self, LocalModes, OptionalActions};
use tempfile::TempDir;

use super::*;
use crate::terminal::term::Config;
use crate::terminal::term::test::TermSize;
use crate::terminal::tty::{InputDrainStatus, Options, Pty, Shell};

const SOCKET_ENV: &str = "VIVIDO_TEST_INPUT_OBSERVER_SOCKET";
const DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct Completed(Sender<u64>);

impl EventListener for Completed {
    fn send_event(&self, event: Event) {
        if let Event::PtyWriteComplete(token) = event {
            let _ = self.0.send(token);
        }
    }
}

struct Worker {
    sender: EventLoopSender,
    thread: Option<JoinHandle<(EventLoop<Pty, Completed>, State)>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Fixture {
    worker: Worker,
    writes: Receiver<u64>,
    peer: UnixStream,
    _directory: TempDir,
}

impl Fixture {
    fn new(observe_input: bool) -> Self {
        let directory = tempfile::Builder::new().prefix("p04-pty-").tempdir_in("/tmp").unwrap();
        let path = directory.path().join("claim");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let options = Options {
            shell: Some(Shell::new(
                std::env::current_exe().unwrap().into_os_string().into_string().unwrap(),
                vec![
                    "--exact".into(),
                    "terminal::event_loop::input_arbiter_tests::pty_observer_child".into(),
                ],
            )),
            env: [(SOCKET_ENV.into(), path.into_os_string().into_string().unwrap())].into(),
            observe_input,
            ..Options::default()
        };
        // Both independent workers deliberately have the same local window ID.
        let pty = tty::new(
            &options,
            WindowSize { num_lines: 2, num_cols: 12, cell_width: 1, cell_height: 1 },
            1,
        )
        .unwrap();
        let (completion, writes) = mpsc::channel();
        let term = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &TermSize::new(12, 2),
            Completed(completion.clone()),
        )));
        let event_loop = EventLoop::new(
            term,
            Completed(completion),
            pty,
            false,
            false,
            Arc::new(Mutex::new(Transcript::default())),
        )
        .unwrap();
        let worker = Worker { sender: event_loop.channel(), thread: Some(event_loop.spawn()) };
        let deadline = Instant::now() + DEADLINE;
        let (mut peer, _) = loop {
            match listener.accept() {
                Ok(peer) => break peer,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(1));
                },
                Err(error) => panic!("PTY claimant did not connect: {error}"),
            }
        };
        peer.set_nonblocking(false).unwrap();
        peer.set_read_timeout(Some(DEADLINE)).unwrap();
        peer.set_write_timeout(Some(DEADLINE)).unwrap();
        let mut ready = [0];
        peer.read_exact(&mut ready).unwrap();
        assert_eq!(ready, [b'R']);
        Self { worker, writes, peer, _directory: directory }
    }

    fn observe(&self, peer: &UnixStream) -> io::Result<InputDrainStatus> {
        self.worker.sender.observe_input_drain(peer)?.recv_timeout(DEADLINE).unwrap()
    }

    fn write(&self, bytes: &'static [u8], token: u64) {
        self.worker
            .sender
            .send(Msg::Input { bytes: Cow::Borrowed(bytes), completion: Some(token) })
            .unwrap();
    }

    fn wait_for_write(&self, token: u64) {
        assert_eq!(self.writes.recv_timeout(DEADLINE).unwrap(), token);
    }

    fn command(&mut self, command: u8) {
        self.peer.write_all(&[command]).unwrap();
        let mut echoed = [0];
        self.peer.read_exact(&mut echoed).unwrap();
        assert_eq!(echoed, [command]);
    }
}

// A real executable starts as the PTY's direct foreground child and connects from that PID.
#[test]
fn pty_observer_child() {
    let Some(path) = std::env::var_os(SOCKET_ENV) else { return };
    let mut peer = UnixStream::connect(path).unwrap();
    let mut terminal = io::stdin();
    let mut mode = termios::tcgetattr(&terminal).unwrap();
    mode.make_raw();
    termios::tcsetattr(&terminal, OptionalActions::Now, &mode).unwrap();
    peer.write_all(b"R").unwrap();
    let mut message = [0];
    while peer.read_exact(&mut message).is_ok() {
        match message[0] {
            b'D' => {
                let mut bytes = [0; 2];
                terminal.read_exact(&mut bytes).unwrap();
                assert_eq!(&bytes, b"ab");
            },
            b'C' => {
                mode.local_modes.insert(LocalModes::ICANON);
                termios::tcsetattr(&terminal, OptionalActions::Now, &mode).unwrap();
            },
            _ => panic!("unknown local test command"),
        }
        peer.write_all(&message).unwrap();
    }
}

#[test]
fn p04_native_input_observes_pending_and_refuses_foreign_and_canonical_peers() {
    let mut first = Fixture::new(true);
    let second = Fixture::new(true);
    assert_eq!(first.observe(&first.peer).unwrap(), InputDrainStatus::Empty);
    assert_eq!(second.observe(&second.peer).unwrap(), InputDrainStatus::Empty);
    assert_eq!(first.observe(&second.peer).unwrap_err().kind(), ErrorKind::PermissionDenied);

    first.write(b"ab", 1);
    assert_eq!(first.observe(&first.peer).unwrap(), InputDrainStatus::Pending);
    first.wait_for_write(1);
    assert_eq!(first.observe(&first.peer).unwrap(), InputDrainStatus::Pending);
    first.command(b'D');
    assert_eq!(first.observe(&first.peer).unwrap(), InputDrainStatus::Empty);

    first.command(b'C');
    first.write(b"xy", 2);
    first.wait_for_write(2);
    assert_eq!(first.observe(&first.peer).unwrap_err().kind(), ErrorKind::Unsupported);
    drop(first);
    assert_eq!(second.observe(&second.peer).unwrap(), InputDrainStatus::Empty);
}

#[test]
fn p04_native_input_is_disabled_without_opt_in() {
    let fixture = Fixture::new(false);
    assert_eq!(fixture.observe(&fixture.peer).unwrap_err().kind(), ErrorKind::Unsupported);
}
