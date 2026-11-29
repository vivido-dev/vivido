//! Runs the SDK terminal-input guard in a real protected child PTY.

use vivid_sdk::{TerminalInputEvent, TerminalInputLane, terminal_input::TextSource};

use super::*;

const GUARD_RENDEZVOUS: &str = "VIVIDO_P04_GUARD_RENDEZVOUS";

#[test]
fn p04_sdk_guard_child() {
    let Some(path) = std::env::var_os(GUARD_RENDEZVOUS) else { return };
    let mut rendezvous = UnixStream::connect(path).unwrap();
    let stdin = io::stdin();
    let mut attrs = termios::tcgetattr(&stdin).unwrap();
    attrs.make_raw();
    termios::tcsetattr(&stdin, OptionalActions::Now, &attrs).unwrap();

    let endpoint = std::env::var(INPUT_ENDPOINT).unwrap();
    let mut guard = TerminalInputLane::connect(ProducerConfig {
        endpoint_control: Some(endpoint.clone()),
        endpoint_interactive: Some(endpoint),
        optional_profiles: vec![registry::TERMINAL_INPUT.into()],
        ..ProducerConfig::default()
    })
    .unwrap();
    assert!(!guard.has_binding());
    assert!(guard.bind().unwrap());
    assert!(guard.has_binding());
    let deadline = Instant::now() + LIMIT;
    while !guard.is_active() {
        assert!(Instant::now() < deadline, "SDK input grant did not activate");
        guard.poll(|event| panic!("input before activation: {event:?}")).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    send(&mut rendezvous, b'T');
    let mut seen = 0;
    while seen < 5 {
        assert!(Instant::now() < deadline, "SDK input delivery stalled");
        guard
            .poll(|event| {
                match (seen, event) {
                    (0, TerminalInputEvent::Input(Delivery::Key(key))) => {
                        assert_eq!(key.phase, KeyPhase::Press)
                    },
                    (1, TerminalInputEvent::Input(Delivery::Key(key))) => {
                        assert_eq!(key.phase, KeyPhase::Release)
                    },
                    (
                        2,
                        TerminalInputEvent::Input(Delivery::Text {
                            source: TextSource::InputMethod,
                            text,
                        }),
                    ) => assert_eq!(text, "é漢🙂"),
                    (3, TerminalInputEvent::Input(Delivery::Key(key))) => {
                        assert_eq!(key.phase, KeyPhase::Press);
                        send(&mut rendezvous, b'H');
                    },
                    (4, TerminalInputEvent::Release(held)) => assert_eq!(held.usages(), &[0x45]),
                    (_, event) => panic!("unexpected guard event: {event:?}"),
                }
                seen += 1;
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!guard.is_active());
    assert!(!guard.has_binding());
    let mut fallback = [0];
    io::stdin().read_exact(&mut fallback).unwrap();
    assert_eq!(fallback, *b"z");
    send(&mut rendezvous, b'Z');
}

#[test]
fn p04_sdk_guard_delivers_revokes_and_falls_back() {
    let directory = tempfile::Builder::new().prefix("p04-guard-").tempdir_in("/tmp").unwrap();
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
                std::env::current_exe().unwrap().into_os_string().into_string().unwrap(),
                vec![
                    "--exact".into(),
                    "vivid::terminal_input::tests::sdk_guard::p04_sdk_guard_child".into(),
                ],
            )),
            env: [
                (GUARD_RENDEZVOUS.to_owned(), path.into_os_string().into_string().unwrap()),
                (INPUT_ENDPOINT.to_owned(), endpoint),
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
    let mut rendezvous = loop {
        match listener.accept() {
            Ok((peer, _)) => break peer,
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            },
            Err(error) => panic!("SDK guard child did not connect: {error}"),
        }
    };
    rendezvous.set_nonblocking(false).unwrap();
    rendezvous.set_read_timeout(Some(LIMIT)).unwrap();
    expect(&mut rendezvous, b'T');
    worker.gesture(key(KeyPhase::Press));
    worker.gesture(key(KeyPhase::Release));
    worker.gesture(TerminalGesture::text("é漢🙂".into(), b"wrong legacy route".to_vec()));
    worker.gesture(key(KeyPhase::Press));
    expect(&mut rendezvous, b'H');
    service.set_desktop_input_focus(false);

    let deadline = Instant::now() + LIMIT;
    loop {
        worker.legacy(b"z", 1);
        match worker.events.recv_timeout(LIMIT).unwrap() {
            TerminalEvent::PtyWriteComplete(1) => break,
            TerminalEvent::PtyWriteRefused(1) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            },
            event => panic!("the PTY did not resume legacy writes: {event:?}"),
        }
    }
    expect(&mut rendezvous, b'Z');
}
