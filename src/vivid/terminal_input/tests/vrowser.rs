//! Native CEF regression for the direct PTY and vvssh helper.

use std::cell::Cell;
use std::io::{BufRead, BufReader};
#[cfg(target_os = "macos")]
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};

use percent_encoding::percent_decode_str;

use super::*;

#[cfg(windows)]
use crate::terminal::event::WindowSize;
#[cfg(windows)]
use crate::terminal::event_loop::{EventLoop, EventLoopSender, Msg, State, TerminalGesture};
#[cfg(windows)]
use crate::terminal::sync::FairMutex;
#[cfg(windows)]
use crate::terminal::term::{Config, test::TermSize};
#[cfg(windows)]
use crate::terminal::tty::{self, Options, Pty, Shell};
#[cfg(windows)]
use std::io::{Read, Write};
#[cfg(windows)]
use vivid_protocol::terminal_input::{Key, KeyLocation, KeyPhase};

#[cfg(windows)]
const LIMIT: Duration = Duration::from_secs(4);

#[cfg(windows)]
#[derive(Clone)]
struct Events(Arc<Mutex<Option<EventLoopSender>>>);

#[cfg(windows)]
impl EventListener for Events {
    fn send_event(&self, event: crate::terminal::event::Event) {
        if let crate::terminal::event::Event::PtyWrite(text) = event
            && let Some(worker) = self.0.lock().unwrap().as_ref()
        {
            let _ = worker.send(Msg::TerminalReply(text.into_bytes().into()));
        }
    }
}

#[cfg(windows)]
struct Worker {
    sender: EventLoopSender,
    transcript: Arc<Mutex<crate::automation::Transcript>>,
    thread: Option<JoinHandle<(EventLoop<Pty, Events>, State)>>,
}

#[cfg(windows)]
impl Worker {
    fn with_output_drain(pty: Pty, drain_on_exit: bool) -> Self {
        let events = Events(Arc::new(Mutex::new(None)));
        let terminal = Arc::new(FairMutex::new(Term::new(
            Config::default(),
            &TermSize::new(80, 24),
            events.clone(),
        )));
        let transcript = Arc::new(Mutex::new(crate::automation::Transcript::default()));
        let worker =
            EventLoop::new(terminal, events.clone(), pty, drain_on_exit, false, transcript.clone())
                .unwrap();
        let sender = worker.channel();
        *events.0.lock().unwrap() = Some(sender.clone());
        Self { sender, transcript, thread: Some(worker.spawn()) }
    }

    fn gesture(&self, gesture: TerminalGesture) {
        self.sender.send(Msg::TerminalGesture(gesture)).unwrap();
    }
}

#[cfg(windows)]
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(windows)]
#[test]
fn p05_windows_relay_denied_after_conpty_consumes_input() {
    use crate::terminal::event_loop::input_relay::PIPE_ENV;
    let directory = tempfile::tempdir().unwrap();
    let result = directory.path().join("result");
    let geometry = DisplayGeometry {
        viewport_width: 640,
        viewport_height: 384,
        columns: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let size = WindowSize { num_lines: 24, num_cols: 80, cell_width: 8, cell_height: 16 };
    let mut service = VividService::start_with_wake(geometry, Arc::new(|_| {})).unwrap();
    let endpoint = service.prepare_ssh_input(size).unwrap().to_owned();
    let options = Options {
        shell: Some(Shell::new(
            std::env::current_exe().unwrap().into_os_string().into_string().unwrap(),
            vec!["--exact".into(), "vivid::windows_p05::p05_windows_legacy_child".into()],
        )),
        env: std::collections::HashMap::from([
            (PIPE_ENV.into(), endpoint.to_string_lossy().into_owned()),
            ("VIVIDO_P05_TEST_LEGACY_RESULT".into(), result.to_string_lossy().into_owned()),
        ]),
        escape_args: true,
        ..Options::default()
    };
    let pty = tty::new(&options, size, 1).unwrap();
    let worker = Worker::with_output_drain(pty, true);
    service.attach_terminal_input(worker.sender.clone()).unwrap();
    worker.gesture(TerminalGesture::text("legacy".into(), b"legacy\r".to_vec()));
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Ok(answer) = std::fs::read(&result) {
            assert_eq!(answer, b"legacy read; relay denied");
            break;
        }
        assert!(Instant::now() < deadline, "legacy child did not record a refused cutover");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
#[test]
fn p05_windows_legacy_child() {
    use crate::terminal::event_loop::input_relay::PIPE_ENV;
    let Some(result) = std::env::var_os("VIVIDO_P05_TEST_LEGACY_RESULT") else { return };
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).unwrap();
    assert_eq!(line.trim_end_matches(['\r', '\n']), "legacy");
    let endpoint = std::env::var_os(PIPE_ENV).unwrap();
    assert_eq!(windows_pipe_admission(std::path::Path::new(&endpoint)), [0]);
    std::fs::write(result, b"legacy read; relay denied").unwrap();
}

#[cfg(windows)]
fn windows_pipe_admission(path: &std::path::Path) -> [u8; 1] {
    let mut stream = vivid_sdk::local_control::LocalStream::connect(path).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut result = [0];
    stream.read_exact(&mut result).unwrap();
    result
}

const PAGE: &str = r#"<!doctype html>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>P04 browser input</title>
<input id="editor" autofocus>
<script>
const editor = document.querySelector('#editor');
const pending = [];
let reporting = false;
let nextSequence = 0;
async function report(event) {
    pending.push([++nextSequence, event]);
    if (reporting) return;
    reporting = true;
    while (pending.length) {
        try {
            const response = await fetch('/event?' + encodeURIComponent(JSON.stringify(pending[0])),
                {cache: 'no-store'});
            if (response.ok) {
                pending.shift();
                continue;
            }
        } catch {}
        await new Promise(resolve => setTimeout(resolve, 25));
    }
    reporting = false;
}
for (const type of ['keydown', 'keyup', 'input']) {
    document.addEventListener(type,
        e => report([e.type, e.key, e.code, e.repeat, e.data, editor.value]));
}
editor.focus();
report(['ready']);
</script>
"#;

struct Page {
    listener: TcpListener,
    last_report: Cell<u64>,
}

impl Page {
    fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self { listener, last_report: Cell::new(0) }
    }

    fn port(&self) -> u16 {
        self.listener.local_addr().unwrap().port()
    }

    fn next_event(&self, deadline: Instant) -> Option<serde_json::Value> {
        while Instant::now() < deadline {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Some((sequence, event)) = Self::serve(stream) {
                        let previous = self.last_report.get();
                        // The browser may retry an event if the response is lost after receipt.
                        if sequence > previous {
                            assert_eq!(sequence, previous + 1);
                            self.last_report.set(sequence);
                            return Some(event);
                        }
                    }
                },
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                },
                Err(error) => panic!("fixture HTTP accept: {error}"),
            }
        }
        None
    }

    fn serve(mut stream: TcpStream) -> Option<(u64, serde_json::Value)> {
        stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        stream.set_write_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut headers = BufReader::new((&stream).take(4096));
        let mut request = String::new();
        headers.read_line(&mut request).ok()?;
        let path = request.split_whitespace().nth(1)?;
        if std::env::var_os("VIVIDO_P04_VROWSER_HTTP_TRACE").is_some() {
            eprintln!("fixture received {}", path.split('?').next().unwrap_or_default());
        }
        loop {
            let mut header = String::new();
            if headers.read_line(&mut header).ok()? == 0 || header == "\r\n" {
                break;
            }
        }
        let (status, body) = if path == "/" { ("200 OK", PAGE) } else { ("204 No Content", "") };
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .ok()?;
        let payload = percent_decode_str(path.strip_prefix("/event?")?).decode_utf8().ok()?;
        Some(serde_json::from_str(&payload).unwrap())
    }

    fn expect(&self, expected: serde_json::Value) {
        let deadline = Instant::now() + LIMIT;
        let actual = self.next_event(deadline);
        assert_eq!(actual, Some(expected));
    }

    fn finish_f6_probes(&self, text: &str) {
        // The activation loop retries before the first HTTP report arrives. Its extra complete
        // F6 probes can still be queued behind the first release.
        let deadline = Instant::now() + LIMIT;
        loop {
            let Some(event) =
                self.next_event(deadline.min(Instant::now() + Duration::from_millis(250)))
            else {
                return;
            };
            assert!(matches!(event[0].as_str(), Some("keydown" | "keyup")));
            assert_eq!(event[1], "F6");
            assert_eq!(event[2], "F6");
            assert_eq!(event[5], text);
        }
    }

    fn expect_legacy_z(&self, before: &str) {
        let deadline = Instant::now() + LIMIT;
        let mut event = self.next_event(deadline).expect("legacy input did not reach CEF");
        // Some CEF platforms deliver a legacy printable character without a DOM keydown.
        // The committed text must match the byte encoding on all platforms.
        if event[0] == "keydown" {
            assert!(matches!(event[1].as_str(), Some("z" | "Unidentified")));
            assert_eq!(event[5], before);
            event = self.next_event(deadline).expect("legacy text did not reach CEF");
        }
        assert_eq!(
            event,
            serde_json::json!(["input", null, null, null, "z", format!("{before}z")])
        );
    }
}

fn key(
    usage: u16,
    logical: &str,
    phase: KeyPhase,
    text: Option<&str>,
    legacy: &[u8],
) -> TerminalGesture {
    TerminalGesture::key(
        Key {
            usage,
            logical: logical.into(),
            location: KeyLocation::Standard,
            modifiers: 0,
            phase,
        },
        text.map(str::to_owned),
        legacy.to_vec(),
    )
}

fn plain_key(usage: u16, logical: &str, phase: KeyPhase) -> TerminalGesture {
    key(usage, logical, phase, None, b"WRONG-PTY-ROUTE")
}

fn env(name: &str) -> String {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is required for the vvssh browser fixture"))
}

fn ssh_options() -> Vec<String> {
    vec![
        "-o".into(),
        "BatchMode=yes".into(),
        "-o".into(),
        "StrictHostKeyChecking=yes".into(),
        "-o".into(),
        format!("UserKnownHostsFile={}", env("VIVIDO_P04_SSH_HOST_KEYS")),
        "-i".into(),
        env("VIVIDO_P04_SSH_IDENTITY"),
        "-p".into(),
        env("VIVIDO_P04_SSH_PORT"),
    ]
}

fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn remote_command(script: &str) -> Command {
    let mut command = Command::new("ssh");
    command.args(ssh_options()).args([
        "-o",
        "ConnectTimeout=5",
        "-n",
        "-T",
        &env("VIVIDO_P04_SSH_HOST"),
        script,
    ]);
    command
}

#[cfg(target_os = "macos")]
fn fixture_output(mut command: Command) -> std::process::Output {
    command.output().unwrap()
}

#[cfg(windows)]
fn fixture_output(mut command: Command) -> std::process::Output {
    use std::io::{Seek, SeekFrom};
    // Windows OpenSSH can wait indefinitely on a captured stdout pipe even after
    // the remote command exits. Log small fixture responses to regular files.
    let mut stdout = tempfile::tempfile().unwrap();
    let mut stderr = tempfile::tempfile().unwrap();
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().unwrap())
        .stderr(stderr.try_clone().unwrap())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(12);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Windows fixture SSH command timed out");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let read = |file: &mut std::fs::File| {
        file.seek(SeekFrom::Start(0)).unwrap();
        let mut bytes = Vec::new();
        file.take(64 * 1024).read_to_end(&mut bytes).unwrap();
        bytes
    };
    std::process::Output { status, stdout: read(&mut stdout), stderr: read(&mut stderr) }
}

fn read_remote_fixture_file(path: &str) -> Option<Vec<u8>> {
    let output = fixture_output(remote_command(&format!("cat {} 2>/dev/null", shell_word(path))));
    output.status.success().then_some(output.stdout)
}

fn wait_for_remote_fixture_file(path: &str) -> Vec<u8> {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(bytes) = read_remote_fixture_file(path) {
            return bytes;
        }
        assert!(Instant::now() < deadline, "remote fixture file {path} was not published");
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct HttpForward(Child);

impl HttpForward {
    #[cfg(target_os = "macos")]
    fn start(page: &Page) -> Self {
        let port = page.port();
        // Keep the page and its telemetry on loopback at each end. An independent SSH connection
        // prevents vvssh's separate Vivid transports from trying to bind the same forwarded port.
        let child = Command::new("ssh")
            .args(ssh_options())
            .args(["-o", "ConnectTimeout=5", "-o", "ExitOnForwardFailure=yes", "-T", "-R"])
            .arg(format!("127.0.0.1:{port}:127.0.0.1:{port}"))
            .arg(env("VIVIDO_P04_SSH_HOST"))
            .arg("echo ready; exec cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut forward = Self(child);
        let stdout = forward.0.stdout.take().unwrap();
        let (sender, ready) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let mut line = String::new();
            let result = BufReader::new(stdout).read_line(&mut line);
            let _ = sender.send(result.is_ok() && line.trim() == "ready");
        });
        assert_eq!(ready.recv_timeout(Duration::from_secs(8)), Ok(true));
        forward
    }

    #[cfg(windows)]
    fn start(page: &Page) -> Self {
        let port = page.port();
        let child = Command::new("ssh")
            .args(ssh_options())
            .args([
                "-o",
                "ConnectTimeout=5",
                "-o",
                "ExitOnForwardFailure=yes",
                "-n",
                "-N",
                "-T",
                "-R",
            ])
            .arg(format!("127.0.0.1:{port}:127.0.0.1:{port}"))
            .arg(env("VIVIDO_P04_SSH_HOST"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut forward = Self(child);
        let probe = format!(
            "python3 -c {} {port}",
            shell_word(
                "import socket, sys; s = socket.create_connection(('127.0.0.1', int(sys.argv[1])), 0.5); s.sendall(b'ready')",
            ),
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            assert!(forward.0.try_wait().unwrap().is_none(), "SSH reverse forward exited");
            let output = fixture_output(remote_command(&probe));
            if output.status.success()
                && let Ok((mut stream, _)) = page.listener.accept()
            {
                stream.set_read_timeout(Some(Duration::from_millis(500))).unwrap();
                let mut ready = [0; 5];
                stream.read_exact(&mut ready).unwrap();
                assert_eq!(&ready, b"ready");
                return forward;
            }
            assert!(Instant::now() < deadline, "Windows SSH reverse forward did not carry data");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for HttpForward {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "macos")]
struct InputRoute {
    typed_pty: bool,
    browser_opt_in: bool,
}

#[test]
#[cfg(target_os = "macos")]
fn p04_vrowser_native_keyboard() {
    let Ok(browser) = std::env::var("VIVIDO_P04_VROWSER") else { return };
    let ssh = std::env::var_os("VIVIDO_P04_VROWSER_SSH").is_some();
    let typed_pty = std::env::var_os("VIVIDO_P04_VROWSER_LEGACY").is_none();
    // A plain SSH session also requests typed input to exercise endpoint discovery and fallback.
    // OPT_OUT retains the helper when present, but starts Vrowser without the flag.
    let browser_opt_in = std::env::var_os("VIVIDO_P04_VROWSER_OPT_OUT").is_none()
        && (typed_pty || ssh || std::env::var_os("VIVIDO_P04_VROWSER_FLAG").is_some());
    let route = InputRoute { typed_pty, browser_opt_in };
    let page = Page::new();
    let _forward = ssh.then(|| HttpForward::start(&page));
    let profile = tempfile::tempdir().unwrap();
    let geometry = DisplayGeometry {
        viewport_width: 640,
        viewport_height: 384,
        columns: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    };
    let mut service = VividService::start_with_wake(geometry, Arc::new(|_| {})).unwrap();
    let mut child_env = vec![
        ("VIVID_ENDPOINT_CONTROL".into(), service.control_endpoint().to_owned()),
        ("VIVID_ROOT_SECRET".into(), service.root_secret().to_owned()),
    ];
    if route.typed_pty {
        let endpoint = service.prepare_terminal_input().unwrap().to_owned();
        child_env.push((INPUT_ENDPOINT.to_owned(), endpoint));
    }
    let mut args = Vec::new();
    let shell = if ssh {
        let mode = std::env::var("VIVIDO_P04_SSH_MEDIA_MODE").unwrap_or_else(|_| "separate".into());
        args.extend([
            format!("--{mode}-media-transport"),
            "--no-agent-mesh".into(),
            "--no-receive-drops".into(),
        ]);
        if route.typed_pty {
            child_env.push(("VVSSH_REMOTE_INPUT_HELPER".into(), env("VIVIDO_P04_SSH_HELPER")));
            args.push("--terminal-input".into());
        }
        args.extend(ssh_options());
        args.push(env("VIVIDO_P04_SSH_HOST"));
        if let Ok(data_home) = std::env::var("VIVIDO_P04_VROWSER_DATA_HOME") {
            args.extend(["/usr/bin/env".into(), format!("XDG_DATA_HOME={data_home}")]);
        }
        if let Ok(profile) = std::env::var("VIVIDO_P04_VROWSER_APPARMOR_PROFILE") {
            args.extend(["/usr/bin/aa-exec".into(), "-p".into(), profile, "--".into()]);
        }
        args.push(browser);
        env("VIVIDO_P04_SSH_LOCAL")
    } else {
        let home = profile.path().canonicalize().unwrap();
        child_env.push(("HOME".into(), home.display().to_string()));
        browser
    };
    run_browser(&mut service, &page, &shell, args, child_env, route);
    drop(profile);
}

#[cfg(target_os = "macos")]
fn run_browser(
    service: &mut VividService,
    page: &Page,
    shell: &str,
    mut args: Vec<String>,
    child_env: Vec<(String, String)>,
    route: InputRoute,
) {
    use serde_json::json;
    if route.browser_opt_in {
        args.push("--typed-input".into());
    }
    args.push(format!("http://127.0.0.1:{}/", page.port()));
    let pty = tty::new(
        &Options {
            shell: Some(Shell::new(shell.to_owned(), args)),
            env: child_env.into_iter().collect(),
            observe_input: route.typed_pty,
            ..Options::default()
        },
        WindowSize { num_lines: 24, num_cols: 80, cell_width: 8, cell_height: 16 },
        1,
    )
    .unwrap();
    let worker = Worker::with_output_drain(pty, true);
    service.set_desktop_input_focus(true);
    service.attach_terminal_input(worker.sender.clone()).unwrap();
    let ready = page.next_event(Instant::now() + Duration::from_secs(25));
    if ready != Some(json!(["ready"])) {
        let transcript = worker.transcript.lock().unwrap().snapshot(None, 8192).unwrap().data;
        panic!(
            "native Vrowser did not load the fixture: {ready:?}\n{}",
            String::from_utf8_lossy(&transcript)
        );
    }
    worker.sender.send(Msg::TerminalReply(b"\x1b[I".as_slice().into())).unwrap();

    if route.typed_pty && route.browser_opt_in {
        // Only a live typed grant can deliver this F6. Its PTY encoding is empty.
        let deadline = Instant::now() + LIMIT;
        loop {
            worker.gesture(key(0x3f, "F6", KeyPhase::Press, None, b""));
            worker.gesture(key(0x3f, "F6", KeyPhase::Release, None, b""));
            if let Some(event) = page.next_event(Instant::now() + Duration::from_millis(200)) {
                assert_eq!(event, json!(["keydown", "F6", "F6", false, null, ""]));
                break;
            }
            assert!(Instant::now() < deadline, "typed F6 did not reach CEF");
        }
        page.expect(json!(["keyup", "F6", "F6", false, null, ""]));
        page.finish_f6_probes("");
        worker.gesture(key(0x05, "b", KeyPhase::Press, Some("b"), b"WRONG-PTY-ROUTE"));
        worker.gesture(plain_key(0x05, "b", KeyPhase::Release));
        worker.gesture(TerminalGesture::text("é漢🙂".into(), b"WRONG-PTY-ROUTE".to_vec()));
        page.expect(json!(["keydown", "b", "KeyB", false, null, ""]));
        page.expect(json!(["input", null, null, null, "b", "b"]));
        page.expect(json!(["keyup", "b", "KeyB", false, null, "b"]));
        page.expect(json!(["input", null, null, null, "é漢🙂", "bé漢🙂"]));

        // Repeat focus-in after activation so it cannot queue a new grant on revocation.
        worker.sender.send(Msg::TerminalReply(b"\x1b[I".as_slice().into())).unwrap();
        worker.gesture(plain_key(0x07, "d", KeyPhase::Press));
        page.expect(json!(["keydown", "d", "KeyD", false, null, "bé漢🙂"]));
        // Refocusing keeps subsequent legacy gestures eligible. The relay carries the
        // focus-loss epoch even when both transitions occur in one PTY worker tick.
        service.set_desktop_input_focus(false);
        service.set_desktop_input_focus(true);
        page.expect(json!(["keyup", "d", "KeyD", false, null, "bé漢🙂"]));
        worker.gesture(TerminalGesture::text("WRONG-TYPED-ROUTE".into(), b"z".to_vec()));
        page.expect_legacy_z("bé漢🙂");
    }

    // Vrowser can exit here only by parsing the F12 press and release from the PTY.
    worker.gesture(key(0x3f, "F6", KeyPhase::Press, None, b"\x1b[24;1:1~"));
    worker.gesture(key(0x3f, "F6", KeyPhase::Release, None, b"\x1b[24;1:3~"));
    let deadline = Instant::now() + LIMIT;
    loop {
        let transcript = worker.transcript.lock().unwrap().snapshot(None, 8192).unwrap().data;
        if transcript.windows(8).any(|bytes| bytes == b"\x1b[?1049l") {
            break;
        }
        assert!(Instant::now() < deadline, "Vrowser did not restore its terminal modes");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Drives the standard vvmux client and server through two authenticated terminal lanes.
#[test]
fn p05_vvmux_native_keyboard() {
    let (Ok(mux), Ok(browser), Ok(helper)) = (
        std::env::var("VIVIDO_P05_VVMUX"),
        std::env::var("VIVIDO_P04_VROWSER"),
        std::env::var("VIVIDO_P05_HELPER_DIR"),
    ) else {
        return;
    };
    let remote_root = std::env::var("VIVIDO_P05_SSH_ROOT").ok();
    let ssh = remote_root.is_some();
    #[cfg(windows)]
    if !ssh {
        return;
    }
    #[cfg(target_os = "macos")]
    let temporary = tempfile::Builder::new().prefix("vt5-").tempdir_in("/tmp").unwrap();
    #[cfg(windows)]
    let temporary = tempfile::Builder::new().prefix("vt5-").tempdir().unwrap();
    let local_root = temporary.path().canonicalize().unwrap();
    let root = remote_root.as_deref().unwrap_or_else(|| local_root.to_str().unwrap());
    let config = format!("{root}/config.toml");
    let opt_in = std::env::var_os("VIVIDO_P05_LEGACY").is_none();
    let mux_modes = std::env::var_os("VIVIDO_P05_MUX_MODES").is_some();
    let bulk_client = std::env::var("VIVIDO_P05_BULK_CLIENT").ok();
    let peer = std::env::var("VIVIDO_P05_PEER_ROOT").ok();
    let text = std::env::var("VIVIDO_P05_COMMIT_TEXT").unwrap_or_else(|_| "é漢🙂".into());
    assert!(bulk_client.is_none() || (ssh && opt_in), "bulk load requires opted-in SSH");
    assert!(peer.is_none() || (ssh && opt_in), "paired owners require opted-in SSH");
    let typed_setting = if opt_in { "typed_input = true\n" } else { "" };
    let configuration = format!("[general]\n{typed_setting}[plugins]\nenabled = false\n");
    let command_path = if ssh {
        let output = fixture_output(remote_command(&format!(
            "umask 077; printf %s {} > {}",
            shell_word(&configuration),
            shell_word(&config),
        )));
        assert!(output.status.success(), "could not write the remote mux configuration");
        format!("{helper}:/usr/local/bin:/usr/bin:/bin")
    } else {
        std::fs::write(&config, configuration).unwrap();
        std::env::join_paths(
            std::iter::once(std::path::PathBuf::from(helper))
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
        )
        .unwrap()
        .into_string()
        .unwrap()
    };
    let mux_env = [
        ("PATH", command_path),
        ("XDG_RUNTIME_DIR", root.to_owned()),
        ("XDG_STATE_HOME", root.to_owned()),
        ("XDG_CONFIG_HOME", root.to_owned()),
        ("XDG_DATA_HOME", root.to_owned()),
        ("AGENT_MESH_WATCH", "off".into()),
        ("HOME", root.to_owned()),
        ("SHELL", "/bin/sh".into()),
        ("TERM", "xterm-256color".into()),
    ];
    let remote_args = |args: &[&str]| {
        std::iter::once("env".to_owned())
            .chain(mux_env.iter().map(|(key, value)| format!("{key}={value}")))
            .chain([mux.clone(), "--config".into(), config.clone()])
            .chain(args.iter().map(|arg| (*arg).to_owned()))
            .collect::<Vec<_>>()
    };
    let mux_command = |args: &[&str]| {
        if ssh {
            let words: Vec<_> = remote_args(args).iter().map(|word| shell_word(word)).collect();
            let mut script = format!("exec {}", words.join(" "));
            if args.first() == Some(&"new") {
                // Detached startup must not retain an administrative SSH output stream.
                script.push_str(&format!(" >{} 2>&1", shell_word(&format!("{root}/startup.log"))));
            }
            if args.get(3) == Some(&"run") {
                script.push_str(&format!(" >{} 2>&1", shell_word(&format!("{root}/run.log"))));
            }
            remote_command(&script)
        } else {
            let mut command = Command::new(&mux);
            command.arg("--config").arg(&config).args(args).envs(mux_env.clone());
            command
        }
    };
    let run = |args: &[&str]| {
        let output = fixture_output(mux_command(args));
        if !output.status.success() && ssh && args.first() == Some(&"new") {
            let log = read_remote_fixture_file(&format!("{root}/startup.log")).unwrap_or_default();
            panic!("remote mux startup failed: {}", String::from_utf8_lossy(&log));
        }
        if ssh && args.get(3) == Some(&"run") {
            let log = read_remote_fixture_file(&format!("{root}/run.log")).unwrap_or_default();
            assert!(
                output.status.success(),
                "remote mux run failed: {}",
                String::from_utf8_lossy(&log)
            );
            return log;
        }
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    };
    run(&["new", "-d", "-s", "p05"]);
    struct StopMux(Command);
    impl Drop for StopMux {
        fn drop(&mut self) {
            let _ = self.0.status();
        }
    }
    let mut stop = mux_command(&["kill-session", "-t", "p05"]);
    stop.stdout(Stdio::null()).stderr(Stdio::null());
    let _stop = StopMux(stop);
    let page = Page::new();
    let _forward = ssh.then(|| HttpForward::start(&page));
    let browser_launcher = if ssh {
        std::env::var("VIVIDO_P04_VROWSER_APPARMOR_PROFILE")
            .ok()
            .map(|profile| format!("/usr/bin/aa-exec -p {} -- ", shell_word(&profile)))
            .unwrap_or_default()
    } else {
        String::new()
    };
    let browser_command = format!(
        "exec {browser_launcher}{} --typed-input http://127.0.0.1:{}/",
        shell_word(&browser),
        page.port()
    );
    let mut open = vec!["msg", "-t", "p05", "run", &browser_command];
    if mux_modes {
        open.extend(["--placement", "float"]);
    }
    let opened = run(&open);
    let opened: serde_json::Value = serde_json::from_slice(&opened).unwrap();
    let pane = opened
        .get("pane_id")
        .and_then(serde_json::Value::as_u64)
        .or_else(|| opened.pointer("/result/pane_id").and_then(serde_json::Value::as_u64))
        .unwrap_or_else(|| panic!("missing opened pane: {opened}"))
        .to_string();
    let synchronize_owners = |phase: &str| {
        let Some(peer) = &peer else { return };
        assert_eq!(pane, "2", "both owners must reuse browser pane ID 2");
        let marker = shell_word(&format!("{root}/{phase}"));
        let temporary = shell_word(&format!("{root}/{phase}.tmp"));
        let publish = fixture_output(remote_command(&format!(
            "printf %s {} > {temporary} && mv {temporary} {marker}",
            shell_word(&text),
        )));
        assert!(publish.status.success(), "could not publish the owner checkpoint");
        let other_text = wait_for_remote_fixture_file(&format!("{peer}/{phase}"));
        assert_ne!(other_text, text.as_bytes(), "paired owners must use distinct typed text");
    };
    // Connect while the session is detached, so attachment must announce the resized target to
    // the existing inner lane before it can bind.
    let ready = page.next_event(Instant::now() + Duration::from_secs(20));
    assert_eq!(ready, Some(serde_json::json!(["ready"])), "nested Vrowser did not start");

    let start_attachment = |direct_pane: Option<&str>, start_bulk| {
        let mut attach = vec!["attach", "-t", "p05"];
        if let Some(pane_id) = direct_pane {
            attach.extend(["--pane-id", pane_id]);
        }
        let shell = if ssh {
            let mode =
                std::env::var("VIVIDO_P04_SSH_MEDIA_MODE").unwrap_or_else(|_| "separate".into());
            let mut args = vec![
                format!("--{mode}-media-transport"),
                "--terminal-input".into(),
                "--no-agent-mesh".into(),
                "--no-receive-drops".into(),
            ];
            args.extend(ssh_options());
            args.push(env("VIVIDO_P04_SSH_HOST"));
            if let Some(client) = bulk_client.as_ref().filter(|_| start_bulk) {
                // The shell execs the mux as the helper's foreground child. Its bulk producer
                // runs independently on the same SSH media transports.
                let script = format!(
                    "env -u VIVIDO_TERMINAL_INPUT_ENDPOINT -u VIVIDO_TERMINAL_INPUT_ROOT_SECRET \
                 VIVIDO_P05_BULK_ROOT={} VIVIDO_P04_SSH_MEDIA_MODE={} {} \
                 --exact p05_bulk_pressure_during_nested_terminal_input >{} 2>&1 & exec \"$@\"",
                    shell_word(root),
                    shell_word(&mode),
                    shell_word(client),
                    shell_word(&format!("{root}/bulk.log")),
                );
                args.extend(["sh".into(), "-c".into(), script, "sh".into()]);
            }
            args.extend(remote_args(&attach));
            Shell::new(env("VIVIDO_P04_SSH_LOCAL"), args)
        } else {
            let mut args = vec!["--config".into(), config.clone()];
            args.extend(attach.into_iter().map(str::to_owned));
            Shell::new(mux.clone(), args)
        };
        let geometry = DisplayGeometry {
            viewport_width: 640,
            viewport_height: 384,
            columns: 80,
            rows: 24,
            cell_width: 8,
            cell_height: 16,
        };
        let mut service = VividService::start_with_wake(geometry, Arc::new(|_| {})).unwrap();
        let size = WindowSize { num_lines: 24, num_cols: 80, cell_width: 8, cell_height: 16 };
        #[cfg(target_os = "macos")]
        let input_endpoint = service.prepare_terminal_input().unwrap().to_owned();
        let mut child_env = std::collections::HashMap::from([
            ("VIVID_ENDPOINT_CONTROL".into(), service.control_endpoint().to_owned()),
            ("VIVID_ROOT_SECRET".into(), service.root_secret().to_owned()),
        ]);
        #[cfg(target_os = "macos")]
        child_env.insert(INPUT_ENDPOINT.into(), input_endpoint);
        #[cfg(windows)]
        let windows_endpoint = {
            use crate::terminal::event_loop::input_relay::{PIPE_ENV, PIPE_SERVER_PID_ENV};
            let endpoint = service.prepare_ssh_input(size).unwrap().to_owned();
            child_env.insert(PIPE_ENV.into(), endpoint.to_string_lossy().into_owned());
            child_env.insert(PIPE_SERVER_PID_ENV.into(), std::process::id().to_string());
            endpoint
        };
        if ssh {
            child_env.insert("VVSSH_REMOTE_INPUT_HELPER".into(), env("VIVIDO_P04_SSH_HELPER"));
        } else {
            child_env.extend(mux_env.iter().map(|(key, value)| ((*key).to_owned(), value.clone())));
        }
        let pty = tty::new(
            &Options {
                shell: Some(shell.clone()),
                env: child_env,
                #[cfg(target_os = "macos")]
                observe_input: true,
                #[cfg(windows)]
                escape_args: true,
                ..Options::default()
            },
            size,
            1,
        )
        .unwrap();
        let worker = Worker::with_output_drain(pty, true);
        service.set_desktop_input_focus(true);
        service.attach_terminal_input(worker.sender.clone()).unwrap();
        #[cfg(windows)]
        assert_eq!(
            windows_pipe_admission(&windows_endpoint),
            [0],
            "an unrelated same-user process was admitted to the vvssh relay"
        );
        (service, worker)
    };
    let (service, worker) = start_attachment(None, true);
    if bulk_client.is_some() {
        assert_eq!(wait_for_remote_fixture_file(&format!("{root}/bulk-ready")), b"ready");
    }
    // Pane startup and attachment both publish terminal modes. Finish processing the startup
    // boundary before injecting the first test gesture.
    let startup = Instant::now() + Duration::from_millis(300);
    while let Some(event) = page.next_event(startup) {
        assert_ne!(event[0], "input", "startup wrote unexpected text: {event}");
    }

    if !opt_in {
        worker.gesture(TerminalGesture::text("WRONG-TYPED-ROUTE".into(), b"z".to_vec()));
        page.expect_legacy_z("");
        return;
    }

    let expect_typed_f6 = |worker: &Worker, content: &str, timeout: Duration, failure: &str| {
        let deadline = Instant::now() + timeout;
        'activate: loop {
            worker.gesture(key(0x3f, "F6", KeyPhase::Press, None, b""));
            worker.gesture(key(0x3f, "F6", KeyPhase::Release, None, b""));
            let probe = Instant::now() + Duration::from_millis(180);
            while let Some(event) = page.next_event(probe) {
                if event == serde_json::json!(["keydown", "F6", "F6", false, null, content]) {
                    page.expect(serde_json::json!(["keyup", "F6", "F6", false, null, content]));
                    break 'activate;
                }
                assert!(
                    matches!(event[0].as_str(), Some("keydown" | "keyup"))
                        && event[1] == "Unidentified",
                    "unexpected event while awaiting the typed grant: {event}"
                );
            }
            if Instant::now() >= deadline {
                let transcript =
                    worker.transcript.lock().unwrap().snapshot(None, 8192).unwrap().data;
                panic!("{failure}\n{}", String::from_utf8_lossy(&transcript),);
            }
        }
        page.finish_f6_probes(content);
    };
    expect_typed_f6(&worker, "", Duration::from_secs(8), "nested F6 did not reach Vrowser");
    synchronize_owners("owner-active");
    worker.gesture(TerminalGesture::text(text.clone(), b"WRONG-OUTER-ROUTE".to_vec()));
    page.expect(serde_json::json!(["input", null, null, null, text, text]));
    worker.gesture(plain_key(0x07, "d", KeyPhase::Press));
    page.expect(serde_json::json!(["keydown", "d", "KeyD", false, null, text]));

    run(&["msg", "-t", "p05", "focus", "--pane-id", "1"]);
    page.expect(serde_json::json!(["keyup", "d", "KeyD", false, null, text]));
    let mark = format!("{root}/legacy");
    let bytes = format!("printf 'legacy' > {}\n", shell_word(&mark));
    let read_mark =
        || if ssh { read_remote_fixture_file(&mark) } else { std::fs::read(&mark).ok() };
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(received) = read_mark() {
            assert_eq!(received, b"legacy");
            break;
        }
        worker
            .gesture(TerminalGesture::text("WRONG-TYPED-ROUTE".into(), bytes.as_bytes().to_vec()));
        assert!(Instant::now() < deadline, "neighboring shell did not receive its legacy bytes");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(page.next_event(Instant::now() + Duration::from_millis(150)).is_none());
    run(&["msg", "-t", "p05", "focus", "--pane-id", &pane]);
    expect_typed_f6(&worker, &text, LIMIT, "refocused pane did not get a fresh route");
    synchronize_owners("owner-recovered");

    if mux_modes {
        let hold = || {
            worker.gesture(plain_key(0x08, "e", KeyPhase::Press));
            page.expect(serde_json::json!(["keydown", "e", "KeyE", false, null, text]));
        };
        let expect_release = || {
            page.expect(serde_json::json!(["keyup", "e", "KeyE", false, null, text]));
            assert!(page.next_event(Instant::now() + Duration::from_millis(150)).is_none());
        };

        hold();
        run(&["msg", "-t", "p05", "sync-input", "--on", "--pane-id", &pane]);
        expect_release();
        run(&["msg", "-t", "p05", "sync-input", "--off", "--pane-id", &pane]);
        expect_typed_f6(&worker, &text, LIMIT, "sync-input left the typed route inactive");

        hold();
        for phase in [KeyPhase::Press, KeyPhase::Release] {
            worker.gesture(TerminalGesture::key(
                Key {
                    usage: 0x05,
                    logical: "b".into(),
                    location: KeyLocation::Standard,
                    modifiers: 2,
                    phase,
                },
                None,
                Vec::new(),
            ));
        }
        worker.gesture(key(0x2f, "[", KeyPhase::Press, None, b""));
        expect_release();
        worker.gesture(TerminalGesture::text("WRONG-TYPED-ROUTE".into(), b"q".to_vec()));
        expect_typed_f6(&worker, &text, LIMIT, "copy mode left the typed route inactive");

        hold();
        run(&["msg", "-t", "p05", "action", "enter-floating-move-mode"]);
        expect_release();
        worker.gesture(key(0x29, "Escape", KeyPhase::Press, None, b"\x1b"));
        expect_typed_f6(&worker, &text, LIMIT, "floating edit mode left the typed route inactive");
        println!("P05 mux modes released held E and restored typed input");
    }

    let (_service, worker) = if mux_modes
        || std::env::var_os("VIVIDO_P05_DETACH_REATTACH").is_some()
    {
        let clients = || {
            serde_json::from_slice::<serde_json::Value>(&run(&["msg", "-t", "p05", "list-clients"]))
                .unwrap()
        };
        let before = clients();
        let attached = before["clients"].as_array().unwrap();
        assert_eq!(attached.len(), 1, "fixture requires one attached client");
        let client = attached[0]["client_id"].as_u64().unwrap();

        worker.gesture(plain_key(0x08, "e", KeyPhase::Press));
        page.expect(serde_json::json!(["keydown", "e", "KeyE", false, null, text]));
        run(&["msg", "-t", "p05", "detach-client", "--client-id", &client.to_string()]);
        page.expect(serde_json::json!(["keyup", "e", "KeyE", false, null, text]));
        assert!(clients()["clients"].as_array().unwrap().is_empty());
        assert!(page.next_event(Instant::now() + Duration::from_millis(150)).is_none());
        drop(worker);
        drop(service);

        let direct_pane = mux_modes.then_some(pane.as_str());
        let (service, worker) = start_attachment(direct_pane, false);
        expect_typed_f6(&worker, &text, LIMIT, "reattached pane did not get a fresh route");
        let after = clients();
        let attached = after["clients"].as_array().unwrap();
        assert_eq!(attached.len(), 1, "fixture requires one reattached client");
        if mux_modes {
            assert_eq!(after["view"]["kind"], "pane");
            assert_eq!(after["view"]["pane_id"], pane.parse::<u64>().unwrap());
        }
        let new_client = attached[0]["client_id"].as_u64().unwrap();
        assert_ne!(new_client, client);
        println!("P05 reattached client {client} as {new_client} after releasing held E");
        (service, worker)
    } else {
        (service, worker)
    };

    // A typed F12 ends Vrowser on release. Both gestures carry empty legacy encodings.
    let browser_pane: u64 = pane.parse().unwrap();
    let browser_alive = || {
        let layout: serde_json::Value =
            serde_json::from_slice(&run(&["msg", "-t", "p05", "list-tabs"])).unwrap();
        layout["tabs"].as_array().unwrap().iter().any(|tab| {
            tab["pane_ids"].as_array().unwrap().iter().any(|id| id.as_u64() == Some(browser_pane))
        })
    };
    worker.gesture(key(0x45, "F12", KeyPhase::Press, None, b""));
    worker.gesture(key(0x3f, "F6", KeyPhase::Press, None, b""));
    worker.gesture(key(0x3f, "F6", KeyPhase::Release, None, b""));
    page.expect(serde_json::json!(["keydown", "F6", "F6", false, null, text]));
    page.expect(serde_json::json!(["keyup", "F6", "F6", false, null, text]));
    assert!(browser_alive(), "the browser exited before the F12 release");
    worker.gesture(key(0x45, "F12", KeyPhase::Release, None, b""));
    let deadline = Instant::now() + LIMIT;
    while browser_alive() {
        assert!(Instant::now() < deadline, "the typed F12 release did not exit the browser");
        std::thread::sleep(Duration::from_millis(100));
    }

    if bulk_client.is_some() {
        let stop = remote_command(&format!(": > {}", shell_word(&format!("{root}/bulk-stop"))))
            .status()
            .unwrap();
        assert!(stop.success(), "could not stop the fixture bulk producer");
        let result = wait_for_remote_fixture_file(&format!("{root}/bulk-result"));
        let result: serde_json::Value = serde_json::from_slice(&result).unwrap();
        println!("P05 SSH bulk metrics {result}");
    }
}
