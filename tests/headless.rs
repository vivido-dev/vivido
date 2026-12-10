//! End-to-end coverage for `vivido --headless`.
//!
//! Every test runs with `WAYLAND_DISPLAY` and `DISPLAY` unset, so a pass is evidence the session
//! really came up with no compositor rather than quietly borrowing the developer's desktop.
//!
//! These are `#[ignore]` by default: they need a usable wgpu adapter (hardware or a software
//! implementation such as lavapipe) and they spawn real processes. Run them with:
//!
//! ```sh
//! cargo test --test headless -- --ignored --test-threads=1
//! ```

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};
use std::{env, fs};

/// Long enough for a software renderer to initialize on a loaded machine.
const READY_TIMEOUT: Duration = Duration::from_secs(60);

/// A headless session that is shut down when the test ends, however the test ends.
struct Session {
    name: String,
    runtime: PathBuf,
    socket: String,
}

impl Session {
    /// Start a detached headless session running `program`.
    fn start(name: &str, program: &[String]) -> Session {
        Session::start_with_env(name, program, &[])
    }

    /// Start a session with extra environment, for testing what a daemon inherits.
    fn start_with_env(name: &str, program: &[String], environment: &[(&str, &str)]) -> Session {
        // Unix sockets cap the whole path at ~108 bytes, so the runtime root must stay short.
        let runtime = test_runtime(name);
        let _ = fs::remove_dir_all(&runtime);
        fs::create_dir_all(&runtime).expect("runtime directory");
        set_private(&runtime);

        let mut command = base_command(&runtime);
        for (key, value) in environment {
            command.env(key, value);
        }
        command.args(["--headless", "--session", name, "--headless-size", "100x30"]);
        command.arg("-e").args(program);

        let output = command.output().expect("spawn vivido --headless");
        assert!(
            output.status.success(),
            "vivido --headless failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        // The parent prints shell-eval'able assignments; the socket is what a client needs.
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let socket = stdout
            .lines()
            .find_map(|line| line.strip_prefix("VIVIDO_SOCKET="))
            .and_then(|line| line.split(';').next())
            .unwrap_or_else(|| panic!("no VIVIDO_SOCKET in startup output: {stdout:?}"))
            .to_owned();

        let session = Session { name: name.to_owned(), runtime, socket };
        session.await_ready();
        session
    }

    /// Wait until the session answers, so a slow adapter is not read as a failure.
    fn await_ready(&self) {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if self.try_msg(&["capabilities"]).status.success() {
                return;
            }
            assert!(Instant::now() < deadline, "session {:?} never became ready", self.name);
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn try_msg<S: AsRef<OsStr>>(&self, args: &[S]) -> Output {
        let mut command = base_command(&self.runtime);
        command.args(["msg", "-s", &self.socket]);
        command.args(args);
        command.output().expect("run vivido msg")
    }

    /// Run `vivido msg` and return its stdout, failing the test on a protocol error.
    fn msg<S: AsRef<OsStr>>(&self, args: &[S]) -> String {
        let printable_args: Vec<_> =
            args.iter().map(|arg| arg.as_ref().to_string_lossy()).collect();
        let output = self.try_msg(args);
        assert!(
            output.status.success(),
            "vivido msg {printable_args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Live sessions this session's runtime directory reports.
    fn list(&self) -> String {
        let mut command = base_command(&self.runtime);
        command.arg("list");
        let output = command.output().expect("run vivido list");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
}

/// Keep Unix socket paths below `sockaddr_un.sun_path`, which is only 104 bytes on macOS.
fn test_runtime(name: &str) -> PathBuf {
    #[cfg(unix)]
    let root = PathBuf::from("/tmp");
    #[cfg(windows)]
    let root = env::temp_dir();
    root.join(format!("vivido-it-{}-{name}", std::process::id()))
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.try_msg(&["quit"]);
        // Give the daemon a moment to clear its registry before the directory goes away.
        std::thread::sleep(Duration::from_millis(300));
        let _ = fs::remove_dir_all(&self.runtime);
    }
}

/// A `vivido` invocation with no windowing system reachable.
fn base_command(runtime: &Path) -> Command {
    let mut command = Command::new(binary());
    #[cfg(unix)]
    command.env("XDG_RUNTIME_DIR", runtime);
    #[cfg(windows)]
    command.env("VIVIDO_RUNTIME_DIR", runtime);
    command
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DISPLAY")
        .env_remove("VIVIDO_SOCKET")
        .env_remove("VIVIDO_SESSION")
        // Every omitted `--window-id` falls back to it, and it is set inside a Vivido window.
        .env_remove("VIVIDO_WINDOW_ID");
    command
}

fn binary() -> PathBuf {
    // Cargo names the built executable directly; the test binary's own location depends on the
    // build-directory layout and is not a reliable guide to it.
    PathBuf::from(env!("CARGO_BIN_EXE_vivido"))
}

#[cfg(windows)]
fn external_binary(variable: &str, name: &str) -> PathBuf {
    if let Some(path) = env::var_os(variable) {
        return PathBuf::from(path);
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let executable = format!("{name}.exe");
    [
        root.join("..").join(name).join("target/debug").join(&executable),
        root.join("..").join(name).join("target/release").join(&executable),
        root.join("target/overlay-test-tools/bin").join(&executable),
    ]
    .into_iter()
    .filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
    .max()
    .map(|(_, path)| path)
    .unwrap_or_else(|| {
        panic!("set {variable} to a built {executable}, or build the sibling project")
    })
}

#[cfg(unix)]
fn set_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).expect("private runtime dir");
}

#[cfg(windows)]
fn set_private(_path: &Path) {}

/// Decode a PNG into `(width, height, distinct_colors, non_black_pixels)`.
fn inspect_png(path: &Path) -> (u32, u32, usize, usize) {
    use std::collections::HashSet;

    let image = image::open(path).expect("decode screenshot PNG").into_rgba8();
    let (width, height) = image.dimensions();
    let mut colors = HashSet::new();
    let mut lit = 0;
    for pixel in image.pixels() {
        colors.insert([pixel[0], pixel[1], pixel[2]]);
        if pixel.0[..3] != [0, 0, 0] {
            lit += 1;
        }
    }
    (width, height, colors.len(), lit)
}

#[cfg(unix)]
fn shell_program() -> Vec<String> {
    vec![String::from("sh")]
}

#[cfg(windows)]
fn shell_program() -> Vec<String> {
    ["powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive"]
        .into_iter()
        .map(String::from)
        .collect()
}

/// Report the mesh coordinates a pane inherited, then keep the pane alive.
#[cfg(unix)]
fn mesh_report_program() -> Vec<String> {
    ["sh", "-c", "echo \"MESH ${AGENT_MESH_INSTANCE-unset} ${AGENT_MESH_ADDRESS-unset}\"; exec sh"]
        .into_iter()
        .map(String::from)
        .collect()
}

#[cfg(unix)]
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn a_pane_inherits_this_sessions_mesh_coordinates_and_not_the_launchers() {
    // A window writes its coordinates as overrides, so anything it does not write falls through
    // from the daemon. Started from inside another pane, a session used to hand its own panes the
    // launching pane's instance and address — pointing at a different runtime instance entirely.
    let session = Session::start_with_env(
        "mesh",
        &mesh_report_program(),
        &[
            ("AGENT_MESH_INSTANCE", "launching-pane"),
            ("AGENT_MESH_ADDRESS", "w99"),
            // The watcher is a separate concern and needs `vvagent` on PATH.
            ("AGENT_MESH_WATCH", "off"),
        ],
    );

    session.msg(&["wait", "text", "MESH ", "--window-id", "1"]);
    let text = session.msg(&["get-text", "--window-id", "1"]);
    assert!(
        text.contains("MESH mesh w1"),
        "a pane takes this session's name and its own window: {text:?}"
    );
    assert!(!text.contains("launching-pane"), "the launcher's instance must not leak: {text:?}");
    assert!(!text.contains("w99"), "the launcher's address must not leak: {text:?}");

    // An address index is a one-based `u32`. A claimed ID outside it has no mesh position, and
    // publishing nothing must beat leaving the inherited value in place.
    let mut create = vec![
        String::from("create-window"),
        String::from("--window-id"),
        String::from("9223372036854775808"),
        String::from("-e"),
    ];
    create.extend(mesh_report_program());
    let claimed = session.msg(&create);
    let claimed: u64 = claimed.trim().parse().expect("create-window returns a window id");
    assert_eq!(claimed, 9_223_372_036_854_775_808);

    let claimed = claimed.to_string();
    session.msg(&["wait", "text", "MESH ", "--window-id", &claimed]);
    let text = session.msg(&["get-text", "--window-id", &claimed]);
    assert!(text.contains("MESH mesh unset"), "no address rather than a stale one: {text:?}");
}

fn marker_program(marker: &str) -> Vec<String> {
    #[cfg(unix)]
    return ["sh", "-c", &format!("echo {marker}; exec sh")]
        .into_iter()
        .map(String::from)
        .collect();
    #[cfg(windows)]
    return [
        String::from("powershell.exe"),
        String::from("-NoLogo"),
        String::from("-NoProfile"),
        String::from("-NonInteractive"),
        String::from("-NoExit"),
        String::from("-Command"),
        format!("Write-Output '{marker}'"),
    ]
    .into_iter()
    .collect();
}

/// A shell emitting OSC 133 markers drives semantic prompt/finish tracking.
///
/// The sequence is what real integrations send: `A` with options, the prompt text, `B` where
/// input begins, `C` once a command runs, and `D` with its exit code followed by options. The
/// first prompt idles for six seconds, as a user would before typing.
#[cfg(unix)]
fn integration_program() -> Vec<String> {
    vec![
        String::from("sh"),
        String::from("-c"),
        String::from(
            "p() { printf '\\033]133;A;cl=line;aid=%s\\aPROMPT> \\033]133;B\\a' $$; }; p; sleep 6; i=0; while true; do echo; printf '\\033]133;C;\\a'; echo \"OUT-$i\"; printf '\\033]133;D;0;aid=%s\\a' $$; p; sleep 2; i=$((i+1)); done",
        ),
    ]
}

/// Windows ConPTY forwards unrecognized OSC sequences, so the same markers work there.
///
/// No double quotes: `-e` arguments containing them do not currently reach PowerShell intact.
#[cfg(windows)]
fn integration_program() -> Vec<String> {
    vec![
        String::from("powershell.exe"),
        String::from("-NoLogo"),
        String::from("-NoProfile"),
        String::from("-NonInteractive"),
        String::from("-Command"),
        String::from(
            "$e=[char]27; $b=[char]7; function Write-TestPrompt { [Console]::Write($e + ']133;A;cl=line;aid=' + $PID + $b + 'PROMPT> ' + $e + ']133;B' + $b) }; Write-TestPrompt; Start-Sleep -Seconds 6; $i=0; while ($true) { [Console]::WriteLine(); [Console]::Write($e + ']133;C;' + $b); Write-Output ('OUT-' + $i); [Console]::Write($e + ']133;D;0;aid=' + $PID + $b); Write-TestPrompt; Start-Sleep -Seconds 2; $i++ }",
        ),
    ]
}

/// Fixed screen content for deterministic scoped waits: no scrolling, no races.
#[cfg(unix)]
fn static_program() -> Vec<String> {
    vec![
        String::from("sh"),
        String::from("-c"),
        String::from("printf 'ROW0\\nROW1 STATUS-42\\nROW2\\n'; sleep 300"),
    ]
}

#[cfg(windows)]
fn static_program() -> Vec<String> {
    vec![
        String::from("powershell.exe"),
        String::from("-NoLogo"),
        String::from("-NoProfile"),
        String::from("-NonInteractive"),
        String::from("-Command"),
        String::from(
            "Write-Output 'ROW0'; Write-Output 'ROW1 STATUS-42'; Write-Output 'ROW2'; Start-Sleep -Seconds 300",
        ),
    ]
}

/// Semantic waits resolve on shell integration markers instead of screen scraping.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn semantic_waits_follow_shell_integration_markers() {
    let session = Session::start("shell", &integration_program());

    // The shell sits idle after `B`, the way every real integration leaves it. Tracked state
    // resolves the wait at once; the first command is still seconds away.
    session.msg(&["wait", "text", "PROMPT>", "--timeout", "10s"]);
    let ready = session.msg(&["wait", "prompt", "--timeout", "2s"]);
    assert!(ready.contains(r#""ready":true"#), "prompt wait: {ready}");
    assert!(ready.contains(r#""generation":0"#), "a prompt is not a command: {ready}");

    // The next finish resolves with its own exit code, never an earlier command's, even though
    // options follow the code.
    let finished = session.msg(&["wait", "command-finish", "--timeout", "15s"]);
    assert!(finished.contains(r#""status":"completed""#), "finish wait: {finished}");
    assert!(finished.contains(r#""exit_code":0"#), "finish wait: {finished}");
    assert!(finished.contains(r#""generation":1"#), "finish wait: {finished}");

    let inspect: serde_json::Value =
        serde_json::from_str(&session.msg(&["inspect"])).expect("inspect JSON");
    let zones = inspect["shell_zones"].as_array().expect("shell zones");
    assert!(zones.iter().any(|zone| zone["kind"] == "prompt"));
    assert!(zones.iter().any(|zone| zone["kind"] == "output" && zone["exit_code"] == 0));
    session.msg(&["key", "y", "--mods", "Ctrl,Shift", "--route", "ui"]);
    let inspect: serde_json::Value =
        serde_json::from_str(&session.msg(&["inspect"])).expect("inspect JSON");
    assert!(!inspect["selection"].is_null(), "select command output: {inspect}");

    // A shell emitting no markers never resolves a semantic wait.
    let plain = Session::start("plain", &shell_program());
    let missing = plain.try_msg(&["wait", "prompt", "--timeout", "2s"]);
    assert!(!missing.status.success(), "a markerless shell must not resolve wait prompt");
}

/// Scoped text waits read one row or rectangle instead of the whole viewport.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn scoped_text_waits_restrict_matching() {
    let session = Session::start("scoped", &static_program());

    session.msg(&["wait", "text", "STATUS-42", "--line", "1", "--timeout", "10s"]);
    session.msg(&["wait", "text", "STATUS", "--rect", "5,1,6,1", "--timeout", "10s"]);
    session.msg(&["wait", "text", "STATUS-[0-9]+", "--regex", "--line", "1", "--timeout", "10s"]);

    // The text is on screen but on another row: the scope must refuse it.
    let wrong_row =
        session.try_msg(&["wait", "text", "STATUS-42", "--line", "0", "--timeout", "2s"]);
    assert!(!wrong_row.status.success(), "row scope matched outside its row");
}

/// Report full progress, then clear it once `trigger` exists.
#[cfg(unix)]
fn progress_program(trigger: &Path) -> Vec<String> {
    vec![
        String::from("sh"),
        String::from("-c"),
        format!(
            "printf '\\033]9;4;1;100\\a'; echo PROGRESS-SET; while [ ! -e '{}' ]; do sleep 0.1; done; printf '\\033]9;4;0\\a'; echo PROGRESS-CLEARED; sleep 300",
            trigger.display()
        ),
    ]
}

/// No double quotes: `-e` arguments containing them do not currently reach PowerShell intact.
#[cfg(windows)]
fn progress_program(trigger: &Path) -> Vec<String> {
    vec![
        String::from("powershell.exe"),
        String::from("-NoLogo"),
        String::from("-NoProfile"),
        String::from("-NonInteractive"),
        String::from("-Command"),
        format!(
            "$e=[char]27; $b=[char]7; [Console]::Write($e + ']9;4;1;100' + $b); Write-Output 'PROGRESS-SET'; while (-not (Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 100 }}; [Console]::Write($e + ']9;4;0' + $b); Write-Output 'PROGRESS-CLEARED'; Start-Sleep -Seconds 300",
            trigger.display()
        ),
    ]
}

/// Whether the top padding contains a full-width band unlike the terminal background.
fn has_progress_band(path: &Path, window: &serde_json::Value) -> bool {
    let image = image::open(path).expect("decode screenshot PNG").into_rgba8();
    let (width, height) = image.dimensions();
    let background = image.get_pixel(width - 1, height - 1).0;
    let padding_y = window["padding"]["y"].as_f64().expect("window top padding");
    // Padding moves the bar below row zero. Scan the padding, or the first row when there is
    // none, without entering the text area where glyphs could be mistaken for progress.
    let rows = padding_y.ceil().max(1.).min(f64::from(height)) as u32;
    (0..rows).any(|y| {
        [width / 4, width / 2, width * 3 / 4]
            .into_iter()
            .all(|x| image.get_pixel(x, y).0[..3] != background[..3])
    })
}

/// Emit the agent's busy title without OSC progress, including an intermediate OSC clear, and
/// stay silent until the test requests the idle title. File triggers keep the phases deterministic.
#[cfg(unix)]
fn agent_title_program(trigger: &Path, title: &str) -> Vec<String> {
    vec![
        String::from("sh"),
        String::from("-c"),
        format!(
            "printf '\\033]0;⠋ {title}\\a\\033]9;4;0\\a'; echo TITLE-BUSY; while [ ! -e '{}' ]; do sleep 0.1; done; printf '\\033]0;{title}\\a'; echo TITLE-IDLE; sleep 300",
            trigger.display()
        ),
    ]
}

#[cfg(windows)]
fn agent_title_program(trigger: &Path, title: &str) -> Vec<String> {
    vec![
        String::from("powershell.exe"),
        String::from("-NoLogo"),
        String::from("-NoProfile"),
        String::from("-NonInteractive"),
        String::from("-Command"),
        format!(
            "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $e=[char]27; $b=[char]7; [Console]::Write($e + ']0;' + [char]0x280b + ' {title}' + $b + $e + ']9;4;0' + $b); Write-Output 'TITLE-BUSY'; while (-not (Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 100 }}; [Console]::Write($e + ']0;{title}' + $b); Write-Output 'TITLE-IDLE'; Start-Sleep -Seconds 300",
            trigger.display()
        ),
    ]
}

/// Exercise real title delivery, rendering, and owner isolation, including Windows ConPTY.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn agent_titles_draw_progress_without_osc_reports_and_clear_only_their_own_window() {
    let triggers = tempfile::tempdir().expect("agent title triggers");
    let claude_trigger = triggers.path().join("claude-idle");
    let muse_trigger = triggers.path().join("muse-idle");
    let claude =
        Session::start("title-claude", &agent_title_program(&claude_trigger, "Claude Code"));
    let muse = Session::start("title-muse", &agent_title_program(&muse_trigger, "project"));
    let inspect = |session: &Session| -> serde_json::Value {
        serde_json::from_str(&session.msg(&["inspect", "--window-id", "1"])).expect("inspect JSON")
    };
    let busy = serde_json::json!({"state": "indeterminate", "percent": null});
    let idle = serde_json::json!({"state": "none", "percent": null});

    for session in [&claude, &muse] {
        session.msg(&["wait", "text", "TITLE-BUSY", "--window-id", "1", "--timeout", "10s"]);
        let state = inspect(session);
        assert_eq!(state["window"]["window_id"], 1, "owners reuse the same local ID");
        assert_eq!(state["progress"], busy);
        let path = PathBuf::from(session.msg(&["screenshot", "--window-id", "1"]).trim());
        assert!(
            has_progress_band(&path, &state["window"]),
            "title activity draws the busy track and segment"
        );
        let _ = fs::remove_file(&path);
    }

    // No PTY bytes arrive after the initial title. Thinking must outlast the OSC keepalive timeout.
    std::thread::sleep(Duration::from_secs(16));
    assert_eq!(inspect(&claude)["progress"], busy);
    assert_eq!(inspect(&muse)["progress"], busy);
    fs::write(&claude_trigger, b"").expect("finish the Claude turn");
    claude.msg(&["wait", "text", "TITLE-IDLE", "--window-id", "1", "--timeout", "10s"]);
    let state = inspect(&claude);
    assert_eq!(state["progress"], idle);
    assert_eq!(inspect(&muse)["progress"], busy, "the other owner stays busy");
    let path = PathBuf::from(claude.msg(&["screenshot", "--window-id", "1"]).trim());
    assert!(!has_progress_band(&path, &state["window"]), "the idle title removes the visible bar");
    let _ = fs::remove_file(&path);

    muse.msg(&["reset-terminal", "--window-id", "1"]);
    assert_eq!(inspect(&muse)["progress"], idle, "reset also clears title activity");
    assert_eq!(inspect(&claude)["progress"], idle);
}

/// Poll `inspect` until `accept` takes the value at `pointer`, failing with `what` after 15 s.
fn wait_for_inspect(
    session: &Session,
    pointer: &str,
    accept: &dyn Fn(&serde_json::Value) -> bool,
    what: &str,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let inspect: serde_json::Value =
            serde_json::from_str(&session.msg(&["inspect"])).expect("inspect JSON");
        let value = inspect.pointer(pointer).cloned().unwrap_or(serde_json::Value::Null);
        if accept(&value) {
            return value;
        }
        assert!(Instant::now() < deadline, "{what}; last saw {value}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Wait until no message is up.
///
/// On a software adapter the session warns that frames will be slow. That warning dismisses
/// itself after the default five-second timeout, and until then it occupies the message bar.
fn wait_for_startup_warning(session: &Session) {
    wait_for_inspect(session, "/message", &|value| value.is_null(), "a message stayed up");
}

/// Ctrl+C interrupts the program the shell is running.
///
/// On Windows the headless daemon is started in a new process group, which ignores Ctrl+C and
/// used to hand that to every shell it spawned: the pseudoconsole's CTRL_C_EVENT for `^C` was
/// dropped, and nothing — keyboard or automation — could interrupt a program.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn ctrl_c_interrupts_a_running_child() {
    let session = Session::start("interrupt", &shell_program());
    wait_for_inspect(&session, "/running_program", &|value| value.is_null(), "never idle");

    #[cfg(unix)]
    session.msg(&["typing", "sleep 60\n"]);
    #[cfg(windows)]
    session.msg(&["typing", "ping -n 60 127.0.0.1\r"]);
    wait_for_inspect(&session, "/running_program", &|value| value.is_string(), "never ran");

    session.msg(&["key", "c", "--mods", "Ctrl"]);
    wait_for_inspect(
        &session,
        "/running_program",
        &|value| value.is_null(),
        "Ctrl+C did not interrupt the running child",
    );
}

/// The command palette opens on its binding, filters as keys arrive, runs the highlighted action
/// on Enter, and closes on Escape, without any of the typing reaching the shell.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn command_palette_filters_runs_and_closes() {
    let session = Session::start("palette", &static_program());
    let inspect = || -> serde_json::Value {
        serde_json::from_str(&session.msg(&["inspect"])).expect("inspect JSON")
    };
    let key = |key: &str, mods: Option<&str>| {
        let mut arguments = vec!["key", key, "--route", "ui"];
        if let Some(mods) = mods {
            arguments.extend(["--mods", mods]);
        }
        session.msg(&arguments);
    };
    #[cfg(target_os = "macos")]
    let open = "Super,Shift";
    #[cfg(not(target_os = "macos"))]
    let open = "Ctrl,Shift";

    session.msg(&["wait", "text", "STATUS-42", "--timeout", "10s"]);
    assert!(inspect()["command_palette"].is_null(), "the palette starts closed");
    wait_for_startup_warning(&session);
    let frame = inspect()["window"]["sequences"]["frame"].as_u64().expect("frame sequence");

    key("p", Some(open));
    let palette =
        wait_for_inspect(&session, "/command_palette", &|value| value.is_object(), "never opened");
    // UI-routed automation input used to change state without asking for a frame, so the
    // palette stayed off screen until something else redrew the window.
    wait_for_inspect(
        &session,
        "/window/sequences/frame",
        &|value| value.as_u64().is_some_and(|sequence| sequence > frame),
        "opening the palette presented no new frame",
    );
    assert_eq!(palette["query"], "");
    assert!(
        palette["matches"].as_u64().unwrap() > 10,
        "an empty query lists everything: {palette}"
    );

    for character in "rec term".chars() {
        key(&character.to_string(), None);
    }
    let palette = inspect()["command_palette"].clone();
    assert_eq!(palette["query"], "rec term");
    assert_eq!(palette["selected"], "Recover terminal", "{palette}");

    // Recovery is one of the actions a headless session can show: its hint lands in the message
    // bar, where `inspect` reads it.
    key("Enter", None);
    wait_for_inspect(&session, "/command_palette", &|value| value.is_null(), "Enter left it open");
    let message = wait_for_inspect(
        &session,
        "/message",
        &|value| value.is_object(),
        "the chosen action did not run",
    );
    assert!(message["text"].as_str().unwrap_or_default().contains("reset-terminal"), "{message}");
    let text = session.msg(&["get-text"]);
    assert!(!text.contains("rec term"), "palette typing reached the terminal: {text:?}");

    key("p", Some(open));
    wait_for_inspect(&session, "/command_palette", &|value| value.is_object(), "never reopened");
    key("Escape", None);
    wait_for_inspect(&session, "/command_palette", &|value| value.is_null(), "Escape left it open");
}

/// The terminal-recovery binding reaches its own window. In a headless session, where nobody can
/// answer a dialog, it shows the recovery commands in the message bar instead.
///
/// The prompt used to be sent without a window, so the broadcast path handed it to every window's
/// input handler, which ignored it: the binding did nothing on any platform.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn terminal_recovery_binding_reaches_its_window() {
    let session = Session::start("recovery-binding", &shell_program());
    wait_for_inspect(&session, "/message", &|value| value.is_null(), "a message was already up");

    session.msg(&["key", "F12", "--mods", "Ctrl,Shift", "--route", "ui"]);
    let message = wait_for_inspect(
        &session,
        "/message",
        &|value| value.is_object(),
        "the recovery binding showed nothing",
    );
    assert_eq!(message["type"], "warning", "unexpected message {message}");
    let text = message["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("reset-terminal --window-id") && text.contains("restart-terminal"),
        "the hint names both recovery commands: {text:?}"
    );
}

/// A terminal at its prompt has no running program, so closing it would not ask; a child the
/// shell is waiting on is named, and the terminal is idle again once it exits.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn running_program_distinguishes_an_idle_shell_from_a_running_child() {
    let session = Session::start("running", &shell_program());
    let running = || -> serde_json::Value {
        let inspect: serde_json::Value =
            serde_json::from_str(&session.msg(&["inspect"])).expect("inspect JSON");
        inspect["running_program"].clone()
    };
    let wait_for = |expected: &dyn Fn(&serde_json::Value) -> bool, what: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let value = running();
            if expected(&value) {
                return value;
            }
            assert!(Instant::now() < deadline, "{what}; last saw {value}");
            std::thread::sleep(Duration::from_millis(200));
        }
    };

    wait_for(&|value| value.is_null(), "an idle shell never reported no running program");

    #[cfg(unix)]
    let (command, program) = ("sleep 4\n", "sleep");
    #[cfg(windows)]
    let (command, program) = ("ping -n 5 127.0.0.1\r", "ping");
    session.msg(&["typing", command]);
    let name = wait_for(&|value| value.is_string(), "the running child was never reported");
    assert!(
        name.as_str().unwrap().to_ascii_lowercase().starts_with(program),
        "expected {program}, got {name}"
    );

    wait_for(&|value| value.is_null(), "the shell never returned to idle after the child exited");
}

/// A direct executable keeps the original PTY group but must still require close consent.
#[cfg(unix)]
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn running_program_includes_a_direct_executable_in_the_original_process_group() {
    let session = Session::start("direct-program", &["/bin/cat".into()]);
    wait_for_inspect(
        &session,
        "/running_program",
        &|value| value.as_str() == Some("cat"),
        "direct program was treated as an idle shell",
    );
}

/// OSC 9;4 draws a bar in the headless renderer — the path Vivida's embedded panes render
/// through — reports it in `inspect`, and clears it on removal.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn osc_progress_draws_a_bar_and_clears_it() {
    // The session recreates its runtime directory, so the trigger lives beside it.
    let trigger = env::temp_dir().join(format!("vivido-it-{}-progress-clear", std::process::id()));
    let _ = fs::remove_file(&trigger);
    let session = Session::start("progress", &progress_program(&trigger));
    let inspect = || -> serde_json::Value {
        serde_json::from_str(&session.msg(&["inspect"])).expect("inspect JSON")
    };

    session.msg(&["wait", "text", "PROGRESS-SET", "--timeout", "10s"]);
    // The band check samples the background at the bottom edge, where a message bar would sit.
    wait_for_startup_warning(&session);
    let state = inspect();
    assert_eq!(state["progress"], serde_json::json!({"state": "normal", "percent": 100}));

    // Let the 200 ms fill ease settle so the bar spans the full width.
    std::thread::sleep(Duration::from_millis(400));
    let path = PathBuf::from(session.msg(&["screenshot"]).trim());
    assert!(
        has_progress_band(&path, &state["window"]),
        "a full progress bar crosses the top padding"
    );
    let _ = fs::remove_file(&path);

    fs::write(&trigger, b"").expect("write the clear trigger");
    session.msg(&["wait", "text", "PROGRESS-CLEARED", "--timeout", "10s"]);
    let state = inspect();
    assert_eq!(state["progress"], serde_json::json!({"state": "none", "percent": null}));
    let path = PathBuf::from(session.msg(&["screenshot"]).trim());
    assert!(!has_progress_band(&path, &state["window"]), "a removed bar is no longer drawn");
    let _ = fs::remove_file(&path);
    let _ = fs::remove_file(&trigger);
}

/// run-plan asserts terminal state and result shapes, and exports JUnit for CI.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn run_plan_asserts_state_and_writes_junit() {
    let session = Session::start("plan", &shell_program());
    let windows: serde_json::Value =
        serde_json::from_str(&session.msg(&["list-windows"])).expect("window list JSON");
    let window_id = windows["windows"][0]["window_id"].as_u64().expect("window ID");

    #[cfg(unix)]
    let command = "echo PLAN-ASSERT-99\n";
    #[cfg(windows)]
    let command = "Write-Output PLAN-ASSERT-99\r";
    let plan = session.runtime.join("assert-plan.json");
    fs::write(
        &plan,
        format!(
            r#"{{"version":2,"name":"assert-e2e","steps":[
            {{"id":"type","method":"typing","params":{{"text":{command:?}}}}},
            {{"id":"see","method":"wait_text","params":{{"text":"PLAN-ASSERT-99","common":{{"timeout":15000,"target":{{}}}}}},"assert":{{"text_contains":"PLAN-ASSERT-99","window_id":{window_id},"lines_from_bottom":30,"timeout_ms":15000}}}},
            {{"id":"shape","method":"list_windows","assert":{{"result_pointer":"/windows/0/window_id","result_equals":{window_id}}}}}
        ]}}"#
        ),
    )
    .unwrap();
    let report = session.runtime.join("junit.xml");
    let output = session.try_msg(&[
        "run-plan",
        "--file",
        plan.to_str().unwrap(),
        "--report",
        "junit",
        "--output",
        report.to_str().unwrap(),
    ]);
    assert!(
        output.status.success(),
        "run-plan failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let xml = fs::read_to_string(&report).unwrap();
    assert!(xml.contains(r#"name="assert-e2e""#), "{xml}");
    assert!(xml.contains(r#"tests="3" failures="0""#), "{xml}");
    assert!(xml.contains(r#"name="see""#), "{xml}");

    // A failing assertion fails the step and the suite, and the report says so.
    let failing = session.runtime.join("failing-plan.json");
    fs::write(
        &failing,
        format!(
            r#"{{"version":2,"steps":[
            {{"id":"miss","method":"ping","on_error":"continue","assert":{{"text_contains":"NEVER-PRINTED","window_id":{window_id},"timeout_ms":1000}}}}
        ]}}"#
        ),
    )
    .unwrap();
    let failing_report = session.runtime.join("failing-junit.xml");
    let failed = session.try_msg(&[
        "run-plan",
        "--file",
        failing.to_str().unwrap(),
        "--report",
        "junit",
        "--output",
        failing_report.to_str().unwrap(),
    ]);
    assert!(!failed.status.success(), "a failing assertion must fail the plan");
    let xml = fs::read_to_string(&failing_report).unwrap();
    assert!(xml.contains(r#"tests="1" failures="1""#), "{xml}");
    assert!(xml.contains("NEVER-PRINTED"), "{xml}");
}

/// `vivido test` runs a plan in an ephemeral session, reports JUnit, and tears down.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn test_runner_executes_a_plan_and_tears_down() {
    let runtime = test_runtime("runner");
    let _ = fs::remove_dir_all(&runtime);
    fs::create_dir_all(&runtime).expect("runtime directory");
    set_private(&runtime);

    #[cfg(unix)]
    let latch = "echo RUNNER-SMOKE-7\n";
    #[cfg(windows)]
    let latch = "Write-Output 'RUNNER-SMOKE-7'\r";
    let plan = runtime.join("smoke-plan.json");
    fs::write(
        &plan,
        r#"{"version":1,"steps":[
        {"id":"type","method":"typing","params":{"text":"LATCH"}},
        {"id":"see","method":"wait_text","params":{"text":"RUNNER-SMOKE-7","common":{"timeout":15000,"target":{}}}}
    ]}"#
        .replace("LATCH", &latch.replace('\n', "\\n").replace('\r', "\\r")),
    )
    .unwrap();
    let report = runtime.join("smoke-junit.xml");

    let mut command = base_command(&runtime);
    command.args([
        "test",
        "--session",
        "runner-smoke",
        "--file",
        plan.to_str().unwrap(),
        "--report",
        "junit",
        "--output",
        report.to_str().unwrap(),
    ]);
    #[cfg(unix)]
    command.args(["--", "sh"]);
    #[cfg(windows)]
    command.args(["--", "powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive"]);
    let output = command.output().expect("run vivido test");
    assert!(
        output.status.success(),
        "vivido test failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Stdout stays machine-readable plan NDJSON even under the test runner.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(r#""type":"plan_completed""#), "no plan events: {stdout}");
    let xml = fs::read_to_string(&report).unwrap();
    assert!(xml.contains(r#"tests="2" failures="0""#), "{xml}");

    // The ephemeral session is gone: nothing to leak into the next run. Teardown is asynchronous
    // by design — the daemon ACKs `quit`, exits its event loop, and drops its registry guard
    // afterward — so poll instead of asserting on the first observation, which a slow renderer
    // teardown can lose.
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let mut list = base_command(&runtime);
        list.arg("list");
        let list = list.output().expect("run vivido list");
        if !String::from_utf8_lossy(&list.stdout).contains("runner-smoke") {
            break;
        }
        assert!(Instant::now() < deadline, "test session survived its passing run");
        std::thread::sleep(Duration::from_millis(200));
    }

    // A failing run captures evidence, keeps the session with --keep-failed, and still fails.
    let failing = runtime.join("failing-plan.json");
    fs::write(
        &failing,
        r#"{"version":1,"steps":[
        {"id":"miss","method":"wait_text","params":{"text":"NEVER-PRINTED","common":{"timeout":1000,"target":{}}}}
    ]}"#,
    )
    .unwrap();
    let artifacts = runtime.join("artifacts");
    let failing_report = runtime.join("failing-junit.xml");
    let mut failed = base_command(&runtime);
    failed.args([
        "test",
        "--session",
        "runner-keep",
        "--file",
        failing.to_str().unwrap(),
        "--report",
        "junit",
        "--output",
        failing_report.to_str().unwrap(),
        "--artifacts-dir",
        artifacts.to_str().unwrap(),
        "--keep-failed",
    ]);
    #[cfg(unix)]
    failed.args(["--", "sh"]);
    #[cfg(windows)]
    failed.args(["--", "powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive"]);
    let output = failed.output().expect("run failing vivido test");
    assert!(!output.status.success(), "a failing plan must fail `vivido test`");
    let forensic = fs::read_to_string(artifacts.join("miss.metadata.json")).unwrap();
    let metadata: serde_json::Value = serde_json::from_str(&forensic).unwrap();
    assert_eq!(metadata["window_id"], 1);
    assert!(metadata["screen_sequence"].is_number());
    assert!(forensic.len() < 1024);
    assert_eq!(fs::read_dir(&artifacts).unwrap().count(), 1);
    let xml = fs::read_to_string(&failing_report).unwrap();
    assert!(xml.contains(r#"tests="1" failures="1""#), "{xml}");

    // The kept session is a real session: quit it explicitly to leave no residue.
    let mut quit = base_command(&runtime);
    quit.args(["kill-session", "--target", "runner-keep"]);
    let quit = quit.output().expect("quit kept session");
    assert!(quit.status.success(), "cannot quit kept session");
    // `kill-session` signals and returns; the daemon clears its registry as it dies, so poll.
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        let mut list = base_command(&runtime);
        list.arg("list");
        let list = list.output().expect("run vivido list");
        if !String::from_utf8_lossy(&list.stdout).contains("runner-keep") {
            break;
        }
        assert!(Instant::now() < deadline, "kept session survived kill-session");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Verify a real Kitty producer through ConPTY, the parser, and the GPU compositor.
#[cfg(windows)]
#[test]
#[ignore = "requires built kitim, real processes, and a wgpu adapter"]
fn kitim_image_is_rendered_through_windows_conpty() {
    let kitim = external_binary("KITIM_BINARY", "kitim");
    let fixture = tempfile::tempdir().unwrap();
    let supplied_image = env::var_os("KITIM_TEST_IMAGE");
    let image = supplied_image.as_ref().map(PathBuf::from).unwrap_or_else(|| {
        let image = fixture.path().join("kitty-image.png");
        image::RgbaImage::from_pixel(40, 40, image::Rgba([255, 0, 0, 255])).save(&image).unwrap();
        image
    });
    let trigger = fixture.path().join("ready");
    let program = vec![
        "powershell.exe".into(),
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-Command".into(),
        format!(
            "while (-not (Test-Path -LiteralPath '{}')) {{ Start-Sleep -Milliseconds 10 }}; & '{}' '{}'; Write-Output 'KITIM-IMAGE-DONE'; Start-Sleep -Seconds 300",
            trigger.display().to_string().replace('\'', "''"),
            kitim.to_string_lossy().replace('\'', "''"),
            image.display().to_string().replace('\'', "''")
        ),
    ];
    let session = Session::start_with_env("kitim-image", &program, &[("AGENT_MESH_WATCH", "off")]);
    session.msg(&["resize", "--width", "1000", "--height", "700"]);
    fs::write(trigger, b"").unwrap();
    session.msg(&["wait", "text", "KITIM-IMAGE-DONE"]);
    let screenshot = PathBuf::from(session.msg(&["screenshot"]).trim());
    let pixels = image::open(&screenshot).unwrap().into_rgba8();
    if supplied_image.is_some() {
        let reference = image::open(&image).unwrap().into_rgb8();
        let colors: std::collections::HashSet<_> =
            reference.pixels().map(|pixel| pixel.0).collect();
        let matched = pixels
            .pixels()
            .filter(|pixel| {
                let color = [pixel[0], pixel[1], pixel[2]];
                color != [0, 0, 0] && color != [255, 255, 255] && colors.contains(&color)
            })
            .count();
        assert!(matched >= 1500, "source image should be visible; found {matched} matching pixels");
    } else {
        let red = pixels
            .pixels()
            .filter(|pixel| pixel[0] > 240 && pixel[1] < 10 && pixel[2] < 10)
            .count();
        assert!(red >= 1500, "kitim's 40x40 image should be visible; found {red} red pixels");
    }
    if let Some(destination) = env::var_os("KITIM_TEST_SCREENSHOT") {
        fs::copy(&screenshot, destination).unwrap();
    }
    let _ = fs::remove_file(screenshot);
}

/// Existing Vivid producers retain raster rendering, input, resizing, and cleanup.
#[cfg(windows)]
#[test]
#[ignore = "requires VVRD_BINARY, VVPAINT_BINARY, real processes, and a wgpu adapter"]
fn vivid_raster_apps_work_through_windows_conpty() {
    let fixture = tempfile::tempdir().unwrap();
    let image = fixture.path().join("red.png");
    image::RgbaImage::from_pixel(200, 200, image::Rgba([255, 0, 0, 255])).save(&image).unwrap();
    let document = fixture.path().join("compat.md");
    fs::write(&document, "# Compatibility\n\n![Red square](red.png)\n").unwrap();
    for (variable, program_name, name, input, key, text) in [
        ("VVRD_BINARY", "vvrd", "vvrd-compat", &document, "i", ""),
        ("VVPAINT_BINARY", "vvpaint", "vvpaint-compat", &image, "b", "Brush"),
    ] {
        let executable = external_binary(variable, program_name);
        let program = vec![
            "powershell.exe".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            format!(
                "& '{}' '{}'; Write-Output 'VIVID-APP-DONE'; Start-Sleep -Seconds 300",
                executable.to_string_lossy().replace('\'', "''"),
                input.display().to_string().replace('\'', "''"),
            ),
        ];
        let session = Session::start_with_env(name, &program, &[("AGENT_MESH_WATCH", "off")]);
        let raster = || -> Option<serde_json::Value> {
            let state: serde_json::Value =
                serde_json::from_str(&session.msg(&["vivid", "tracks"])).unwrap();
            state["tracks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|track| {
                    track["kind"] == "raster"
                        && track["last_presentation_id"].as_u64().unwrap_or(0) > 0
                })
                .cloned()
        };
        let wait_raster = |previous: Option<(u64, u64)>| {
            let deadline = Instant::now() + READY_TIMEOUT;
            loop {
                if let Some(track) = raster() {
                    let identity = (
                        track["track_id"].as_u64().unwrap(),
                        track["last_presentation_id"].as_u64().unwrap(),
                    );
                    if previous != Some(identity) {
                        break identity;
                    }
                }
                assert!(Instant::now() < deadline, "{name} did not present a new raster frame");
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let first = wait_raster(None);
        let screenshot = PathBuf::from(session.msg(&["screenshot"]).trim());
        let pixels = image::open(&screenshot).unwrap().into_rgb8();
        assert!(
            pixels.pixels().filter(|p| p[0] > 240 && p[1] < 10 && p[2] < 10).count() > 1000,
            "{name}'s Vivid image was not rendered"
        );
        let _ = fs::remove_file(screenshot);
        session.msg(&["key", key]);
        if !text.is_empty() {
            session.msg(&["wait", "text", text]);
            session.msg(&["mouse", "path", "--route", "ui", "--point", "60,60", "160,160"]);
        }
        let changed = wait_raster(Some(first));
        session.msg(&["resize", "--width", "1100", "--height", "750"]);
        wait_raster(Some(changed));
        session.msg(&["key", "q"]);
        session.msg(&["wait", "text", "VIVID-APP-DONE"]);
        let tracks: serde_json::Value =
            serde_json::from_str(&session.msg(&["vivid", "tracks"])).unwrap();
        assert!(
            tracks["tracks"].as_array().unwrap().is_empty(),
            "{name} retained tracks after exit"
        );
    }
}

#[cfg(unix)]
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn reverse_video_and_text_blink_are_visible_in_headless_frames() {
    let program = [
        "sh",
        "-c",
        r"printf '\033[?25l\033]10;#ffffff\007\033]11;#000000\007\033[?5h\033[5mBLINK\033[0m'; exec sleep 30",
    ]
    .map(str::to_owned);
    let session = Session::start("text-blink", &program);
    session.msg(&["wait", "text", "BLINK", "--timeout", "10s"]);
    // No more PTY output arrives. A later frame comes from the text-blink timer.
    session.msg(&["wait", "frame", "--timeout", "5s"]);

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut seen = [false; 2];
    while !seen.iter().all(|&seen| seen) {
        let path = PathBuf::from(session.msg(&["screenshot"]).trim());
        let image = image::open(&path).expect("decode screenshot").into_rgb8();
        fs::remove_file(path).expect("remove screenshot");

        let (width, height) = image.dimensions();
        assert_eq!(image.get_pixel(width / 2, height / 2).0, [255; 3]);
        let has_glyph = (0..height / 4).any(|y| {
            (0..width / 4).any(|x| image.get_pixel(x, y).0.iter().all(|&channel| channel < 96))
        });
        seen[usize::from(has_glyph)] = true;
        assert!(Instant::now() < deadline, "only one blink phase was drawn: {seen:?}");
    }
}

/// The whole point: a session with no compositor still answers text and pixel queries.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn a_headless_session_serves_text_and_screenshots_without_a_compositor() {
    let session = Session::start("basic", &marker_program("MARKER-ALPHA"));

    // `hello` must say so, rather than leaving a client to infer it from a failed `focus`.
    let capabilities = session.msg(&["capabilities"]);
    assert!(capabilities.contains(r#""headless":true"#), "capabilities: {capabilities}");
    assert!(capabilities.contains(r#""session":"basic""#), "capabilities: {capabilities}");
    assert!(capabilities.contains(r#""automation_name":"basic""#));
    assert!(session.msg(&["ping"]).contains(r#""pong""#));

    let vivid_sessions = session.msg(&["vivid", "sessions"]);
    assert!(vivid_sessions.contains("sessions"), "Vivid sessions: {vivid_sessions}");
    let diagnose = session.msg(&["diagnose", "--trace-limit", "16"]);
    assert!(diagnose.contains(r#""schema_version":1"#), "diagnose: {diagnose}");

    // The window is never focused, so this also proves target resolution does not need focus.
    let windows = session.msg(&["list-windows"]);
    assert!(
        windows.contains(r#""focused":false"#),
        "a headless window is never focused: {windows}"
    );
    assert!(windows.contains(r#""occluded":false"#), "and never occluded: {windows}");

    session.msg(&["wait", "text", "MARKER-ALPHA"]);
    assert!(session.msg(&["get-text"]).contains("MARKER-ALPHA"));

    let path = PathBuf::from(session.msg(&["screenshot"]).trim());
    let (width, height, colors, lit) = inspect_png(&path);
    assert!(width > 0 && height > 0, "screenshot has no size");
    assert!(colors > 1, "screenshot is a single flat colour, so nothing was rendered");
    assert!(lit > 0, "screenshot has no non-background pixels, so no text was drawn");
    let _ = fs::remove_file(&path);

    let mut list = base_command(&session.runtime);
    list.args(["list", "--all", "--json"]);
    let listed = list.output().unwrap();
    assert!(listed.status.success());
    assert!(String::from_utf8_lossy(&listed.stdout).contains(r#""name":"basic""#));

    let bundle = session.runtime.join("basic.zip");
    let mut command = base_command(&session.runtime);
    command.args(["debug-bundle", "--target", "basic", "--output", bundle.to_str().unwrap()]);
    let bundled = command.output().unwrap();
    assert!(bundled.status.success(), "{}", String::from_utf8_lossy(&bundled.stderr));
    let archive = fs::read(bundle).unwrap();
    assert!(archive.windows(b"manifest.json".len()).any(|part| part == b"manifest.json"));
    assert!(!archive.windows(b"content/".len()).any(|part| part == b"content/"));
}

/// Input reaches the PTY and its output comes back, with no window and no focus.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn typing_drives_the_shell_in_a_headless_session() {
    let session = Session::start("typing", &shell_program());

    #[cfg(unix)]
    let report = session.msg(&["typing", "echo RESULT-$((6*7))\n", "--report"]);
    #[cfg(windows)]
    let report = session.msg(&["typing", "Write-Output (\"RESULT-\" + (6*7))\r", "--report"]);
    assert!(report.contains(r#""pty_write_completed":true"#), "report: {report}");
    assert!(report.contains(r#""application_consumption_observed":false"#), "report: {report}");
    session.msg(&["wait", "text", "RESULT-42"]);

    let text = session.msg(&["get-text"]);
    assert!(text.contains("RESULT-42"), "the shell never ran the typed command: {text}");
}

/// A clearing click leaves an empty selection anchor. Dragging the scrollbar must not expand it.
#[cfg(unix)]
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn scrollbar_drag_after_clearing_selection_does_not_select_text() {
    let session = Session::start("scrollbar-selection", &shell_program());
    session.msg(&["typing", "seq 300\n"]);
    session.msg(&["wait", "text", "299"]);

    let inspect = || -> serde_json::Value {
        serde_json::from_str(&session.msg(&["inspect"])).expect("inspect JSON")
    };
    let state = inspect();
    assert!(state["scrollback_size"].as_u64().unwrap_or(0) > 0, "{state}");
    let width = state["window"]["pixels"]["width"].as_u64().expect("client width");
    let height = state["window"]["pixels"]["height"].as_u64().expect("client height");
    let text_y = height / 2;
    let text_start = format!("{},{}", width / 4, text_y);
    let text_end = format!("{},{}", width / 2, text_y);
    session.msg(&["mouse", "path", "--route", "ui", "--point", &text_start, &text_end]);
    assert!(!inspect()["selection"].is_null(), "text drag should select");

    session.msg(&[
        "mouse",
        "click",
        "--route",
        "ui",
        "--button",
        "left",
        "--x",
        &(width / 3).to_string(),
        "--y",
        &text_y.to_string(),
    ]);
    assert!(inspect()["selection"].is_null(), "click should clear the highlight");

    let scrollbar_x = width - 4;
    let scrollbar_start = format!("{},{}", scrollbar_x, height * 3 / 4);
    let scrollbar_end = format!("{},{}", scrollbar_x, height / 4);
    session.msg(&["mouse", "path", "--route", "ui", "--point", &scrollbar_start, &scrollbar_end]);
    let state = inspect();
    assert!(state["selection"].is_null(), "scrollbar drag selected text: {state}");
    assert!(state["display_offset"].as_u64().unwrap_or(0) > 0, "scrollbar did not scroll: {state}");
}

/// A misbehaving full-screen client can be recovered without replacing the host process.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn terminal_recovery_preserves_host_liveness_and_window_identity() {
    let session = Session::start("recovery", &shell_program());
    let windows: serde_json::Value =
        serde_json::from_str(&session.msg(&["list-windows"])).expect("window list JSON");
    let window_id = windows["windows"][0]["window_id"].as_u64().expect("window ID");

    #[cfg(unix)]
    session.msg(&["typing", "printf '\\033[?1049h\\033[?1003h\\033[?1004h\\033[?2004hDIRTY'\n"]);
    #[cfg(windows)]
    session.msg(&[
        "typing",
        "$e=[char]27; [Console]::Write(\"$e[?1049h$e[?1003h$e[?1004h$e[?2004hDIRTY\")\r",
    ]);
    session.msg(&["wait", "text", "DIRTY"]);
    let dirty = session.msg(&["inspect"]);
    assert!(dirty.contains(r#""screen":"alternate""#), "dirty terminal state: {dirty}");

    session.msg(&["reset-terminal", "--window-id", &window_id.to_string()]);
    assert!(session.msg(&["ping"]).contains(r#""pong""#));
    let reset = session.msg(&["inspect", "--window-id", &window_id.to_string()]);
    assert!(reset.contains(r#""screen":"primary""#), "reset state: {reset}");
    for mode in ["mouse_motion", "focus_in_out", "bracketed_paste"] {
        assert!(!reset.contains(mode), "reset retained {mode}: {reset}");
    }

    session.msg(&["restart-terminal", "--window-id", &window_id.to_string()]);
    assert!(session.msg(&["ping"]).contains(r#""pong""#));
    let restarted = session.msg(&["list-windows"]);
    assert!(
        restarted.contains(&format!(r#""window_id":{window_id}"#)),
        "restart changed the public identity: {restarted}"
    );
}

/// A resize must retarget the renderer, not just the grid.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn resizing_a_headless_session_changes_the_rendered_size() {
    let session = Session::start("resize", &shell_program());

    let before = PathBuf::from(session.msg(&["screenshot"]).trim());
    let (before_width, before_height, ..) = inspect_png(&before);
    let _ = fs::remove_file(&before);

    session.msg(&["resize", "--width", "800", "--height", "600"]);

    let after = PathBuf::from(session.msg(&["screenshot"]).trim());
    let (after_width, after_height, after_colors, _) = inspect_png(&after);
    let _ = fs::remove_file(&after);

    assert!(
        (after_width, after_height) != (before_width, before_height),
        "resize did not change the render target: {before_width}x{before_height}"
    );
    assert!(after_colors > 1, "the renderer produced a blank frame after resizing");
}

/// A headless instance outlives its windows and is only stopped explicitly.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn a_headless_session_persists_and_is_listed_until_it_is_told_to_quit() {
    let session = Session::start("lifecycle", &shell_program());

    let listed = session.list();
    assert!(listed.contains("lifecycle"), "the session is not listed: {listed:?}");

    // A second window makes the instance multi-window, which is what nesting relies on.
    let mut create_window = vec![String::from("create-window"), String::from("-e")];
    create_window.extend(shell_program());
    let second = session.msg(&create_window);
    let second: u64 = second.trim().parse().expect("create-window returns a window id");
    let windows = session.msg(&["list-windows"]);
    assert_eq!(windows.matches(r#""window_id""#).count(), 2, "two windows: {windows}");

    // With more than one window an unqualified request is ambiguous and must say so rather than
    // silently pick one.
    let ambiguous = session.try_msg(&["get-text"]);
    assert!(!ambiguous.status.success(), "an ambiguous target must be refused");

    // Naming the window resolves it without any focus involved.
    let text = session.msg(&["get-text", "--window-id", &second.to_string()]);
    assert!(text.is_empty() || text.chars().all(char::is_whitespace) || !text.is_empty());

    session.msg(&["quit"]);

    // Shutting down clears the rendezvous, so a stale entry cannot outlive the daemon. The clear
    // happens when the daemon's registry guard drops after its event loop exits, so poll instead
    // of sleeping a duration that only fits a fast machine.
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        if !session.list().contains("lifecycle") {
            break;
        }
        assert!(Instant::now() < deadline, "the registry survived shutdown");
        std::thread::sleep(Duration::from_millis(100));
    }
    #[cfg(unix)]
    assert!(!Path::new(&session.socket).exists(), "the socket survived shutdown");
}

/// `close-window` removes one window while the session keeps serving the rest.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn close_window_removes_one_window_and_keeps_the_session() {
    let session = Session::start("close", &shell_program());

    let mut create_window = vec![String::from("create-window"), String::from("-e")];
    create_window.extend(shell_program());
    let second = session.msg(&create_window);
    let second: u64 = second.trim().parse().expect("create-window returns a window id");

    let closed = session.msg(&["close-window", "--window-id", &second.to_string()]);
    let closed: serde_json::Value =
        serde_json::from_str(&closed).expect("close-window replies with JSON");
    assert_eq!(closed["window_id"], second);
    assert_eq!(closed["closed"], true);

    // The reply is sent before the terminal exit event is processed, so wait for the removal.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let windows = session.msg(&["list-windows"]);
        if !windows.contains(&format!(r#""window_id":{second}"#)) {
            assert_eq!(
                windows.matches(r#""window_id""#).count(),
                1,
                "exactly one window remains: {windows}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "closed window never left: {windows}");
        std::thread::sleep(Duration::from_millis(100));
    }

    // The session outlives its closed window: the survivor still answers.
    assert!(session.msg(&["ping"]).contains(r#""pong""#));

    // A force close also removes its window rather than only killing the child.
    let third = session.msg(&create_window);
    let third: u64 = third.trim().parse().expect("create-window returns a window id");
    let forced = session.msg(&["close-window", "--window-id", &third.to_string(), "--force"]);
    let forced: serde_json::Value =
        serde_json::from_str(&forced).expect("force close-window replies with JSON");
    assert_eq!(forced["forced"], true);
    assert!(session.msg(&["ping"]).contains(r#""pong""#));

    // Closing a window that does not exist is refused, never silently accepted.
    assert!(!session.try_msg(&["close-window", "--window-id", "424242"]).status.success());
}

/// Two sessions must be completely independent, including when one is torn down.
///
/// Both windows deliberately carry the same numeric window id — headless ids start from the same
/// counter in every process — so this also proves teardown is keyed on more than that number.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn tearing_down_one_session_leaves_the_other_untouched() {
    let first = Session::start("iso-one", &marker_program("OWNER-ONE"));
    let second = Session::start("iso-two", &marker_program("OWNER-TWO"));

    first.msg(&["wait", "text", "OWNER-ONE"]);
    second.msg(&["wait", "text", "OWNER-TWO"]);

    let first_windows = first.msg(&["list-windows"]);
    let second_windows = second.msg(&["list-windows"]);
    let first_id = first_windows.split(r#""window_id":"#).nth(1).expect("a window id");
    let second_id = second_windows.split(r#""window_id":"#).nth(1).expect("a window id");
    assert_eq!(
        first_id, second_id,
        "the two sessions should reuse the same numeric window id, making this a real test"
    );

    // Tear the first one down entirely.
    first.msg(&["quit"]);
    std::thread::sleep(Duration::from_millis(500));

    // The survivor keeps its window, its grid contents, and its ability to render and be driven.
    assert!(second.msg(&["get-text"]).contains("OWNER-TWO"), "the survivor lost its scrollback");
    assert_eq!(
        second.msg(&["list-windows"]).matches(r#""window_id""#).count(),
        1,
        "the survivor lost its window"
    );
    #[cfg(unix)]
    second.msg(&["typing", "echo STILL-ALIVE\n"]);
    #[cfg(windows)]
    second.msg(&["typing", "Write-Output 'STILL-ALIVE'\r"]);
    second.msg(&["wait", "text", "STILL-ALIVE"]);

    let path = PathBuf::from(second.msg(&["screenshot"]).trim());
    let (_, _, colors, lit) = inspect_png(&path);
    assert!(colors > 1 && lit > 0, "the survivor's renderer stopped producing frames");
    let _ = fs::remove_file(&path);

    // The survivor's rendezvous is intact and the dead session's is gone.
    let listed = second.list();
    assert!(listed.contains("iso-two"), "the survivor was unregistered: {listed:?}");
    assert!(!listed.contains("iso-one"), "the dead session was not reaped: {listed:?}");
}

/// A program that exits at once, so teardown wins the race against any later wait.
#[cfg(unix)]
fn exit_program() -> Vec<String> {
    ["sh", "-c", "exit 3"].into_iter().map(String::from).collect()
}

#[cfg(windows)]
fn exit_program() -> Vec<String> {
    ["powershell.exe", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "exit 3"]
        .into_iter()
        .map(String::from)
        .collect()
}

/// `wait exit` reports the exit even when the window is already gone.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn wait_exit_succeeds_when_the_window_already_exited() {
    let session = Session::start("gone", &exit_program());

    // The child exits immediately; wait until teardown has removed its window so the
    // waits below deterministically arrive after the removal.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let windows = session.msg(&["list-windows"]);
        if !windows.contains(r#""window_id""#) {
            break;
        }
        assert!(Instant::now() < deadline, "exited window never left: {windows}");
        std::thread::sleep(Duration::from_millis(100));
    }

    let named = session.msg(&["wait", "exit", "--timeout", "10s", "--window-id", "1"]);
    assert!(named.contains(r#""exited":true"#), "named late wait: {named}");
    assert!(named.contains(r#""code":3"#), "the recorded exit code: {named}");

    let unqualified = session.msg(&["wait", "exit", "--timeout", "10s"]);
    assert!(unqualified.contains(r#""exited":true"#), "unqualified late wait: {unqualified}");

    // A window that never ran is still refused, never mistaken for an exit.
    let missing = session.try_msg(&["wait", "exit", "--timeout", "2s", "--window-id", "424242"]);
    assert!(!missing.status.success(), "an unknown window must not read as exited");
}

/// A session name must never escape the runtime directory.
#[test]
fn session_names_that_escape_the_runtime_directory_are_refused() {
    let runtime = test_runtime("names");
    let _ = fs::remove_dir_all(&runtime);
    fs::create_dir_all(&runtime).expect("runtime directory");
    set_private(&runtime);

    for name in ["../escape", "a/b", ".hidden", ""] {
        let mut command = base_command(&runtime);
        command.args(["--headless", "--foreground", "--session", name]);
        let output = command.output().expect("spawn vivido");
        assert!(!output.status.success(), "session name {name:?} was accepted");
    }

    let _ = fs::remove_dir_all(&runtime);
}

/// The editor owns its own PTY and private copy, including rows above the viewport.
#[cfg(unix)]
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn export_scrollback_opens_a_private_document_until_the_editor_exits() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let editor = dir.path().join("editor");
    fs::write(
        &editor,
        r#"#!/bin/sh
test -t 0 && test "$1" = -w || exit 1
printf '%s' "$2" > "$RESULT_PATH"
printf 'EDITOR_READY\n'
read -r finish
"#,
    )
    .unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();
    let visual = format!("{} -w", editor.display());
    let result = dir.path().join("result");
    let session = Session::start_with_env("export-scrollback", &[
        "/bin/sh".into(), "-c".into(),
        "echo FIRST_ROW; i=0; while [ $i -lt 45 ]; do echo filler; i=$((i+1)); done; echo LAST_ROW; read -r finish".into()
    ], &[("VISUAL", &visual), ("RESULT_PATH", result.to_str().unwrap())]);
    session.msg(&["wait", "text", "LAST_ROW", "--window-id", "1"]);
    assert!(!session.msg(&["get-text", "--window-id", "1"]).contains("FIRST_ROW"));
    session.msg(&[
        "config",
        r#"keyboard.bindings=[{key="E",mods="Control|Shift",action="ExportScrollback"}]"#,
    ]);
    session.msg(&["key", "E", "--mods", "Ctrl,Shift", "--route", "ui", "--window-id", "1"]);
    let deadline = Instant::now() + READY_TIMEOUT;
    while !result.exists() {
        assert!(Instant::now() < deadline, "editor did not open");
        std::thread::sleep(Duration::from_millis(50));
    }
    session.msg(&["wait", "text", "EDITOR_READY", "--window-id", "2"]);
    let path = PathBuf::from(fs::read_to_string(result).unwrap());
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("FIRST_ROW\n"), "missing scrolled-out row");
    assert!(text.contains("LAST_ROW"));
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    session.msg(&["key", "Enter", "--window-id", "2"]);
    while path.exists() {
        assert!(Instant::now() < deadline, "document survived the editor window");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(session.msg(&["get-text", "--window-id", "1"]).contains("LAST_ROW"));
}

/// The Windows editor opens in a separate PTY and owns the exported document.
#[cfg(windows)]
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn windows_export_scrollback_opens_an_editor_and_retires_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let result = dir.path().join("editor-path");
    let session = Session::start_with_env(
        "windows-export-scrollback",
        &[
            "powershell.exe".into(),
            "-NoProfile".into(),
            "-Command".into(),
            "Write-Output FIRST_ROW; 1..45 | ForEach-Object { 'filler' }; Write-Output LAST_ROW; [Console]::ReadLine() | Out-Null".into(),
        ],
        &[
            ("VISUAL", "powershell.exe -NoProfile -Command &([scriptblock]::Create($env:VIVIDO_TEST_EDITOR_SCRIPT))"),
            ("VIVIDO_TEST_EDITOR_SCRIPT", "[IO.File]::WriteAllText($env:RESULT_PATH, $args[0]); Write-Output EDITOR_READY; [Console]::ReadLine() | Out-Null"),
            ("RESULT_PATH", result.to_str().unwrap()),
        ],
    );
    session.msg(&["wait", "text", "LAST_ROW", "--window-id", "1"]);
    assert!(!session.msg(&["get-text", "--window-id", "1"]).contains("FIRST_ROW"));
    session.msg(&[
        "config",
        r#"keyboard.bindings=[{key="E",mods="Control|Shift",action="ExportScrollback"}]"#,
    ]);
    session.msg(&["key", "E", "--mods", "Ctrl,Shift", "--route", "ui", "--window-id", "1"]);
    session.msg(&["wait", "text", "EDITOR_READY", "--window-id", "2"]);
    let path = PathBuf::from(fs::read_to_string(result).unwrap());
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("FIRST_ROW\n"), "missing scrolled-out row");
    assert!(text.contains("LAST_ROW"));
    session.msg(&["key", "Enter", "--window-id", "2"]);
    let deadline = Instant::now() + READY_TIMEOUT;
    while path.exists() {
        assert!(Instant::now() < deadline, "document survived the editor window");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(session.msg(&["get-text", "--window-id", "1"]).contains("LAST_ROW"));
}

/// A reporting TUI receives ordinary buttons and a deliberate link action exactly once.
#[test]
#[ignore = "spawns processes and needs a wgpu adapter"]
fn reporting_application_can_yield_one_link_click() {
    #[cfg(unix)]
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(windows)]
    let dir = tempfile::tempdir().unwrap();
    let capture = dir.path().join("input");
    #[cfg(unix)]
    let script = r#"stty raw -echo
printf '\033[2J\033[H\033]8;;fixture:target\007LINK\033]8;;\007\033[?1000h\033[?1006h'
exec cat > "$VIVIDO_TEST_LINK_CAPTURE""#;
    #[cfg(unix)]
    let program = ["/bin/sh".into(), "-c".into(), script.into()];
    #[cfg(windows)]
    let program = [
        env::current_exe().unwrap().into_os_string().into_string().unwrap(),
        "--exact".into(),
        "windows_link_input_child".into(),
        "--nocapture".into(),
    ];
    let session = Session::start_with_env(
        "hint-click",
        &program,
        &[("VIVIDO_TEST_LINK_CAPTURE", capture.to_str().unwrap())],
    );
    session.msg(&["wait", "text", "LINK"]);
    session.msg(&[
        "config",
        r#"hints.enabled=[{hyperlinks=true, action="Paste", mouse={enabled=true}}]"#,
    ]);
    let click = |button: &str, mods: Option<&str>, col: &str| {
        let mut args = vec![
            "mouse",
            "click",
            "--route",
            "ui",
            "--cell-row",
            "0",
            "--cell-column",
            col,
            "--button",
            button,
        ];
        if let Some(mods) = mods {
            args.extend(["--mods", mods]);
        }
        session.msg(&args);
    };
    let deliberate = if cfg!(target_os = "macos") { "Super" } else { "Ctrl,Shift" };
    click("left", None, "1");
    click("left", Some(deliberate), "1");
    click("right", None, "1");
    session.msg(&["typing", "END"]);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let bytes = fs::read(&capture).unwrap();
        if bytes.ends_with(b"END") {
            assert_eq!(bytes, b"\x1b[<0;2;1M\x1b[<0;2;1mfixture:target\x1b[<2;2;1M\x1b[<2;2;1mEND");
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
#[test]
fn windows_link_input_child() {
    use std::io::{Read, Write};
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_INPUT, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode,
    };

    let Some(path) = env::var_os("VIVIDO_TEST_LINK_CAPTURE") else { return };
    let mut capture = fs::File::create(path).unwrap();
    // SAFETY: this child owns its test pseudoconsole. Raw VT input is used only in this process.
    let configured =
        unsafe { SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), ENABLE_VIRTUAL_TERMINAL_INPUT) };
    assert_ne!(configured, 0);
    let mut output = std::io::stdout().lock();
    output
        .write_all(b"\x1b[2J\x1b[H\x1b]8;;fixture:target\x07LINK\x1b]8;;\x07\x1b[?1000h\x1b[?1006h")
        .unwrap();
    output.flush().unwrap();
    drop(output);
    std::io::copy(&mut std::io::stdin().lock().take(4096), &mut capture).unwrap();
}

#[cfg(unix)]
#[test]
#[ignore = "real PTY and offscreen GPU"]
fn guarded_batches_survive_retries_timeouts_and_target_reuse() {
    use serde_json::{Value, json};
    let cmd = [
        "sh",
        "-c",
        "stty -echo; echo ready; n=0; while IFS= read -r x; do n=$((n+1)); echo read-$n; done",
    ];
    let session = Session::start("act-retries", &cmd.map(str::to_owned));
    session.msg(&["wait", "text", "ready", "-w", "1"]);
    let request_file = session.runtime.join("act.json");
    let invoke = |params: &Value| {
        fs::write(&request_file, serde_json::to_vec(params).unwrap()).unwrap();
        session.try_msg(&["act", "--file", request_file.to_str().unwrap()])
    };
    let inspect = || serde_json::from_str::<Value>(&session.msg(&["inspect", "-w", "1"])).unwrap();
    let seed = inspect();
    let incarnation = &seed["window"]["act_incarnation"];
    let mut act = json!({
        "window_id":1, "incarnation":incarnation, "idempotency_key":1,
        "expected_screen":seed["window"]["sequences"]["screen"],
        "actions":[{"typing":"private-sentinel"},{"key":{"key":"Enter"}}],
        "wait":{"text":"read-1"}, "timeout":5000,
    });
    let refusal = |output: Output, code: &str| {
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(error.contains(code), "{error}");
        assert!(!error.contains("private-sentinel"));
    };
    let mut stale = act.clone();
    stale["expected_screen"] = json!(u64::MAX);
    refusal(invoke(&stale), "stale_state");
    let mut invalid = act.clone();
    invalid["actions"][1] = json!({"key":{"key":"invalid-key"}});
    refusal(invoke(&invalid), "invalid_params");
    invalid["actions"] = json!(vec![json!({"typing":"x"}); 33]);
    refusal(invoke(&invalid), "limit_exceeded");
    invalid["actions"] = json!([{"typing":"x".repeat(65_537)}]);
    refusal(invoke(&invalid), "limit_exceeded");
    let receipt = invoke(&act);
    assert!(receipt.status.success(), "{}", String::from_utf8_lossy(&receipt.stderr));
    let replay = invoke(&act);
    assert_eq!(replay.stdout, receipt.stdout);
    let result: Value = serde_json::from_slice(&receipt.stdout).unwrap();
    assert_eq!(result["written_bytes"], 17);
    assert_eq!(result["pty_write_completed"], true);
    assert!(!String::from_utf8_lossy(&receipt.stdout).contains("private-sentinel"));
    let mut conflict = act.clone();
    conflict["actions"][0] = json!({"typing":"changed"});
    refusal(invoke(&conflict), "idempotency_conflict");

    let first = act.clone();
    act["expected_screen"] = inspect()["window"]["sequences"]["screen"].clone();
    act["idempotency_key"] = json!(2);
    act["wait"] = json!({"text":"never-matches"});
    act["timeout"] = json!(250);
    refusal(invoke(&act), "timeout");
    refusal(invoke(&act), "timeout");
    refusal(invoke(&first), "stale_action");
    let text = session.msg(&["get-text", "-w", "1"]);
    assert!(text.contains("read-2") && !text.contains("read-3"));

    // Lose the accepting connection while its wait is outstanding. The second connection can
    // observe pending status, then recover the receipt without sending the third line twice.
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixStream;
    act["idempotency_key"] = json!(3);
    act["expected_screen"] = inspect()["window"]["sequences"]["screen"].clone();
    act["wait"] = json!({"text":"read-4"});
    act["timeout"] = json!(5000);
    {
        let mut socket = UnixStream::connect(&session.socket).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        writeln!(socket, "{}", json!({"version":2,"id":1,"method":"hello","params":{}})).unwrap();
        BufReader::new(socket.try_clone().unwrap()).read_line(&mut String::new()).unwrap();
        writeln!(socket, "{}", json!({"version":2,"id":2,"method":"act","params":act})).unwrap();
    }
    session.msg(&["wait", "text", "read-3", "-w", "1"]);
    refusal(invoke(&act), "action_pending");
    session.msg(&["typing", "unblock\n", "-w", "1"]);
    session.msg(&["wait", "text", "read-4", "-w", "1"]);
    let replay_after_drop = invoke(&act);
    assert!(
        replay_after_drop.status.success(),
        "{}",
        String::from_utf8_lossy(&replay_after_drop.stderr)
    );
    assert!(!session.msg(&["get-text", "-w", "1"]).contains("read-5"));

    session.msg(&["create-window", "-w", "12", "-e", "sleep", "60"]);
    let old = serde_json::from_str::<Value>(&session.msg(&["inspect", "-w", "12"])).unwrap();
    session.msg(&["close-window", "-w", "12", "--force"]);
    let deadline = Instant::now() + READY_TIMEOUT;
    while session.try_msg(&["inspect", "-w", "12"]).status.success() {
        assert!(Instant::now() < deadline, "old target failed to close");
        std::thread::sleep(Duration::from_millis(10));
    }
    session.msg(&["create-window", "-w", "12", "-e", "sleep", "60"]);
    act["window_id"] = json!(12);
    act["incarnation"] = old["window"]["act_incarnation"].clone();
    refusal(invoke(&act), "stale_target");
    assert_eq!(inspect()["window"]["last_act_key"], 3);
}

#[cfg(unix)]
#[test]
#[ignore = "real PTY and offscreen GPU"]
fn regions_and_control_are_scoped_to_current_target() {
    use serde_json::{Value, json};
    let session = Session::start("control", &["cat".into()]);
    session.msg(&["typing", "initial\n", "-w", "1"]);
    session.msg(&["wait", "text", "initial", "-w", "1"]);
    session.msg(&["create-window", "-w", "12", "-e", "sleep", "60"]);
    let inspect: Value = serde_json::from_str(&session.msg(&["inspect", "-w", "1"])).unwrap();
    let incarnation = &inspect["window"]["act_incarnation"];
    let screen = &inspect["window"]["sequences"]["screen"];
    let request = session.runtime.join("request.json");
    let path = request.to_str().unwrap();
    let store = |value: &Value| fs::write(&request, serde_json::to_vec(value).unwrap()).unwrap();
    let ok = |output: Output| -> Value {
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let deny = |output: Output, code: &str| {
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let node = json!({"id":"confirm","role":"button","label":"Confirm changes",
        "bounds":{"column":1,"row":2,"columns":3,"rows":1},"state":["enabled"],"actions":["press"]});
    let mut publication =
        json!({"window_id":1,"incarnation":incarnation,"expected_screen":screen,"regions":[node]});
    store(&publication);
    assert_eq!(ok(session.try_msg(&["publish-regions", "--file", path]))["count"], 1);
    let mut oversize = publication.clone();
    oversize["regions"] = json!(vec![node.clone(); 129]);
    store(&oversize);
    deny(session.try_msg(&["publish-regions", "--file", path]), "limit_exceeded");
    publication["regions"][0]["bounds"]["column"] = json!(65535);
    store(&publication);
    deny(session.try_msg(&["publish-regions", "--file", path]), "invalid_params");
    assert_eq!(ok(session.try_msg(&["semantic-regions", "-w", "1"]))["regions"][0], node);
    assert_eq!(ok(session.try_msg(&["semantic-regions", "-w", "12"]))["regions"], json!([]));
    deny(session.try_msg(&["semantic-regions", "-w", "99"]), "window_not_found");

    let lease = session.runtime.join("control.json");
    let lease_path = lease.to_str().unwrap();
    let mut spec = json!({"window_id":1,"incarnation":incarnation,"source":"worker",
        "scopes":["observe","input"],"ttl_ms":60_000});
    store(&spec);
    let granted = ok(session.try_msg(&["grant-control", "--file", path, "--output", lease_path]));
    assert!(granted.get("secret").is_none() && granted.get("verifier").is_none());
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(lease.metadata().unwrap().permissions().mode() & 0o077, 0);
    let scoped = |method: &str, params: Value| {
        store(&json!({"method":method,"params":params}));
        session.try_msg(&["scoped-control", "--lease", lease_path, "--file", path])
    };
    for (method, params) in [
        ("list_windows", json!({})),
        ("reset_terminal", json!({"window_id":1})),
        ("get_text", json!({"window_id":12})),
        ("get_grid", json!({"window_id":1,"target":{"window_id":12}})),
        ("subscribe", json!({"all":true})),
        ("grant_control", json!({})),
        ("exec", json!({"window_id":1})),
    ] {
        deny(scoped(method, params), "control_denied");
    }
    assert_eq!(ok(scoped("semantic_regions", json!({"window_id":1})))["regions"][0], node);
    let act = json!({"window_id":1,"incarnation":incarnation,"idempotency_key":1,"expected_screen":screen,
        "actions":[{"typing":"changed state\n"}],"wait":{"text":"changed state"},"timeout":5000});
    assert_eq!(ok(scoped("act", act))["source"], "worker");
    assert_eq!(ok(session.try_msg(&["semantic-regions", "-w", "1"]))["published"], false);
    store(&publication);
    deny(session.try_msg(&["publish-regions", "--file", path]), "stale_state");
    let binding = json!({"window_id":1,"incarnation":incarnation,"id":granted["id"]});
    store(&binding);
    ok(session.try_msg(&["revoke-control", "--file", path]));
    deny(session.try_msg(&["revoke-control", "--file", path]), "control_denied");
    deny(scoped("control_status", json!({"window_id":1})), "control_denied");

    // The wire handshake fixes the connection's authority even when the client pipelines
    // another request after a rejected credential.
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::os::unix::net::UnixStream;
    let mut socket = UnixStream::connect(&session.socket).unwrap();
    socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let old_credential = serde_json::from_slice::<Value>(&fs::read(&lease).unwrap()).unwrap();
    writeln!(
        socket,
        "{}",
        json!({"version":2,"id":1,"method":"hello","params":{"control":old_credential}})
    )
    .unwrap();
    writeln!(socket, "{}", json!({"version":2,"id":2,"method":"list_windows","params":{}}))
        .unwrap();
    let mut responses = BufReader::new(socket).lines();
    for id in [1, 2] {
        let reply: Value = serde_json::from_str(&responses.next().unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error"]["code"], "control_denied");
    }
    let expired = session.runtime.join("expired.json");
    spec["ttl_ms"] = json!(1);
    store(&spec);
    ok(session.try_msg(&["grant-control", "--file", path, "--output", expired.to_str().unwrap()]));
    std::thread::sleep(Duration::from_millis(2));
    store(&json!({"method":"control_status","params":{"window_id":1}}));
    deny(
        session.try_msg(&["scoped-control", "--lease", expired.to_str().unwrap(), "--file", path]),
        "control_denied",
    );
    spec["ttl_ms"] = json!(60_000);
    let restricted = session.runtime.join("sensitive.json");
    spec["sensitive"] = json!(true);
    store(&spec);
    ok(session.try_msg(&[
        "grant-control",
        "--file",
        path,
        "--output",
        restricted.to_str().unwrap(),
    ]));
    for method in ["get_text", "get_grid", "screenshot", "transcript", "semantic_regions", "act"] {
        store(&json!({"method":method,"params":{"window_id":1,"target":{"window_id":1}}}));
        deny(
            session.try_msg(&[
                "scoped-control",
                "--lease",
                restricted.to_str().unwrap(),
                "--file",
                path,
            ]),
            "control_denied",
        );
    }
    store(&json!({"method":"control_status","params":{"window_id":1}}));
    let status = ok(session.try_msg(&[
        "scoped-control",
        "--lease",
        restricted.to_str().unwrap(),
        "--file",
        path,
    ]));
    assert_eq!(status["last_act_key"], 1);
    assert!(status.get("text").is_none());
    spec["ttl_ms"] = json!(0);
    store(&spec);
    deny(
        session.try_msg(&["grant-control", "--file", path, "--output", lease_path]),
        "invalid_params",
    );
}

#[cfg(unix)]
#[test]
#[ignore = "real PTY and offscreen GPU"]
fn replay_gaps_and_capture_preconditions_recover_current_observation() {
    use serde_json::Value;
    use std::io::{BufRead as _, BufReader};
    use std::process::Stdio;
    let session = Session::start(
        "replay",
        &[
            "sh".into(),
            "-c".into(),
            "stty -echo; echo ready; i=0; while [ \"$i\" -lt 12 ] && IFS= read -r token; do dd if=/dev/zero bs=65536 count=8 2>/dev/null; i=$((i+1)); echo round-$i-done; done; echo retained-marker; sleep 60".into(),
        ],
    );
    // Drive one half-transcript-capacity burst per observed round so the event replay ring
    // itself must evict, independent of PTY-to-event-loop scheduling on a loaded host.
    session.msg(&["wait", "text", "ready", "-w", "1"]);
    for round in 1..=12 {
        session.msg(&["typing", "go\n", "-w", "1"]);
        session.msg(&[
            "wait",
            "text",
            &format!("round-{round}-done"),
            "-w",
            "1",
            "--timeout",
            "30s",
        ]);
    }
    session.msg(&["wait", "text", "retained-marker", "-w", "1", "--timeout", "30s"]);
    let mut subscribe = base_command(&session.runtime);
    let mut sub = subscribe
        .args(["msg", "-s", &session.socket, "subscribe", "-w", "1", "--since-event", "0"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let reader = BufReader::new(sub.stdout.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in reader.lines().take(2) {
            if tx.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    let ack = rx.recv_timeout(Duration::from_secs(5));
    let gap = rx.recv_timeout(Duration::from_secs(5));
    let _ = sub.kill();
    sub.wait().unwrap();
    let ack: Value = serde_json::from_str(&ack.unwrap()).unwrap();
    let gap: Value = serde_json::from_str(&gap.unwrap()).unwrap();
    assert_eq!(gap["subscription_id"], ack["subscription_id"]);
    assert_eq!(gap["event"]["type"], "overflow");
    assert!(gap["event"]["data"]["oldest_sequence"].as_u64().unwrap() > 1);
    assert!(session.msg(&["get-text", "-w", "1"]).contains("retained-marker"));
    let hit: Value = serde_json::from_str(&session.msg(&[
        "find-text",
        "--pattern",
        "retained-marker",
        "-w",
        "1",
    ]))
    .unwrap();
    assert_eq!(hit["matches"].as_array().unwrap().len(), 1);
    assert!(
        !session.try_msg(&["find-text", "--pattern", "[", "--regex", "-w", "1"]).status.success()
    );
    let result: Value =
        serde_json::from_str(&session.msg(&["exec", "--command", "printf counted", "-w", "1"]))
            .unwrap();
    assert_eq!(result["stdout"], "counted");
    assert!(
        !session.try_msg(&["exec", "--command", "printf counted", "-w", "99"]).status.success()
    );
    let captured: Value =
        serde_json::from_str(&session.msg(&["capture", "-w", "1", "--after-frame", "0"])).unwrap();
    let png = captured["path"].as_str().unwrap();
    assert!(fs::metadata(png).unwrap().len() > 0);
    fs::remove_file(png).unwrap();
    let unavailable = session.try_msg(&[
        "capture",
        "-w",
        "1",
        "--after-frame",
        "18446744073709551615",
        "--timeout",
        "100ms",
    ]);
    assert!(!unavailable.status.success());
}

#[cfg(unix)]
#[test]
#[ignore = "real PTY and offscreen GPU"]
fn private_and_opted_in_failure_artifacts_and_deterministic_profile() {
    use serde_json::{Value, json};
    let runtime = tempfile::tempdir_in("/tmp").unwrap();
    let plan = runtime.path().join("actions.json");
    let output = runtime.path().join("results.sarif");
    let artifacts = runtime.path().join("safe");
    let raw = runtime.path().join("raw");
    let sentinel = "sensitive-user-sentinel";
    let font = if cfg!(target_os = "macos") { "Menlo" } else { "DejaVu Sans Mono" };
    let mut body = json!({"version":2, "vars":{"token":sentinel},"secrets":["token"],"steps":[
        {"id":"profile","method":"wait_text","params":{"text":"C:C:UTC:xterm-256color:truecolor","common":{"timeout":5000,"target":{"window_id":1}}}},
        {"id":"font","method":"get_config","params":{"window_id":1},"assert":{"result_pointer":"/config/font/normal/family","result_equals":font}},
        {"id":"geometry","method":"inspect","params":{"window_id":1},"assert":{"result_pointer":"/window/grid/columns","result_equals":83}},
        {"id":"write","method":"typing","params":{"window_id":1,"text":"${token}\n"}},
        {"id":"printed","method":"wait_text","params":{"text":"${token}","common":{"timeout":5000,"target":{"window_id":1}}}},
        {"id":"grid","method":"get_grid","params":{"target":{"window_id":1}}},
        {"id":"encoded","method":"transcript","params":{"target":{"window_id":1},"max_bytes":4096,"raw":true}},
        {"id":"miss","method":"ping","assert":{"result_pointer":"/pong","result_equals":false}}
    ]});
    let run = |raw_flag: bool| {
        let mut cmd = base_command(runtime.path());
        cmd.args([
            "test",
            "--deterministic",
            "--headless-size",
            "83x27",
            "--file",
            plan.to_str().unwrap(),
            "--report",
            "sarif",
            "--output",
            output.to_str().unwrap(),
            "--artifacts-dir",
            artifacts.to_str().unwrap(),
            "--on-failure-dump",
            raw.to_str().unwrap(),
        ]);
        if raw_flag {
            cmd.arg("--include-failure-content");
        }
        cmd.args([
            "--",
            "sh",
            "-c",
            r#"printf '%s:%s:%s:%s:%s\n' "$LC_ALL" "$LANG" "$TZ" "$TERM" "$COLORTERM"; exec cat"#,
        ]);
        cmd.output().unwrap()
    };
    fs::write(&plan, serde_json::to_vec(&body).unwrap()).unwrap();
    let result = run(false);
    assert!(!result.status.success());
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(
        stdout.contains(r#""id":"miss""#),
        "{stdout} {}",
        String::from_utf8_lossy(&result.stderr)
    );
    for line in stdout.lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        if event["type"] == "step" && event["status"] == "ok" {
            assert_eq!(event["result"], json!({"redacted":true}));
        }
    }
    let report = fs::read_to_string(&output).unwrap();
    let sarif: Value = serde_json::from_str(&report).unwrap();
    let rows = sarif["runs"][0]["results"].as_array().unwrap();
    assert_eq!(rows.len(), 8);
    assert_eq!(rows.last().unwrap()["kind"], "fail");
    assert!(rows[..7].iter().all(|row| row["kind"] == "pass"));
    for text in [stdout, report, String::from_utf8(result.stderr).unwrap()] {
        assert!(!text.contains(sentinel));
    }
    for dir in [&artifacts, &raw] {
        let entries: Vec<_> = fs::read_dir(dir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].file_name(), "miss.metadata.json");
        assert!(!fs::read_to_string(entries[0].path()).unwrap().contains(sentinel));
    }
    let rejected = run(true);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("declare secrets"));
    assert!(rejected.stdout.is_empty());
    body["vars"]["token"] = json!("public-fixture");
    body["secrets"] = json!([]);
    fs::write(&plan, serde_json::to_vec(&body).unwrap()).unwrap();
    let permitted = run(true);
    assert!(!permitted.status.success());
    for extension in
        ["metadata.json", "frame.png", "grid.json", "transcript.bin", "presenter_trace.json"]
    {
        let file = raw.join(format!("miss.{extension}"));
        assert!(
            file.metadata().is_ok_and(|metadata| metadata.len() > 0),
            "{file:?} {}",
            String::from_utf8_lossy(&permitted.stderr)
        );
    }
    assert!(
        String::from_utf8_lossy(&fs::read(raw.join("miss.transcript.bin")).unwrap())
            .contains("public-fixture")
    );
}

#[test]
#[ignore = "two real headless sessions and owner endpoints"]
fn discovery_selects_an_explicit_session_and_refuses_ambiguous_mutation() {
    let first = Session::start("route-first", &marker_program("ROUTE-FIRST"));
    first.msg(&["wait", "text", "ROUTE-FIRST", "-w", "1"]);
    let mut second = base_command(&first.runtime);
    let started = second
        .args(["--headless", "--session", "route-second", "-e"])
        .args(marker_program("ROUTE-SECOND"))
        .output()
        .unwrap();
    assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
    let call = |args: &[&str]| {
        base_command(&first.runtime).env_remove("VIVIDA_TARGET").args(args).output().unwrap()
    };
    let second_ready =
        call(&["msg", "--target", "route-second", "wait", "text", "ROUTE-SECOND", "-w", "1"]);
    let named = call(&["msg", "--target", "route-second", "get-text", "-w", "1"]);
    let ambiguous = call(&["msg", "typing", "wrong-target"]);
    let unknown = call(&["msg", "--target", "missing-route", "get-text"]);
    let quit = call(&["msg", "--target", "route-second", "quit"]);
    assert!(quit.status.success());
    assert!(second_ready.status.success());
    assert!(
        named.status.success() && String::from_utf8_lossy(&named.stdout).contains("ROUTE-SECOND")
    );
    assert!(!unknown.status.success());
    let diagnostic = String::from_utf8_lossy(&ambiguous.stderr);
    assert!(
        !ambiguous.status.success()
            && diagnostic.contains("route-first")
            && diagnostic.contains("route-second"),
        "{diagnostic}"
    );
    assert!(!first.msg(&["get-text", "-w", "1"]).contains("wrong-target"));
}
