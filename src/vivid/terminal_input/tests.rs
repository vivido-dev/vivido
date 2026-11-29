//! Direct subprocess using the authenticated Vivid lane and a real macOS slave.

// Rust guideline compliant 2026-10-07

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::time::{SystemTime, UNIX_EPOCH};

use rustix_openpty::rustix::termios::{self, OptionalActions};
use vivid_protocol::messages::LaneOpen;
use vivid_protocol::revision::InputEpoch;
use vivid_protocol::terminal_input::{
    Accepted, Delivery, EndReason, Key, KeyLocation, KeyPhase, Operation, Receiver, Sender,
};
use vivid_protocol::wire::{Connection, RecordHeader};
use vivid_sdk::{ProducerAuthentication, ProducerConfig, Session};

use super::*;
use crate::terminal::event::{Event as TerminalEvent, WindowSize};
use crate::terminal::event_loop::{EventLoop, State, TerminalGesture};
use crate::terminal::sync::FairMutex;
use crate::terminal::term::Config;
use crate::terminal::term::test::TermSize;
use crate::terminal::tty::{self, Options, Pty, Shell};

const CONTROL: &str = "VIVIDO_TEST_P04_RENDEZVOUS";
const INPUT_ENDPOINT: &str = tty::TERMINAL_INPUT_ENDPOINT_ENV;
const LIMIT: Duration = Duration::from_secs(4);

#[derive(Clone)]
struct Events(mpsc::Sender<TerminalEvent>);

impl EventListener for Events {
    fn send_event(&self, event: TerminalEvent) {
        if matches!(event, TerminalEvent::PtyWriteComplete(_) | TerminalEvent::PtyWriteRefused(_)) {
            let _ = self.0.send(event);
        }
    }
}

struct Worker {
    sender: EventLoopSender,
    events: mpsc::Receiver<TerminalEvent>,
    transcript: Arc<Mutex<crate::automation::Transcript>>,
    thread: Option<JoinHandle<(EventLoop<Pty, Events>, State)>>,
}

impl Worker {
    fn new(pty: Pty) -> Self {
        Self::with_output_drain(pty, false)
    }

    fn with_output_drain(pty: Pty, drain_on_exit: bool) -> Self {
        let (tx, events) = mpsc::channel();
        let events_sink = Events(tx);
        let terminal = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &TermSize::new(20, 4),
            events_sink.clone(),
        )));
        let transcript = Arc::new(Mutex::new(crate::automation::Transcript::default()));
        let worker =
            EventLoop::new(terminal, events_sink, pty, drain_on_exit, false, transcript.clone())
                .unwrap();
        Self { sender: worker.channel(), events, transcript, thread: Some(worker.spawn()) }
    }

    fn legacy(&self, bytes: &'static [u8], token: u64) {
        self.sender.send(Msg::Input { bytes: bytes.into(), completion: Some(token) }).unwrap();
    }

    fn gesture(&self, gesture: TerminalGesture) {
        self.sender.send(Msg::TerminalGesture(gesture)).unwrap();
    }

    fn wait_for_marker(&self, marker: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let data = self.transcript.lock().unwrap().snapshot(None, 16384).unwrap().data;
            let output = String::from_utf8_lossy(&data);
            if let Some(line) =
                output.split_inclusive('\n').filter_map(|line| line.strip_suffix('\n')).find_map(
                    |line| line.trim_end_matches('\r').split_once(marker).map(|(_, tail)| tail),
                )
            {
                return line.to_owned();
            }
            assert!(Instant::now() < deadline, "did not receive {marker}\n{output}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn key(phase: KeyPhase) -> TerminalGesture {
    TerminalGesture::key(
        Key {
            usage: 0x45,
            logical: "F12".into(),
            location: KeyLocation::Standard,
            modifiers: 0,
            phase,
        },
        None,
        b"unintended legacy bytes".to_vec(),
    )
}

fn ctrl_shift_q(phase: KeyPhase) -> TerminalGesture {
    TerminalGesture::key(
        Key {
            usage: 0x14,
            logical: "Q".into(),
            location: KeyLocation::Standard,
            modifiers: 0b11, // Shift and Control.
            phase,
        },
        None,
        vec![0x11],
    )
}

fn send(stream: &mut UnixStream, byte: u8) {
    stream.write_all(&[byte]).unwrap();
}

fn expect(stream: &mut UnixStream, byte: u8) {
    let mut received = [0];
    stream
        .read_exact(&mut received)
        .unwrap_or_else(|error| panic!("rendezvous did not receive {}: {error}", char::from(byte)));
    assert_eq!(received, [byte]);
}

fn connect_session(address: String) -> Session {
    let mut config = ProducerConfig {
        endpoint_control: Some(address),
        authentication: ProducerAuthentication::root_hex(
            &std::env::var("VIVID_ROOT_SECRET").unwrap(),
        )
        .unwrap(),
        ..ProducerConfig::default()
    };
    config.optional_profiles.push(registry::TERMINAL_INPUT.into());
    config.optional_profiles.sort();
    Session::connect(config).unwrap()
}

fn open_lane(address: &str, session: &Session) -> Connection {
    let socket = UnixStream::connect(address.strip_prefix("unix:").unwrap()).unwrap();
    socket.set_read_timeout(Some(LIMIT)).unwrap();
    let mut connection =
        Connection::from_streams(socket.try_clone().unwrap(), socket, ConnectionKind::Lane)
            .unwrap();
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).unwrap();
    let mut open = LaneOpen {
        session_id: session.info().session_id,
        lane_generation: 1,
        client_nonce: nonce,
        authentication_tag: [0; 16],
    };
    open.sign(&auth::ChannelKey::new(*session.channel_key().expose()));
    let body = messages::encode_payload(1, open.payload()).unwrap();
    connection.write_record(messages::LANE_OPEN, 0, 0, &body).unwrap();
    assert_eq!(connection.read_record().unwrap().record_type, messages::LANE_ACCEPTED);
    connection
}

fn write_typed(lane: &mut Connection, record: &terminal_input::Record) {
    lane.write_record(
        record.record_type(),
        0,
        record.grant.binding.context_id,
        &record.encode().unwrap(),
    )
    .unwrap();
}

fn ping(lane: &mut Connection) {
    lane.write_record(messages::PING, 0, 0, &messages::empty(10)).unwrap();
    loop {
        let record = lane.read_record().unwrap();
        match record.record_type {
            messages::PONG => {
                assert_eq!(messages::decode_control(&record.body).unwrap().request_id, 10);
                break;
            },
            messages::TERMINAL_INPUT_RENEW => {},
            _ => panic!("unexpected record while awaiting liveness"),
        }
    }
}

fn typed(lane: &mut Connection, session: &Session) -> terminal_input::Record {
    let record = lane.read_record().unwrap();
    terminal_input::Record::decode(
        &RecordHeader {
            body_length: u32::try_from(record.body.len()).unwrap(),
            record_type: record.record_type,
            flags: record.flags,
            object_id: record.object_id,
            sequence: record.sequence,
        },
        &record.body,
        ConnectionKind::Lane,
        &session.info().accepted_profiles,
        Sender::Presenter,
    )
    .unwrap()
}

#[test]
fn p04_local_client_subprocess() {
    let Some(control) = std::env::var_os(CONTROL) else { return };
    let mut rendezvous = UnixStream::connect(control).unwrap();
    rendezvous.set_read_timeout(Some(LIMIT)).unwrap();
    let mut stdin = io::stdin();
    let mut attrs = termios::tcgetattr(&stdin).unwrap();
    attrs.make_raw();
    termios::tcsetattr(&stdin, OptionalActions::Now, &attrs).unwrap();
    // This independent probe uses Darwin's TIOCSTI on the test client's own disposable slave.
    let byte = b'x';
    // SAFETY: the live POSIX stdin is this test's slave, and the ioctl reads one byte.
    let result = unsafe { libc::ioctl(stdin.as_raw_fd(), 0x8001_7472, &raw const byte) };
    assert_eq!(result, -1, "the opted-in client could inject slave input");
    assert_eq!(io::Error::last_os_error().kind(), ErrorKind::PermissionDenied);

    let ordinary = connect_session(std::env::var("VIVID_ENDPOINT_CONTROL").unwrap());
    assert!(!ordinary.supports(registry::TERMINAL_INPUT));
    drop(ordinary);
    let address = std::env::var(INPUT_ENDPOINT).unwrap();
    let session = connect_session(address.clone());
    assert!(session.supports(registry::TERMINAL_INPUT));
    let mut lane = open_lane(&address, &session);
    let binding = Binding {
        context_id: session.info().root_context_id,
        target_generation: session.info().target_generation,
        epoch: InputEpoch::ONE,
    };
    let owner = SessionIdentity::new(
        PresenterInstanceId(session.info().session_tag),
        session.info().session_id,
    )
    .unwrap()
    .context(binding.context_id)
    .unwrap();
    let scope = terminal_input::Lane::new(
        owner,
        ChannelGeneration::ONE,
        binding.target_generation,
        NonZeroU64::MIN,
    )
    .unwrap();
    let mut receiver = Receiver::new(scope);

    send(&mut rendezvous, b'R');
    expect(&mut rendezvous, b'B');
    write_typed(&mut lane, &receiver.bind(binding).unwrap());
    ping(&mut lane); // ACTIVE here would prove an early cutover with two unread legacy bytes.
    send(&mut rendezvous, b'P');
    expect(&mut rendezvous, b'D');
    let mut prefix = [0; 2];
    stdin.read_exact(&mut prefix).unwrap();
    assert_eq!(&prefix, b"ab");

    let activated = typed(&mut lane, &session);
    assert_eq!(activated.operation, Operation::Active);
    assert_eq!(receiver.receive(scope, activated, clock::now()).unwrap(), Accepted::Progress);
    // A second authenticated owner reuses the same context, epoch, and lane generation.
    let contender = connect_session(address.clone());
    assert_eq!(contender.info().root_context_id, binding.context_id);
    let mut contender_lane = open_lane(&address, &contender);
    let attempt = terminal_input::Record {
        grant: terminal_input::Grant {
            binding,
            generation: vivid_protocol::revision::GrantGeneration::ZERO,
        },
        operation: Operation::Bind,
    };
    write_typed(&mut contender_lane, &attempt);
    let response = typed(&mut contender_lane, &contender);
    assert_eq!(response.grant, attempt.grant);
    assert_eq!(response.operation, Operation::End(EndReason::Ownership));
    drop(contender_lane);
    drop(contender);

    send(&mut rendezvous, b'T');
    let mut delivered = 0;
    while delivered < 8 {
        let record = typed(&mut lane, &session);
        match receiver.receive(scope, record, clock::now()).unwrap() {
            Accepted::Progress => {},
            Accepted::Deliver { item, receipt } => {
                match (delivered, item) {
                    (0 | 1 | 2 | 7, Delivery::Key(key)) => {
                        assert_eq!(key.logical, "F12");
                        let expected =
                            [KeyPhase::Press, KeyPhase::Repeat, KeyPhase::Release, KeyPhase::Press];
                        assert_eq!(key.phase, expected[delivered.min(3)]);
                    },
                    (3 | 4, Delivery::Key(key)) => {
                        assert_eq!(key.usage, 0x14);
                        assert_eq!(key.logical, "Q");
                        assert_eq!(key.location, KeyLocation::Standard);
                        assert_eq!(key.modifiers, 0b11);
                        assert_eq!(key.phase, [KeyPhase::Press, KeyPhase::Release][delivered - 3]);
                    },
                    (5, Delivery::Text { text, .. }) => assert_eq!(text, "é"),
                    (6, Delivery::Paste(text)) => {
                        assert_eq!(text, format!("{}\né", "x".repeat(1023)))
                    },
                    _ => panic!("typed event out of order"),
                }
                write_typed(&mut lane, &receipt);
                delivered += 1;
            },
            _ => panic!("grant ended before delivery"),
        }
    }
    let mut reply = [0];
    stdin.read_exact(&mut reply).unwrap();
    assert_eq!(reply, [b'r']);
    assert_eq!(rustix_openpty::rustix::io::ioctl_fionread(&stdin).unwrap(), 0);
    send(&mut rendezvous, b'I');

    let confirmation = loop {
        let record = typed(&mut lane, &session);
        match receiver.receive(scope, record, clock::now()).unwrap() {
            Accepted::Progress => {},
            Accepted::Ended { held, confirmation: Some(reply) } => {
                assert_eq!(held.usages(), &[0x45]);
                assert_eq!(reply.operation, Operation::End(EndReason::Ownership));
                break reply;
            },
            _ => panic!("unexpected input during revoke"),
        }
    };
    send(&mut rendezvous, b'E');
    expect(&mut rendezvous, b'A');
    write_typed(&mut lane, &confirmation);
    ping(&mut lane); // The exact owner confirmation has been applied.
    send(&mut rendezvous, b'F');
    let mut fallback = [0];
    stdin.read_exact(&mut fallback).unwrap();
    assert_eq!(fallback, [b'z']);
    send(&mut rendezvous, b'Z');

    expect(&mut rendezvous, b'G');
    let binding = Binding { epoch: InputEpoch::new(2), ..binding };
    write_typed(&mut lane, &receiver.bind(binding).unwrap());
    let activated = typed(&mut lane, &session);
    assert_eq!(activated.operation, Operation::Active);
    receiver.receive(scope, activated, clock::now()).unwrap();
    send(&mut rendezvous, b'L');
    loop {
        let offer = typed(&mut lane, &session);
        if matches!(receiver.receive(scope, offer, clock::now()).unwrap(), Accepted::Deliver { .. })
        {
            break;
        }
    }
    drop(lane); // Lose the connection after application admission and before sending its receipt.
    send(&mut rendezvous, b'X');
    stdin.read_exact(&mut fallback).unwrap();
    assert_eq!(fallback, [b'q']);
    assert_eq!(rustix_openpty::rustix::io::ioctl_fionread(&stdin).unwrap(), 0);
    send(&mut rendezvous, b'Q');
}

#[test]
fn p04_live_terminal_input_delivers_revokes_and_falls_back() {
    run_live_terminal_input(std::env::current_exe().unwrap());
}

#[test]
fn p04_separate_controller_preserves_exclusive_input() {
    let directory = tempfile::tempdir().unwrap();
    let program = directory.path().join("vrowser");
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &program).unwrap();
    run_live_terminal_input(program);
}

fn run_live_terminal_input(program: std::path::PathBuf) {
    let directory = tempfile::Builder::new().prefix("p04-live-").tempdir_in("/tmp").unwrap();
    let path = directory.path().join("test");
    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();

    let mut service = VividService::start_with_wake(
        DisplayGeometry {
            viewport_width: 20,
            viewport_height: 4,
            columns: 20,
            rows: 4,
            cell_width: 1,
            cell_height: 1,
        },
        Arc::new(|_| {}),
    )
    .unwrap();
    let endpoint = service.prepare_terminal_input().unwrap().to_owned();
    let pty = tty::new(
        &Options {
            shell: Some(Shell::new(
                program.into_os_string().into_string().unwrap(),
                vec![
                    "--exact".into(),
                    "vivid::terminal_input::tests::p04_local_client_subprocess".into(),
                ],
            )),
            env: [
                (CONTROL.to_owned(), path.into_os_string().into_string().unwrap()),
                (INPUT_ENDPOINT.to_owned(), endpoint),
                ("VIVID_ENDPOINT_CONTROL".into(), service.control_endpoint().to_owned()),
                ("VIVID_ROOT_SECRET".into(), service.root_secret().to_owned()),
            ]
            .into(),
            observe_input: true,
            ..Options::default()
        },
        WindowSize { num_lines: 4, num_cols: 20, cell_width: 1, cell_height: 1 },
        1,
    )
    .unwrap();
    let worker = Worker::new(pty);
    service.set_desktop_input_focus(true);
    service.attach_terminal_input(worker.sender.clone()).unwrap();

    let deadline = Instant::now() + LIMIT;
    let (mut rendezvous, _) = loop {
        match listener.accept() {
            Ok(peer) => break peer,
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            },
            Err(error) => panic!("local client did not connect: {error}"),
        }
    };
    rendezvous.set_nonblocking(false).unwrap();
    rendezvous.set_read_timeout(Some(LIMIT)).unwrap();
    expect(&mut rendezvous, b'R');

    worker.legacy(b"ab", 1);
    assert!(matches!(
        worker.events.recv_timeout(LIMIT).unwrap(),
        TerminalEvent::PtyWriteComplete(1)
    ));
    send(&mut rendezvous, b'B');
    expect(&mut rendezvous, b'P');

    worker.gesture(key(KeyPhase::Press));
    send(&mut rendezvous, b'D');
    expect(&mut rendezvous, b'T');
    worker.gesture(key(KeyPhase::Repeat));
    worker.gesture(key(KeyPhase::Release));
    worker.gesture(ctrl_shift_q(KeyPhase::Press));
    worker.gesture(ctrl_shift_q(KeyPhase::Release));
    worker.gesture(TerminalGesture::text("é".into(), b"unexpected legacy".to_vec()));
    worker.gesture(TerminalGesture::paste(
        format!("{}\r\né", "x".repeat(1023)),
        b"unexpected legacy".to_vec(),
    ));
    worker.gesture(key(KeyPhase::Press));
    worker.sender.send(Msg::TerminalReply(b"r".as_slice().into())).unwrap();
    expect(&mut rendezvous, b'I');

    service.set_desktop_input_focus(false);
    // A focus change revokes the grant even when focus returns before the next PTY tick.
    service.set_desktop_input_focus(true);
    expect(&mut rendezvous, b'E');
    worker.legacy(b"refused", 2);
    assert!(matches!(
        worker.events.recv_timeout(LIMIT).unwrap(),
        TerminalEvent::PtyWriteRefused(2)
    ));
    send(&mut rendezvous, b'A');
    expect(&mut rendezvous, b'F');
    worker.gesture(TerminalGesture::text("z".into(), b"z".to_vec()));
    expect(&mut rendezvous, b'Z');

    send(&mut rendezvous, b'G');
    expect(&mut rendezvous, b'L');
    worker.gesture(key(KeyPhase::Press));
    expect(&mut rendezvous, b'X');
    let deadline = Instant::now() + LIMIT;
    loop {
        worker.legacy(b"q", 3);
        match worker.events.recv_timeout(LIMIT).unwrap() {
            TerminalEvent::PtyWriteComplete(3) => break,
            TerminalEvent::PtyWriteRefused(3) => assert!(Instant::now() < deadline),
            _ => panic!("unexpected write completion"),
        }
    }
    expect(&mut rendezvous, b'Q');
}

#[test]
fn p04_remote_vvssh_terminal_input() {
    let Ok(host) = std::env::var("VIVIDO_P04_SSH_HOST") else { return };
    let variable = |name| std::env::var(name).unwrap();
    let mode = std::env::var("VIVIDO_P04_SSH_MEDIA_MODE").unwrap_or_else(|_| "separate".into());
    let transport = match mode.as_str() {
        "shared" => "--shared-media-transport",
        "separate" => "--separate-media-transport",
        _ => panic!("invalid vvssh media test mode"),
    };
    let sample = std::env::var("VIVIDO_P04_SSH_MEDIA_SAMPLE").unwrap_or_default();
    const RESPONSIVENESS: Duration = Duration::from_millis(500);
    let mut service = VividService::start_with_wake(
        DisplayGeometry {
            viewport_width: 640,
            viewport_height: 384,
            columns: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        },
        Arc::new(|_| {}),
    )
    .unwrap();
    let endpoint = service.prepare_terminal_input().unwrap().to_owned();
    let pty = tty::new(
        &Options {
            shell: Some(Shell::new(
                variable("VIVIDO_P04_SSH_LOCAL"),
                vec![
                    transport.into(),
                    "--terminal-input".into(),
                    "--no-agent-mesh".into(),
                    "--no-receive-drops".into(),
                    "-o".into(),
                    "BatchMode=yes".into(),
                    "-o".into(),
                    "StrictHostKeyChecking=yes".into(),
                    "-o".into(),
                    "Compression=no".into(),
                    "-o".into(),
                    format!("UserKnownHostsFile={}", variable("VIVIDO_P04_SSH_HOST_KEYS")),
                    "-i".into(),
                    variable("VIVIDO_P04_SSH_IDENTITY"),
                    "-p".into(),
                    variable("VIVIDO_P04_SSH_PORT"),
                    host,
                    "env".into(),
                    "VIVIDO_P04_SSH_CLAIMANT=1".into(),
                    format!("VIVIDO_P04_SSH_MEDIA_MODE={mode}"),
                    format!("VIVIDO_P04_SSH_MEDIA_SAMPLE={sample}"),
                    variable("VIVIDO_P04_SSH_CLIENT"),
                    "--nocapture".into(),
                    "--exact".into(),
                    "ssh_terminal_input_claimant".into(),
                ],
            )),
            env: [
                ("VVSSH_REMOTE_INPUT_HELPER".into(), variable("VIVIDO_P04_SSH_HELPER")),
                (INPUT_ENDPOINT.into(), endpoint),
                ("VIVID_ENDPOINT_CONTROL".into(), service.control_endpoint().to_owned()),
                ("VIVID_ROOT_SECRET".into(), service.root_secret().to_owned()),
            ]
            .into(),
            observe_input: true,
            ..Options::default()
        },
        WindowSize { num_lines: 24, num_cols: 80, cell_width: 8, cell_height: 16 },
        1,
    )
    .unwrap();
    let worker = Worker::new(pty);
    service.set_desktop_input_focus(true);
    service.attach_terminal_input(worker.sender.clone()).unwrap();
    worker.wait_for_marker("P04:DRAIN");
    worker.gesture(TerminalGesture::text("ab".into(), b"ab".to_vec()));
    worker.wait_for_marker("P04:ACTIVE");
    if !sample.is_empty() {
        worker.wait_for_marker("P04:MEASURING");
    }

    let wall_micros = || {
        u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros()).unwrap()
    };
    let typed_at = Instant::now();
    let typed_sent_us = wall_micros();
    worker.gesture(key(KeyPhase::Press));
    worker.gesture(key(KeyPhase::Repeat));
    worker.gesture(key(KeyPhase::Release));
    worker.gesture(ctrl_shift_q(KeyPhase::Press));
    worker.gesture(ctrl_shift_q(KeyPhase::Release));
    worker.gesture(TerminalGesture::text("é".into(), b"unexpected legacy".to_vec()));
    worker.gesture(TerminalGesture::paste(
        format!("{}\r\né", "x".repeat(1023)),
        b"unexpected paste".to_vec(),
    ));
    worker.gesture(key(KeyPhase::Press));
    worker.sender.send(Msg::TerminalReply(b"r".as_slice().into())).unwrap();
    worker.wait_for_marker("P04:DELIVERED");
    let typed = typed_at.elapsed();

    let revoke_at = Instant::now();
    let revoke_sent_us = wall_micros();
    service.set_desktop_input_focus(false);
    service.set_desktop_input_focus(true);
    worker.wait_for_marker("P04:REVOKED");
    let revoke = revoke_at.elapsed();
    worker.gesture(TerminalGesture::text("z".into(), b"z".to_vec()));
    worker.wait_for_marker("P04:FALLBACK");
    if !sample.is_empty() {
        let observed = worker.wait_for_marker("P04:METRICS ");
        let mut metrics: serde_json::Value = serde_json::from_str(&observed).unwrap();
        metrics["mode"] = mode.into();
        metrics["sample"] = sample.into();
        metrics["typed_ms"] = (typed.as_secs_f64() * 1000.0).into();
        metrics["revoke_ms"] = (revoke.as_secs_f64() * 1000.0).into();
        metrics["typed_sent_us"] = typed_sent_us.into();
        metrics["revoke_sent_us"] = revoke_sent_us.into();
        println!("P04 SSH metrics {metrics}");
        assert!(typed <= RESPONSIVENESS, "typed delivery took {typed:?}");
        assert!(revoke <= RESPONSIVENESS, "revocation took {revoke:?}");
    }
}

mod sdk_guard;

mod vrowser;
