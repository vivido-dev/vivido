//! SSH wrapper for forwarding the current Vivido window's Vivid endpoint.

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::process::{Child, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;

#[path = "vvssh/askpass.rs"]
mod askpass;
#[path = "vvssh/media.rs"]
mod media;
#[path = "vvssh/mesh.rs"]
mod mesh;
#[cfg(target_os = "macos")]
#[path = "vvssh/terminal_input.rs"]
mod terminal_input;
#[cfg(windows)]
#[path = "vvssh/terminal_input_windows.rs"]
mod terminal_input;

use askpass::CredentialBroker;

const REALTIME_READY: &[u8; 16] = b"VIVID-REAL-READY";
const BULK_READY: &[u8; 16] = b"VIVID-BULK-READY";
const SHARED_VIVID_READY: &[u8; 16] = b"VIVID-CTRL-READY";
// These exit statuses identify the shell after authentication. A forced command that
// merely exits successfully must not be mistaken for either platform.
const WINDOWS_PROBE_STATUS: i32 = 23;
const POSIX_PROBE_STATUS: i32 = 24;
const PLATFORM_PROBE: &str = r#"cmd.exe /d /c exit 0 && exit 23 || sh -c "exit 24""#;

const HELP: &str = r#"Forward the current Vivido window's Vivid endpoint over SSH.

Usage: vvssh [SSH_OPTIONS] DESTINATION [REMOTE_SHELL [ARGUMENTS...]]

vvssh option:
  --shared-media-transport    Share one SSH connection for Vivid control and media.
                             An active typed-input helper uses its own connection.
  --separate-media-transport  Use independent realtime and bulk SSH connections (default).
  --no-receive-drops          Do not start the optional remote vvreceive helper.
  --mic                       Prepare a remote microphone (Linux/macOS; requires vvmic).
  --raster-keyboard           Forward the hosting raster app's keyboard service (POSIX remote).
  --no-agent-mesh             Do not bridge the agent mesh to the remote host.
  --terminal-input            Opt in to a Linux helper-owned PTY from an opted-in macOS pane.

When `vvagent` is installed on both ends, vvssh also bridges the agent mesh over a separate SSH
connection, so agents here can message agents there. It reconnects after a drop using only
credentials this session already has, never prompting, and prints nothing; `vvagent peer list`
shows whether it is connected.

SSH connection options are passed through and can also be placed in ~/.ssh/config. vvssh opens an
interactive remote login shell. A shell command may follow DESTINATION, for example `pwsh.exe` on a
Windows SSH server. Options that suppress the remote session (such as -N, -T, and -W) are not
supported.

Examples:
  vvssh user@host
  vvssh -p 2222 user@host
  vvssh -J bastion user@host
  vvssh user@windows-host pwsh.exe
"#;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RemotePlatform {
    Posix,
    Windows,
}

struct SshInvocation {
    keyboard_endpoint: Option<String>,
    input_helper: Option<String>,
    connection: Vec<OsString>,
    remote_shell: Vec<OsString>,
}

#[derive(Debug)]
struct MediaForward {
    lane: &'static str,
    arguments: Vec<OsString>,
    ready_marker: &'static [u8; 16],
}

struct StartingMedia(Vec<(MediaForward, Child)>);

impl Drop for StartingMedia {
    fn drop(&mut self) {
        for (_, child) in &mut self.0 {
            let _ = child.kill();
        }
        for (_, child) in &mut self.0 {
            let _ = child.wait();
        }
    }
}

#[derive(Debug)]
struct BuiltSshArguments {
    setup: Vec<OsString>,
    interactive: Vec<OsString>,
    remote_directory: String,
    media: Vec<MediaForward>,
}

// The allocator belongs to the executable; embedding hosts retain their own allocator.
#[global_allocator]
static GLOBAL_ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() -> ExitCode {
    if askpass::is_helper() {
        return match askpass::run_helper() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("vvssh askpass: {error}");
                ExitCode::FAILURE
            },
        };
    }
    match run() {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("vvssh: {error}");
            ExitCode::FAILURE
        },
    }
}

fn run() -> Result<u8, String> {
    let mut arguments = env::args_os().skip(1).collect::<Vec<_>>();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if arguments.len() == 1
        && (arguments[0] == "--__terminal-input-probe" || arguments[0] == "--__pane-input-probe")
    {
        return Ok(if vivido::binary::ssh_terminal_input_supported() { 25 } else { 1 });
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    if arguments.first().is_some_and(|argument| {
        argument == "--__terminal-input-helper" || argument == "--__pane-input-helper"
    }) {
        let pane = arguments.remove(0) == "--__pane-input-helper";
        return vivido::binary::ssh_terminal_input_helper(arguments, pane)
            .map_err(|error| error.to_string());
    }
    if arguments.len() == 1 && matches_argument(&arguments[0], &["-h", "--help"]) {
        print!("{HELP}");
        return Ok(0);
    }
    if arguments.len() == 1 && matches_argument(&arguments[0], &["-V", "--version"]) {
        println!("vvssh {}", env!("VERSION"));
        return Ok(0);
    }
    let separate_media = take_media_transport_flags(&mut arguments)?;
    let receive_drops = take_receive_drop_flag(&mut arguments);
    let microphone = take_microphone_flag(&mut arguments);
    let agent_mesh = !take_leading_flag(&mut arguments, "--no-agent-mesh");
    let typed_input = take_leading_flag(&mut arguments, "--terminal-input");
    let keyboard = take_leading_flag(&mut arguments, "--raster-keyboard");
    let mut invocation = parse_ssh_invocation(arguments)?;
    if keyboard && invocation.remote_shell.is_empty() {
        return Err("--raster-keyboard requires a remote application command".into());
    }
    let keyboard_owner = if keyboard {
        #[cfg(not(unix))]
        return Err("raster keyboard forwarding requires a local Unix domain socket".into());
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
            let endpoint = env::var("VIVID_GUI_KEYBOARD_ENDPOINT")
                .map_err(|_| "raster keyboard endpoint is absent")?;
            let path = Path::new(&endpoint);
            let parent = path.parent().and_then(|p| std::fs::symlink_metadata(p).ok());
            if !path.is_absolute()
                || endpoint.contains([':', '\n', '\r'])
                || endpoint.len() > 103
                || !parent.is_some_and(|p| p.is_dir() && p.permissions().mode() & 0o077 == 0)
                || !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
            {
                return Err("raster keyboard endpoint is not a private Unix socket".into());
            }
            let owner = zeroize::Zeroizing::new(
                env::var("VIVID_GUI_KEYBOARD_OWNER")
                    .map_err(|_| "raster keyboard owner is absent")?,
            );
            if owner.len() != 32 || !owner.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err("invalid raster keyboard owner".into());
            }
            invocation.keyboard_endpoint = Some(endpoint);
            Some(owner)
        }
    } else {
        None::<zeroize::Zeroizing<String>>
    };

    let endpoint = env::var("VIVID_ENDPOINT_CONTROL")
        .map_err(|_| "VIVID_ENDPOINT_CONTROL is not set; run vvssh inside Vivido".to_owned())?;
    let root_secret = env::var("VIVID_ROOT_SECRET")
        .map_err(|_| "VIVID_ROOT_SECRET is not set; run vvssh inside Vivido".to_owned())?;
    if root_secret.is_empty() {
        return Err("VIVID_ROOT_SECRET is empty; start a fresh Vivido window".into());
    }
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let ssh = env::var_os("VVSSH_SSH").unwrap_or_else(|| OsString::from("ssh"));
    let credential_broker = CredentialBroker::new(std::process::id(), nonce)
        .map_err(|error| format!("could not initialize SSH credential broker: {error}"))?;
    let remote_platform = detect_remote_platform(&credential_broker, &ssh, &invocation.connection)?;
    #[cfg(any(target_os = "macos", windows))]
    let input_relay = if typed_input && !keyboard && remote_platform == RemotePlatform::Posix {
        if let Some(socket) = terminal_input::local_endpoint() {
            let helper = env::var("VVSSH_REMOTE_INPUT_HELPER").unwrap_or_else(|_| "vvssh".into());
            let program = shell_quote(&helper);
            let probe = format!(
                "test \"$(uname -s)\" = Linux && command -v {program} >/dev/null 2>&1 && \
                 {program} --__terminal-input-probe"
            );
            if remote_probe_status(
                &credential_broker,
                &ssh,
                &invocation.connection,
                "probe-terminal-input",
                &probe,
            )? == Some(25)
            {
                #[cfg(windows)]
                let relay = terminal_input::admit(&socket).map_err(|error| {
                    format!("Windows SSH input relay handshake failed: {error}")
                })?;
                #[cfg(target_os = "macos")]
                let relay = Some(socket);
                if relay.is_some() {
                    invocation.input_helper = Some(helper);
                }
                relay
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = typed_input;
    if microphone {
        if remote_platform == RemotePlatform::Windows {
            return Err("--mic supports remote Linux and macOS only".into());
        }
        // Pass the intended shell as argv to the helper. The default shell is resolved remotely.
        if invocation.remote_shell.is_empty() {
            invocation.remote_shell = vec![
                "vvmic".into(),
                "run".into(),
                "--".into(),
                "sh".into(),
                "-c".into(),
                "exec \"$SHELL\" -l".into(),
            ];
        } else {
            invocation.remote_shell.splice(0..0, ["vvmic".into(), "run".into(), "--".into()]);
        }
    }
    let mesh_connection = invocation.connection.clone();
    let mut built = build_ssh_arguments(
        invocation,
        &endpoint,
        std::process::id(),
        nonce,
        separate_media,
        receive_drops && !keyboard,
        remote_platform,
    )?;
    let mut setup_command = credential_broker.command(&ssh, "setup");
    let mut setup = setup_command
        .args(&built.setup)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not provision remote Vivid root secret: {error}"))?;
    let mut provision = setup
        .stdin
        .take()
        .ok_or_else(|| "could not open protected root-secret channel".to_owned())?;
    let transfer_result = if let Some(keyboard_owner) = keyboard_owner {
        writeln!(provision, "{root_secret}")
            .and_then(|()| writeln!(provision, "{}", keyboard_owner.as_str()))
    } else {
        provision.write_all(root_secret.as_bytes())
    };
    drop(provision);
    let setup_status =
        setup.wait().map_err(|error| format!("root-secret setup failed: {error}"))?;
    if !setup_status.success() {
        // POSIX provisioning creates its private directory exclusively and cleans
        // up its own partial write. A failed mkdir must never remove someone else's files.
        if remote_platform == RemotePlatform::Windows {
            let _ = cleanup_remote_paths(&credential_broker, &ssh, &built, remote_platform);
        }
        return Err("remote host rejected the protected Vivid root-secret setup channel".into());
    }
    if let Err(error) = transfer_result {
        let _ = cleanup_remote_paths(&credential_broker, &ssh, &built, remote_platform);
        return Err(format!("could not transfer Vivid root secret: {error}"));
    }
    let media =
        match start_media_forwards(&credential_broker, &ssh, std::mem::take(&mut built.media)) {
            Ok(media) => media,
            Err(error) => {
                let _ = cleanup_remote_paths(&credential_broker, &ssh, &built, remote_platform);
                return Err(error);
            },
        };
    // The agent mesh rides its own connection and its own lifetime: it may reconnect while the
    // session lasts, and it ends when the session does.
    let mesh_lane = (agent_mesh && !keyboard).then(mesh::local_vvagent).flatten().map(|vvagent| {
        mesh::Lane::start_vvagent(
            vvagent,
            mesh::lane_arguments(&ssh, &mesh_connection, remote_platform, std::process::id()),
            credential_broker.unattended(),
        )
    });
    // In keyboard mode ssh inherits the compositor's dedicated lifetime pipe.
    // Its EOF reaches the remote app even when the local wrapper dies first.
    let mut command = credential_broker.command(&ssh, "interactive");
    command.args(&built.interactive);
    #[cfg(target_os = "macos")]
    let status = match input_relay {
        Some(socket) => terminal_input::run(&mut command, &socket),
        None => command.status(),
    };
    #[cfg(windows)]
    let status = match input_relay {
        Some(relay) => terminal_input::run(&mut command, relay),
        None => command.status(),
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let status = command.status();
    let status = match status {
        Ok(status) => status,
        Err(error) => {
            drop(media);
            let _ = cleanup_remote_paths(&credential_broker, &ssh, &built, remote_platform);
            return Err(format!("could not run {}: {error}", Path::new(&ssh).display()));
        },
    };

    if let Some(lane) = mesh_lane {
        lane.stop();
    }
    drop(media);
    let _ = cleanup_remote_paths(&credential_broker, &ssh, &built, remote_platform);

    Ok(status.code().and_then(|code| u8::try_from(code).ok()).unwrap_or(1))
}

fn start_media_forwards(
    credential_broker: &CredentialBroker,
    ssh: &OsStr,
    forwards: Vec<MediaForward>,
) -> Result<Vec<media::MediaLane>, String> {
    let mut pending = StartingMedia(Vec::with_capacity(forwards.len()));
    // The provisioned endpoints are independent. Let their SSH handshakes overlap,
    // then validate every readiness marker before handing the lanes to supervision.
    for forward in forwards {
        let child = credential_broker
            .command(ssh, forward.lane)
            .args(&forward.arguments)
            // The helper holds the remote listener until this pipe closes.
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| {
                format!("could not start separate {} transport: {error}", forward.lane)
            })?;
        pending.0.push((forward, child));
    }
    for (forward, child) in &mut pending.0 {
        let mut ready = [0_u8; 16];
        let stdout = child.stdout.as_mut().ok_or_else(|| {
            format!("separate {} transport has no readiness channel", forward.lane)
        })?;
        stdout.read_exact(&mut ready).map_err(|error| {
            format!("separate {} transport did not become ready: {error}", forward.lane)
        })?;
        if &ready != forward.ready_marker {
            return Err(format!(
                "separate {} transport returned an invalid readiness marker",
                forward.lane
            ));
        }
    }
    Ok(std::mem::take(&mut pending.0)
        .into_iter()
        .map(|(forward, child)| {
            media::MediaLane::start(
                forward.lane,
                ssh.to_owned(),
                forward.arguments,
                credential_broker.unattended(),
                child,
            )
        })
        .collect())
}

fn take_media_transport_flags(arguments: &mut Vec<OsString>) -> Result<bool, String> {
    let mut separate = false;
    let mut shared = false;
    arguments.retain(|argument| {
        if argument == OsStr::new("--separate-media-transport") {
            separate = true;
            false
        } else if argument == OsStr::new("--shared-media-transport") {
            shared = true;
            false
        } else {
            true
        }
    });
    if separate && shared {
        return Err("--separate-media-transport conflicts with --shared-media-transport".into());
    }
    Ok(!shared)
}

fn take_receive_drop_flag(arguments: &mut Vec<OsString>) -> bool {
    let mut receive = true;
    arguments.retain(|argument| {
        if argument == OsStr::new("--no-receive-drops") {
            receive = false;
            false
        } else {
            true
        }
    });
    receive
}

fn take_microphone_flag(arguments: &mut Vec<OsString>) -> bool {
    take_leading_flag(arguments, "--mic")
}

/// Remove a vvssh flag that appears among the SSH options, before the destination. Arguments after
/// the destination belong to the remote command and are never consumed, nor are SSH option values.
fn take_leading_flag(arguments: &mut Vec<OsString>, flag: &str) -> bool {
    let mut index = 0;
    let mut enabled = false;
    while index < arguments.len() {
        let argument = arguments[index].to_string_lossy();
        if argument == flag {
            arguments.remove(index);
            enabled = true;
            continue;
        }
        if !argument.starts_with('-') || argument == "--" || argument == "-" {
            break;
        }
        if ssh_option_takes_value(&argument) && argument.len() == 2 {
            index += 1;
        }
        index += 1;
    }
    enabled
}

#[test]
fn agent_mesh_opt_out_is_a_leading_vvssh_flag() {
    let mut args: Vec<OsString> = ["--no-agent-mesh", "-p", "2222", "host", "--no-agent-mesh"]
        .into_iter()
        .map(Into::into)
        .collect();
    assert!(take_leading_flag(&mut args, "--no-agent-mesh"));
    assert_eq!(args, ["-p", "2222", "host", "--no-agent-mesh"].map(OsString::from));
}

#[test]
fn microphone_option_does_not_consume_remote_arguments_or_ssh_option_values() {
    let mut args: Vec<OsString> =
        ["-i", "--mic", "--mic", "host", "app", "--mic"].into_iter().map(Into::into).collect();
    assert!(take_microphone_flag(&mut args));
    assert_eq!(args, ["-i", "--mic", "host", "app", "--mic"].map(OsString::from));
    let mut args: Vec<OsString> = ["host", "app", "--mic"].into_iter().map(Into::into).collect();
    assert!(!take_microphone_flag(&mut args));
}

fn parse_ssh_invocation(arguments: Vec<OsString>) -> Result<SshInvocation, String> {
    if arguments.is_empty() {
        return Err("missing SSH destination; run `vvssh --help` for usage".into());
    }

    let mut index = 0;
    let mut options_done = false;
    while index < arguments.len() {
        let argument = arguments[index].to_string_lossy();
        if options_done || !argument.starts_with('-') || argument == "-" {
            let connection = arguments[..=index].to_vec();
            let remote_shell = arguments[index + 1..].to_vec();
            return Ok(SshInvocation {
                connection,
                remote_shell,
                keyboard_endpoint: None,
                input_helper: None,
            });
        }
        if argument == "--" {
            options_done = true;
            index += 1;
            continue;
        }
        if ssh_option_takes_value(&argument) && argument.len() == 2 {
            index += 1;
            if index == arguments.len() {
                return Err(format!("SSH option {argument} requires an argument"));
            }
        }
        index += 1;
    }

    Err("missing SSH destination; run `vvssh --help` for usage".into())
}

fn ssh_option_takes_value(argument: &str) -> bool {
    matches!(
        argument.as_bytes().get(1),
        Some(
            b'B' | b'b'
                | b'c'
                | b'D'
                | b'E'
                | b'e'
                | b'F'
                | b'I'
                | b'i'
                | b'J'
                | b'L'
                | b'l'
                | b'm'
                | b'O'
                | b'o'
                | b'p'
                | b'Q'
                | b'R'
                | b'S'
                | b'W'
                | b'w'
        )
    )
}

fn connection_options_end(connection: &[OsString]) -> usize {
    let mut index = 0;
    while index + 1 < connection.len() {
        let argument = connection[index].to_string_lossy();
        if argument == "--" {
            break;
        }
        index += if argument.len() == 2 && ssh_option_takes_value(&argument) { 2 } else { 1 };
    }
    index
}

fn extend_without_control_reuse(arguments: &mut Vec<OsString>, connection: &[OsString]) {
    let (options, destination) = connection.split_at(connection_options_end(connection));
    arguments.extend_from_slice(options);
    // OpenSSH's -S overrides ControlPath from -o or config. Apply it after any user -S.
    arguments.extend(["-S".into(), "none".into()]);
    arguments.extend_from_slice(destination);
}

fn matches_argument(argument: &OsStr, candidates: &[&str]) -> bool {
    candidates.iter().any(|candidate| argument == OsStr::new(candidate))
}

fn detect_remote_platform(
    credential_broker: &CredentialBroker,
    ssh: &OsStr,
    connection: &[OsString],
) -> Result<RemotePlatform, String> {
    // POSIX shells and the default Windows cmd shell can identify themselves in
    // one SSH connection. Retain the separate probes for other login shells,
    // including Windows PowerShell, that do not parse this compound command.
    match remote_probe_status(credential_broker, ssh, connection, "probe-platform", PLATFORM_PROBE)?
    {
        Some(WINDOWS_PROBE_STATUS) => return Ok(RemotePlatform::Windows),
        Some(POSIX_PROBE_STATUS) => return Ok(RemotePlatform::Posix),
        _ => {},
    }
    let windows_status = remote_probe_status(
        credential_broker,
        ssh,
        connection,
        "probe-windows",
        "cmd.exe /d /c exit 23",
    )?;
    if windows_status == Some(WINDOWS_PROBE_STATUS) {
        return Ok(RemotePlatform::Windows);
    }

    let posix_status =
        remote_probe_status(credential_broker, ssh, connection, "probe-posix", "sh -c 'exit 24'")?;
    if posix_status == Some(POSIX_PROBE_STATUS) {
        return Ok(RemotePlatform::Posix);
    }

    Err("could not identify the SSH server as POSIX or Windows".into())
}

fn remote_probe_status(
    credential_broker: &CredentialBroker,
    ssh: &OsStr,
    connection: &[OsString],
    context: &str,
    remote_command: &str,
) -> Result<Option<i32>, String> {
    let mut arguments = connection.to_vec();
    arguments.push(OsString::from(remote_command));
    credential_broker
        .command(ssh, context)
        .args(arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.code())
        .map_err(|error| format!("could not probe remote SSH platform: {error}"))
}

fn build_ssh_arguments(
    invocation: SshInvocation,
    endpoint: &str,
    process_id: u32,
    nonce: u128,
    separate_media: bool,
    receive_drops: bool,
    remote_platform: RemotePlatform,
) -> Result<BuiltSshArguments, String> {
    let local_target = local_forward_target(endpoint)?;
    match remote_platform {
        RemotePlatform::Posix => build_posix_ssh_arguments(
            invocation,
            local_target,
            process_id,
            nonce,
            separate_media,
            receive_drops,
        ),
        RemotePlatform::Windows => {
            if invocation.keyboard_endpoint.is_some() {
                return Err("raster keyboard forwarding requires a POSIX SSH server".into());
            }
            build_windows_ssh_arguments(invocation, local_target, process_id, nonce, separate_media)
        },
    }
}

fn build_posix_ssh_arguments(
    invocation: SshInvocation,
    local_target: String,
    process_id: u32,
    nonce: u128,
    separate_media: bool,
    receive_drops: bool,
) -> Result<BuiltSshArguments, String> {
    let keyboard = invocation.keyboard_endpoint.is_some();
    let helper = invocation.input_helper.as_deref();
    let isolate_shared_vivid = helper.is_some() && !separate_media;
    let prefix = if keyboard { "vvkb" } else { "vvssh" };
    let directory = format!("/tmp/{prefix}-{process_id}-{nonce}");
    let remote_socket = format!("{directory}/control.sock");
    let secret_file = format!("{directory}/credentials");
    let remote_endpoint = format!("unix:{remote_socket}");
    let realtime_socket = separate_media.then(|| format!("{directory}/realtime.sock"));
    let bulk_socket = separate_media.then(|| format!("{directory}/bulk.sock"));
    #[cfg(windows)]
    let anchor_transport = " VIVID_ANCHOR_TRANSPORT=conpty";
    #[cfg(not(windows))]
    let anchor_transport = "";
    let media_environment = realtime_socket
        .as_ref()
        .zip(bulk_socket.as_ref())
        .map(|(realtime, bulk)| {
            let realtime = shell_quote(&format!("unix:{realtime}"));
            let bulk = shell_quote(&format!("unix:{bulk}"));
            format!(" VIVID_ENDPOINT_REALTIME={realtime} VIVID_ENDPOINT_BULK={bulk}")
        })
        .unwrap_or_default();
    let receiver = if receive_drops {
        "if command -v vvreceive >/dev/null 2>&1; then _vvreceive_ready=0; trap \
         '_vvreceive_ready=1' USR1; vvreceive --shell-pid $$ --signal-ready </dev/null >/dev/null \
         2>&1 & _vvreceive_pid=$!; while [ \"$_vvreceive_ready\" -eq 0 ] && kill -0 \
         \"$_vvreceive_pid\" 2>/dev/null; do sleep 0.01; done; trap - USR1; unset _vvreceive_ready \
         _vvreceive_pid; fi; "
    } else {
        ""
    };
    // OpenSSH forwards the terminal name with the PTY request, but not Vivido's locally
    // materialized terminfo database. Keep the richer entry when it is installed remotely and
    // otherwise select the compatible system entry before the login shell starts.
    let remote_term = "case \"${TERM-}\" in vivido|vivido-direct) if ! command -v infocmp \
                       >/dev/null 2>&1 || ! infocmp \"$TERM\" >/dev/null 2>&1; then \
                       TERM=xterm-256color; export TERM; fi;; esac; ";
    let login_shell = posix_login_shell(&invocation.remote_shell)?;
    let mut connection = invocation.connection;
    if keyboard || helper.is_some() {
        // Override even an explicit -t on the user's command: the credential
        // provisioning stream and the application lifetime stream require no PTY.
        let index = connection_options_end(&connection);
        if helper.is_some() {
            // An explicit -S can override -o ControlPath. Set it last so the terminal and
            // forwarded Vivid streams cannot join the same preexisting SSH master.
            connection.splice(index..index, ["-S".into(), "none".into(), "-T".into()]);
        } else {
            connection.insert(index, "-T".into());
        }
    }
    let credentials = shell_quote(&secret_file);
    let mut setup = connection.clone();
    let quoted_directory = shell_quote(&directory);
    setup.push(
        format!(
            "umask 077 && mkdir {quoted_directory} && {{ cat > {credentials} || {{ rm -f \
             {credentials}; rmdir {quoted_directory}; exit 1; }}; }}"
        )
        .into(),
    );
    let discover = if keyboard {
        let socket = shell_quote(&format!("{directory}/keyboard.sock"));
        format!(
            "{{ IFS= read -r VIVID_ROOT_SECRET && IFS= read -r VIVID_GUI_KEYBOARD_OWNER; }} < \
             {credentials} && rm -f {credentials} && export VIVID_GUI_KEYBOARD_ENDPOINT={socket} \
             VIVID_GUI_KEYBOARD_OWNER"
        )
    } else {
        format!("VIVID_ROOT_SECRET=$(cat {credentials}) && rm -f {credentials}")
    };
    let login_shell = if let Some(helper) = helper {
        let program = shell_quote(helper);
        let app = shell_quote(&login_shell);
        format!(
            "TERM=${{TERM:-xterm-256color}}; export TERM; exec {program} \
             --__terminal-input-helper sh -c {app}"
        )
    } else if keyboard {
        // The application cannot consume keyboard provisioning or terminal input.
        // Preserve stdin for the EOF watcher even under POSIX background-job rules.
        format!(
            "exec 3<&0; ({login_shell}) </dev/null 3<&- & app=$!; (IFS= read -r closed <&3; kill \
             -TERM \"$app\" 2>/dev/null) & watcher=$!; wait \"$app\"; result=$?; kill \
             \"$watcher\" 2>/dev/null; exit \"$result\""
        )
    } else {
        login_shell
    };
    // SSH may disappear before the local supervisor can send its cleanup command.
    // Keep the per-invocation cleanup on the server; the foreground shell and its optional
    // receiver run together with an unchanged controlling PTY and login-shell PID.
    let cleanup = shell_quote(&posix_cleanup(&directory));
    let launch = shell_quote(&format!("{remote_term}{receiver}{login_shell}"));
    let remote_command = format!(
        "trap {cleanup} 0; trap 'exit 129' HUP; trap 'exit 143' TERM; {discover} && export \
         VIVID_ROOT_SECRET && export VIVID_REMOTE=1{anchor_transport} \
         VIVID_ENDPOINT_CONTROL={}{media_environment} || exit 1; sh -c {launch}; result=$?; exit \
         \"$result\"",
        shell_quote(&remote_endpoint),
    );
    let mut arguments = vec![
        OsString::from(if keyboard || helper.is_some() { "-T" } else { "-tt" }),
        OsString::from("-o"),
        // Match the media lanes: idle terminal/control traffic must keep its own TCP flow alive.
        OsString::from("ServerAliveInterval=15"),
        OsString::from("-o"),
        OsString::from("ServerAliveCountMax=3"),
        OsString::from("-o"),
        OsString::from("ExitOnForwardFailure=yes"),
        OsString::from("-o"),
        OsString::from("StreamLocalBindMask=0177"),
        OsString::from("-o"),
        OsString::from("StreamLocalBindUnlink=yes"),
    ];
    if isolate_shared_vivid {
        // Preserve user and config forwards on the shared Vivid connection only. The
        // helper's terminal output must never queue behind bytes from those forwards.
        arguments.extend(["-o".into(), "ClearAllForwardings=yes".into()]);
    } else {
        arguments.extend(["-R".into(), format!("{remote_socket}:{local_target}").into()]);
    }
    if let Some(endpoint) = &invocation.keyboard_endpoint {
        arguments.extend(["-R".into(), format!("{directory}/keyboard.sock:{endpoint}").into()]);
    }
    arguments.extend(connection.iter().cloned());
    arguments.push(OsString::from(remote_command));
    let mut media = Vec::new();
    if isolate_shared_vivid {
        media.push(posix_media_forward(
            &connection,
            &local_target,
            "shared-vivid",
            remote_socket,
            "VIVID-CTRL-READY",
            SHARED_VIVID_READY,
        ));
    }
    if let Some(socket) = realtime_socket {
        media.push(posix_media_forward(
            &connection,
            &local_target,
            "realtime",
            socket,
            "VIVID-REAL-READY",
            REALTIME_READY,
        ));
    }
    if let Some(socket) = bulk_socket {
        media.push(posix_media_forward(
            &connection,
            &local_target,
            "bulk",
            socket,
            "VIVID-BULK-READY",
            BULK_READY,
        ));
    }
    Ok(BuiltSshArguments { setup, interactive: arguments, remote_directory: directory, media })
}

fn posix_media_forward(
    connection: &[OsString],
    local_target: &str,
    lane: &'static str,
    remote_socket: String,
    ready_text: &str,
    ready_marker: &'static [u8; 16],
) -> MediaForward {
    let remote_forward = format!("{remote_socket}:{local_target}");
    let mut arguments = vec![
        OsString::from("-T"),
        OsString::from("-o"),
        OsString::from("ControlMaster=no"),
        OsString::from("-o"),
        OsString::from("ServerAliveInterval=15"),
        OsString::from("-o"),
        OsString::from("ServerAliveCountMax=3"),
        OsString::from("-o"),
        OsString::from("ExitOnForwardFailure=yes"),
        OsString::from("-o"),
        OsString::from("StreamLocalBindMask=0177"),
        OsString::from("-o"),
        OsString::from("StreamLocalBindUnlink=yes"),
        OsString::from("-R"),
        OsString::from(remote_forward),
    ];
    extend_without_control_reuse(&mut arguments, connection);
    arguments.push(OsString::from(format!("printf {ready_text}; cat >/dev/null")));
    MediaForward { lane, arguments, ready_marker }
}

fn build_windows_ssh_arguments(
    invocation: SshInvocation,
    local_target: String,
    process_id: u32,
    nonce: u128,
    separate_media: bool,
) -> Result<BuiltSshArguments, String> {
    let secret_directory = format!("vivido-vivid-{process_id}-{nonce}");
    let (control_port, realtime_port, bulk_port) = windows_remote_ports(process_id, nonce);
    let remote_endpoint = format!("tcp:127.0.0.1:{control_port}");
    let realtime_endpoint = separate_media.then(|| format!("tcp:127.0.0.1:{realtime_port}"));
    let bulk_endpoint = separate_media.then(|| format!("tcp:127.0.0.1:{bulk_port}"));
    let setup_script = windows_setup_script(&secret_directory);
    let remote_script = windows_login_script(
        &secret_directory,
        &remote_endpoint,
        realtime_endpoint.as_deref(),
        bulk_endpoint.as_deref(),
        &invocation.remote_shell,
    )?;
    let connection = invocation.connection;

    let mut setup = connection.clone();
    setup.push(powershell_encoded_command(&setup_script));

    let remote_forward = format!("127.0.0.1:{control_port}:{local_target}");
    let mut arguments = vec![
        OsString::from("-tt"),
        OsString::from("-o"),
        // Keep an idle shell alive independently of the separate media connections.
        OsString::from("ServerAliveInterval=15"),
        OsString::from("-o"),
        OsString::from("ServerAliveCountMax=3"),
        OsString::from("-o"),
        OsString::from("ExitOnForwardFailure=yes"),
        OsString::from("-R"),
        OsString::from(remote_forward),
    ];
    arguments.extend(connection.iter().cloned());
    arguments.push(powershell_encoded_command(&remote_script));

    let mut media = Vec::new();
    if realtime_endpoint.is_some() {
        media.push(windows_media_forward(
            &connection,
            &local_target,
            "realtime",
            realtime_port,
            "VIVID-REAL-READY",
            REALTIME_READY,
        ));
    }
    if bulk_endpoint.is_some() {
        media.push(windows_media_forward(
            &connection,
            &local_target,
            "bulk",
            bulk_port,
            "VIVID-BULK-READY",
            BULK_READY,
        ));
    }

    Ok(BuiltSshArguments {
        setup,
        interactive: arguments,
        remote_directory: secret_directory,
        media,
    })
}

fn windows_media_forward(
    connection: &[OsString],
    local_target: &str,
    lane: &'static str,
    remote_port: u16,
    ready_text: &str,
    ready_marker: &'static [u8; 16],
) -> MediaForward {
    let remote_forward = format!("127.0.0.1:{remote_port}:{local_target}");
    let mut arguments = vec![
        OsString::from("-T"),
        OsString::from("-o"),
        OsString::from("ControlMaster=no"),
        OsString::from("-o"),
        OsString::from("ServerAliveInterval=15"),
        OsString::from("-o"),
        OsString::from("ServerAliveCountMax=3"),
        OsString::from("-o"),
        OsString::from("ExitOnForwardFailure=yes"),
        OsString::from("-R"),
        OsString::from(remote_forward),
    ];
    extend_without_control_reuse(&mut arguments, connection);
    // The SSH session owns this helper's lifetime. Waiting on stdin made the Windows forward
    // disappear when that incidental stream reached EOF even though the interactive session was
    // still live; the next track generation then saw WSAECONNREFUSED.
    arguments.push(powershell_encoded_command(&format!(
        "$output=[Console]::OpenStandardOutput(); \
         $marker=[Text.Encoding]::ASCII.GetBytes('{ready_text}'); \
         $output.Write($marker,0,$marker.Length); $output.Flush(); \
         [Threading.Thread]::Sleep([Threading.Timeout]::Infinite)"
    )));
    MediaForward { lane, arguments, ready_marker }
}

fn posix_login_shell(remote_shell: &[OsString]) -> Result<String, String> {
    if remote_shell.is_empty() {
        return Ok("exec \"$SHELL\" -l".into());
    }
    let arguments = remote_shell
        .iter()
        .map(|argument| {
            argument
                .to_str()
                .map(shell_quote)
                .ok_or_else(|| "remote shell arguments must be valid UTF-8".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!("exec {}", arguments.join(" ")))
}

fn windows_remote_ports(process_id: u32, nonce: u128) -> (u16, u16, u16) {
    const DYNAMIC_PORT_FIRST: u16 = 49_152;
    const DYNAMIC_PORT_COUNT: u16 = 16_384;
    let mixed = nonce ^ u128::from(process_id).rotate_left(31);
    let mut offsets = [
        u16::try_from(mixed % u128::from(DYNAMIC_PORT_COUNT))
            .expect("dynamic port offset is bounded to u16"),
        u16::try_from((mixed >> 14) % u128::from(DYNAMIC_PORT_COUNT))
            .expect("dynamic port offset is bounded to u16"),
        u16::try_from((mixed >> 28) % u128::from(DYNAMIC_PORT_COUNT))
            .expect("dynamic port offset is bounded to u16"),
    ];
    for index in 1..offsets.len() {
        while offsets[..index].contains(&offsets[index]) {
            offsets[index] = (offsets[index] + 1) % DYNAMIC_PORT_COUNT;
        }
    }
    (
        DYNAMIC_PORT_FIRST + offsets[0],
        DYNAMIC_PORT_FIRST + offsets[1],
        DYNAMIC_PORT_FIRST + offsets[2],
    )
}

fn windows_setup_script(secret_directory: &str) -> String {
    let directory = powershell_quote(secret_directory);
    format!(
        "$ErrorActionPreference='Stop'; $directory=Join-Path ([IO.Path]::GetTempPath()) \
         {directory}; [IO.Directory]::CreateDirectory($directory) | Out-Null; \
         $sid=[Security.Principal.WindowsIdentity]::GetCurrent().User.Value; & (Join-Path \
         $env:SystemRoot 'System32\\icacls.exe') $directory '/inheritance:r' '/grant:r' \
         ('*'+$sid+':(OI)(CI)(F)') | Out-Null; if ($LASTEXITCODE -ne 0) {{ throw 'could not \
         protect Vivid secret directory' }}; $path=Join-Path $directory 'root.secret'; \
         $file=[IO.File]::Open($path,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.\
         FileShare]::None); try {{ [Console]::OpenStandardInput().CopyTo($file) }} finally {{ \
         $file.Dispose() }}"
    )
}

fn windows_login_script(
    secret_directory: &str,
    control_endpoint: &str,
    realtime_endpoint: Option<&str>,
    bulk_endpoint: Option<&str>,
    remote_shell: &[OsString],
) -> Result<String, String> {
    let directory = powershell_quote(secret_directory);
    let control_endpoint = powershell_quote(control_endpoint);
    let media_environment = realtime_endpoint
        .zip(bulk_endpoint)
        .map(|(realtime, bulk)| {
            let realtime = powershell_quote(realtime);
            let bulk = powershell_quote(bulk);
            format!("$env:VIVID_ENDPOINT_REALTIME={realtime}; $env:VIVID_ENDPOINT_BULK={bulk}; ")
        })
        .unwrap_or_default();
    let launch = if remote_shell.is_empty() {
        "$shell=(Get-ItemProperty -LiteralPath 'HKLM:\\SOFTWARE\\OpenSSH' -Name DefaultShell \
         -ErrorAction SilentlyContinue).DefaultShell; if ([string]::IsNullOrWhiteSpace($shell)) { \
         $shell=$env:COMSPEC }; & $shell"
            .to_owned()
    } else {
        let arguments = remote_shell
            .iter()
            .map(|argument| {
                argument
                    .to_str()
                    .map(powershell_quote)
                    .ok_or_else(|| "remote shell arguments must be valid UTF-8".to_owned())
            })
            .collect::<Result<Vec<_>, _>>()?;
        format!("& {}", arguments.join(" "))
    };
    Ok(format!(
        "$ErrorActionPreference='Stop'; $directory=Join-Path ([IO.Path]::GetTempPath()) \
         {directory}; $path=Join-Path $directory 'root.secret'; try {{ \
         $secret=[IO.File]::ReadAllText($path) }} finally {{ Remove-Item -LiteralPath $path \
         -Force -ErrorAction SilentlyContinue }}; if ([string]::IsNullOrEmpty($secret)) {{ throw \
         'empty Vivid root secret' }}; $env:VIVID_ROOT_SECRET=$secret; $secret=$null; \
         $env:VIVID_REMOTE='1'; $env:VIVID_ANCHOR_TRANSPORT='conpty'; \
         $env:VIVID_ENDPOINT_CONTROL={control_endpoint}; {media_environment}{launch}; exit \
         $LASTEXITCODE"
    ))
}

fn powershell_encoded_command(script: &str) -> OsString {
    let bytes = script.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    OsString::from(format!(
        "powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {encoded}"
    ))
}

fn powershell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn local_forward_target(endpoint: &str) -> Result<String, String> {
    if let Some(local_socket) = endpoint.strip_prefix("unix:") {
        if !Path::new(local_socket).is_absolute() {
            return Err(format!(
                "VIVID_ENDPOINT_CONTROL socket path is not absolute: {local_socket}"
            ));
        }
        if local_socket.contains(':') {
            return Err("VIVID_ENDPOINT_CONTROL socket path contains ':' and cannot be forwarded \
                        by OpenSSH"
                .into());
        }
        return Ok(local_socket.to_owned());
    }
    if let Some(address) = endpoint.strip_prefix("tcp:") {
        let address: SocketAddr = address.parse().map_err(|_| {
            format!("VIVID_ENDPOINT_CONTROL contains an invalid TCP address: {address}")
        })?;
        if address.ip() != IpAddr::V4(std::net::Ipv4Addr::LOCALHOST) {
            return Err("VIVID_ENDPOINT_CONTROL TCP address is not IPv4 loopback".into());
        }
        return Ok(format!("127.0.0.1:{}", address.port()));
    }
    Err(format!("expected a unix: or loopback tcp: VIVID_ENDPOINT_CONTROL, got {endpoint}"))
}

fn cleanup_remote_paths(
    credential_broker: &CredentialBroker,
    ssh: &OsStr,
    built: &BuiltSshArguments,
    remote_platform: RemotePlatform,
) -> Result<(), String> {
    let mut arguments = built.setup[..built.setup.len().saturating_sub(1)].to_vec();
    arguments.push(cleanup_remote_command(&built.remote_directory, remote_platform));
    credential_broker
        .command(ssh, "cleanup")
        .args(arguments)
        .status()
        .map(|_| ())
        .map_err(|error| format!("could not clean remote Vivid paths: {error}"))
}

fn cleanup_remote_command(directory: &str, remote_platform: RemotePlatform) -> OsString {
    match remote_platform {
        RemotePlatform::Posix => posix_cleanup(directory).into(),
        RemotePlatform::Windows => {
            let directory = powershell_quote(directory);
            powershell_encoded_command(&format!(
                "$directory=Join-Path ([IO.Path]::GetTempPath()) {directory}; Remove-Item \
                 -LiteralPath $directory -Recurse -Force -ErrorAction SilentlyContinue"
            ))
        },
    }
}

// Only remove entries we own; never recursively delete a directory supplied by a peer.
fn posix_cleanup(directory: &str) -> String {
    let dir = shell_quote(directory);
    format!(
        "rm -f {dir}/credentials {dir}/control.sock {dir}/realtime.sock {dir}/bulk.sock \
         {dir}/keyboard.sock; if test -d {dir}; then rmdir {dir}; fi"
    )
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invocation(connection: &[&str], remote_shell: &[&str]) -> SshInvocation {
        SshInvocation {
            keyboard_endpoint: None,
            input_helper: None,
            connection: connection.iter().map(OsString::from).collect(),
            remote_shell: remote_shell.iter().map(OsString::from).collect(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn platform_probe_detects_posix_and_preserves_single_command_fallback() {
        use std::os::unix::fs::PermissionsExt as _;

        let broker = CredentialBroker::new(std::process::id(), 33).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let shell = r#"PATH="$1:/bin" exec /bin/sh -c "$2""#;
        let connection =
            ["-c".into(), shell.into(), "ssh".into(), directory.path().as_os_str().into()];
        assert_eq!(
            detect_remote_platform(&broker, OsStr::new("/bin/sh"), &connection).unwrap(),
            RemotePlatform::Posix
        );
        let cmd = directory.path().join("cmd.exe");
        std::fs::write(&cmd, "#!/bin/sh\n[ \"$*\" = '/d /c exit 0' ]\n").unwrap();
        std::fs::set_permissions(&cmd, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            detect_remote_platform(&broker, OsStr::new("/bin/sh"), &connection).unwrap(),
            RemotePlatform::Windows
        );
        let calls = directory.path().join("calls");
        let legacy_ssh = r#"
            printf '%s\n' "$2" >> "$1"
            case "$2" in
                "cmd.exe /d /c exit 23") exit 23 ;;
                *) exit 0 ;;
            esac
        "#;
        let connection =
            vec!["-c".into(), legacy_ssh.into(), "ssh".into(), calls.as_os_str().into()];
        assert_eq!(
            detect_remote_platform(&broker, OsStr::new("/bin/sh"), &connection).unwrap(),
            RemotePlatform::Windows
        );
        assert_eq!(
            std::fs::read_to_string(calls).unwrap().lines().collect::<Vec<_>>(),
            [PLATFORM_PROBE, "cmd.exe /d /c exit 23"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn media_forwards_start_together_and_retire_on_readiness_failure() {
        let broker = CredentialBroker::new(std::process::id(), 32).unwrap();
        for good_marker in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let realtime = directory.path().join("realtime");
            let bulk = directory.path().join("bulk");
            let script = r#"
                printf '%s' "$$" > "$1"
                tries=0
                while [ ! -s "$2" ]; do
                    tries=$((tries + 1))
                    [ "$tries" -lt 100 ] || exit 1
                    sleep 0.02
                done
                printf '%s' "$3"
                exec /bin/cat >/dev/null
            "#;
            let forward = |lane, own: &Path, other: &Path, marker, reply: &str| MediaForward {
                lane,
                arguments: vec![
                    "-c".into(),
                    script.into(),
                    lane.into(),
                    own.into(),
                    other.into(),
                    reply.into(),
                ],
                ready_marker: marker,
            };
            let reply = if good_marker { "VIVID-REAL-READY" } else { "wrong-lane-ready" };
            let result = start_media_forwards(
                &broker,
                OsStr::new("/bin/sh"),
                vec![
                    forward("realtime", &realtime, &bulk, REALTIME_READY, reply),
                    forward("bulk", &bulk, &realtime, BULK_READY, "VIVID-BULK-READY"),
                ],
            );
            if good_marker {
                assert_eq!(result.unwrap().len(), 2);
            } else {
                assert_eq!(
                    result.err().unwrap(),
                    "separate realtime transport returned an invalid readiness marker"
                );
            }
            for path in [&realtime, &bulk] {
                let pid = std::fs::read_to_string(path).unwrap();
                let alive =
                    std::process::Command::new("/bin/kill").args(["-0", &pid]).output().unwrap();
                assert!(!alive.status.success(), "media child {pid} is still alive");
            }
        }
    }

    #[test]
    fn helper_pipe_is_explicit_and_does_not_request_an_openssh_pty() {
        let target = "/tmp/local-control.sock".to_owned();
        let argv = ["-p", "3333", "-t", "user@host"];
        let mut opted_in = invocation(&argv, &["app", "arg with space"]);
        opted_in.input_helper = Some("/tmp/p04 test/vvssh".into());
        let opted_in =
            build_posix_ssh_arguments(opted_in, target.clone(), 12, 34, false, false).unwrap();
        assert_eq!(opted_in.interactive.first().unwrap(), "-T");
        assert_eq!(opted_in.interactive.iter().rev().nth(2).unwrap(), "-T");
        assert!(
            opted_in
                .interactive
                .last()
                .unwrap()
                .to_string_lossy()
                .contains("--__terminal-input-helper")
        );
        let fallback =
            build_posix_ssh_arguments(invocation(&argv, &[]), target, 12, 34, false, false)
                .unwrap();
        assert_eq!(fallback.interactive.first().unwrap(), "-tt");
        assert!(fallback.media.is_empty());
        assert!(
            fallback.interactive.iter().any(|argument| argument
                == "/tmp/vvssh-12-34/control.sock:/tmp/local-control.sock")
        );
        assert!(
            !fallback
                .interactive
                .last()
                .unwrap()
                .to_string_lossy()
                .contains("--__terminal-input-helper")
        );
    }

    #[test]
    fn typed_shared_mode_forwards_vivid_and_user_ports_on_one_peer_connection() {
        let mut invocation = invocation(
            &[
                "-p",
                "3333",
                "-S",
                "/tmp/existing-master",
                "-L",
                "12345:localhost:12346",
                "--",
                "host",
            ],
            &[],
        );
        invocation.input_helper = Some("vvssh".into());
        let built =
            build_posix_ssh_arguments(invocation, "/tmp/local.sock".into(), 12, 34, false, true)
                .unwrap();
        let [forward] = built.media.as_slice() else {
            panic!("shared mode must use one Vivid forward");
        };
        assert_eq!(forward.lane, "shared-vivid");
        assert_eq!(forward.ready_marker, SHARED_VIVID_READY);
        assert!(forward.arguments.iter().any(|argument| argument == "12345:localhost:12346"));
        assert!(
            forward
                .arguments
                .iter()
                .any(|argument| { argument == "/tmp/vvssh-12-34/control.sock:/tmp/local.sock" })
        );
        assert!(!forward.arguments.iter().any(|argument| argument == "ClearAllForwardings=yes"));

        assert!(built.interactive.iter().any(|argument| argument == "ClearAllForwardings=yes"));
        assert!(!built.interactive.iter().any(|argument| argument == "-R"));
        let command = built.interactive.last().unwrap().to_string_lossy();
        assert!(command.contains("VIVID_ENDPOINT_CONTROL="));
        assert!(!command.contains("VIVID_ENDPOINT_BULK="));
        assert!(!command.contains("VIVID_ENDPOINT_REALTIME="));
        let terminal_end = ["-S", "none", "-T", "--", "host"].map(OsString::from);
        assert!(built.interactive[..built.interactive.len() - 1].ends_with(&terminal_end));
        let forward_end = ["-T", "-S", "none", "--", "host"].map(OsString::from);
        assert!(forward.arguments[..forward.arguments.len() - 1].ends_with(&forward_end));
    }

    #[cfg(unix)]
    fn decoded_powershell_script(command: &OsStr) -> String {
        let command = command.to_string_lossy();
        let encoded = command.split_whitespace().last().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD.decode(encoded).unwrap();
        let utf16 = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
            .collect::<Vec<_>>();
        String::from_utf16(&utf16).unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn builds_private_stream_local_forward() {
        let built = build_ssh_arguments(
            invocation(&["-p", "2222", "user@host"], &[]),
            "unix:/private/tmp/vivido/endpoint.sock",
            42,
            99,
            false,
            true,
            RemotePlatform::Posix,
        )
        .unwrap();
        let arguments =
            built.interactive.iter().map(|argument| argument.to_string_lossy()).collect::<Vec<_>>();

        assert_eq!(arguments[0], "-tt");
        assert!(arguments.contains(&"ExitOnForwardFailure=yes".into()));
        assert!(arguments.contains(&"StreamLocalBindMask=0177".into()));
        assert!(arguments.contains(&"StreamLocalBindUnlink=yes".into()));
        assert!(
            arguments.contains(
                &"/tmp/vvssh-42-99/control.sock:/private/tmp/vivido/endpoint.sock".into()
            )
        );
        let command_index = arguments.len() - 1;
        assert_eq!(&arguments[command_index - 3..command_index], &["-p", "2222", "user@host"]);
        let command = &arguments[command_index];
        assert!(command.contains(&format!("{}/credentials", built.remote_directory)));
        assert!(command.contains("VIVID_ROOT_SECRET"));
        assert!(command.contains("VIVID_ENDPOINT_CONTROL"));
        assert!(!command.contains("VIVID_ANCHOR_TRANSPORT"));
        assert!(!arguments.iter().any(|argument| argument.contains("0123abcd")));
    }

    #[test]
    fn keyboard_ssh_keeps_provisioning_and_application_off_a_forced_pty() {
        let mut request = invocation(&["-t", "--", "host"], &["editor"]);
        request.keyboard_endpoint = Some("/tmp/owner-private/local.sock".into());
        let built = build_ssh_arguments(
            request,
            "tcp:127.0.0.1:8888",
            42,
            99,
            false,
            false,
            RemotePlatform::Posix,
        )
        .unwrap();
        for command in [&built.setup, &built.interactive] {
            assert_eq!(
                &command[command.len() - 5..command.len() - 1],
                &["-t", "-T", "--", "host"].map(OsString::from)
            );
        }
        assert!(built.setup.last().unwrap().to_string_lossy().contains("umask 077 && mkdir"));
        assert!(
            built
                .interactive
                .contains(&"/tmp/vvkb-42-99/keyboard.sock:/tmp/owner-private/local.sock".into())
        );
        let launch = built.interactive.last().unwrap().to_string_lossy();
        assert!(launch.contains("read -r VIVID_GUI_KEYBOARD_OWNER"));
        assert!(!launch.contains("VIVID_GUI_IME_OWNER"));
    }

    #[test]
    fn builds_posix_forward_to_local_windows_loopback_destination() {
        let built = build_ssh_arguments(
            invocation(&["host"], &[]),
            "tcp:127.0.0.1:1234",
            1,
            2,
            false,
            true,
            RemotePlatform::Posix,
        )
        .unwrap();
        let arguments =
            built.interactive.iter().map(|argument| argument.to_string_lossy()).collect::<Vec<_>>();
        assert!(arguments.contains(&"/tmp/vvssh-1-2/control.sock:127.0.0.1:1234".into()));
        assert!(arguments.last().unwrap().contains("VIVID_REMOTE=1"));
        #[cfg(windows)]
        assert!(arguments.last().unwrap().contains("VIVID_ANCHOR_TRANSPORT=conpty"));
    }

    #[test]
    fn idle_interactive_connections_have_keepalives_in_every_transport_mode() {
        for platform in [RemotePlatform::Posix, RemotePlatform::Windows] {
            for separate_media in [false, true] {
                let built = build_ssh_arguments(
                    invocation(&["home"], &[]),
                    "tcp:127.0.0.1:1234",
                    1,
                    2,
                    separate_media,
                    false,
                    platform,
                )
                .unwrap();
                let destination = built.interactive.iter().position(|arg| arg == "home").unwrap();
                for setting in ["ServerAliveInterval=15", "ServerAliveCountMax=3"] {
                    assert!(
                        built.interactive[..destination]
                            .windows(2)
                            .any(|pair| pair[0] == "-o" && pair[1] == setting),
                        "missing {setting} for {platform:?} (separate media: {separate_media})",
                    );
                }
            }
        }
    }

    #[test]
    fn rejects_non_loopback_tcp_endpoints() {
        let error = build_ssh_arguments(
            invocation(&["host"], &[]),
            "tcp:192.0.2.1:1234",
            1,
            2,
            false,
            true,
            RemotePlatform::Posix,
        )
        .unwrap_err();
        assert!(error.contains("not IPv4 loopback"));
    }

    #[test]
    fn quotes_remote_environment_values() {
        assert_eq!(shell_quote("abc'def"), "'abc'\\''def'");
    }

    #[test]
    fn recognizes_help_arguments() {
        assert!(matches_argument(OsStr::new("-h"), &["-h", "--help"]));
        assert!(matches_argument(OsStr::new("--help"), &["-h", "--help"]));
        assert!(!matches_argument(OsStr::new("host"), &["-h", "--help"]));
    }

    #[test]
    fn parses_destination_and_optional_remote_shell_like_ssh() {
        assert!(parse_ssh_invocation(Vec::new()).is_err());
        assert!(parse_ssh_invocation(vec![OsString::from("-v")]).is_err());

        let parsed = parse_ssh_invocation(
            ["-p", "2222", "wensh@host", "pwsh.exe", "-Login"]
                .into_iter()
                .map(OsString::from)
                .collect(),
        )
        .unwrap();
        assert_eq!(
            parsed.connection,
            [OsString::from("-p"), OsString::from("2222"), OsString::from("wensh@host")]
        );
        assert_eq!(parsed.remote_shell, [OsString::from("pwsh.exe"), OsString::from("-Login")]);
    }

    #[test]
    fn posix_realtime_and_bulk_use_distinct_ssh_transports() {
        let built = build_ssh_arguments(
            invocation(&["user@host"], &[]),
            "tcp:127.0.0.1:4321",
            7,
            9,
            true,
            true,
            RemotePlatform::Posix,
        )
        .unwrap();
        let command = built.interactive.last().unwrap().to_string_lossy();
        assert!(command.contains("VIVID_ENDPOINT_BULK='unix:"));
        assert!(command.contains("VIVID_ENDPOINT_REALTIME='unix:"));
        assert_eq!(built.media.len(), 2);
        let realtime = &built.media[0];
        let bulk = &built.media[1];
        assert_eq!(realtime.lane, "realtime");
        assert_eq!(bulk.lane, "bulk");
        for forward in &built.media {
            assert!(forward.arguments.iter().any(|argument| argument == "ControlMaster=no"));
            assert!(forward.arguments.windows(2).any(|pair| pair == ["-S", "none"]));
            assert!(forward.arguments.iter().any(|argument| {
                argument
                    .to_string_lossy()
                    .contains(&format!("/tmp/vvssh-7-9/{}.sock:", forward.lane))
            }));
        }
        assert!(realtime.arguments.last().unwrap().to_string_lossy().contains("VIVID-REAL-READY"));
        assert!(bulk.arguments.last().unwrap().to_string_lossy().contains("VIVID-BULK-READY"));
    }

    #[test]
    fn user_control_socket_is_kept_for_login_and_overridden_on_media_lanes() {
        let connection = ["-p", "2222", "-S", "/tmp/user-control", "--", "host"];
        for platform in [RemotePlatform::Posix, RemotePlatform::Windows] {
            let built = build_ssh_arguments(
                invocation(&connection, &[]),
                "tcp:127.0.0.1:4321",
                7,
                9,
                true,
                false,
                platform,
            )
            .unwrap();
            assert_eq!(&built.setup[..connection.len()], &connection);
            let login = &built.interactive[built.interactive.len() - connection.len() - 1..];
            assert_eq!(&login[..connection.len()], &connection);
            for forward in built.media {
                let suffix = &forward.arguments[forward.arguments.len() - 7..];
                assert_eq!(&suffix[..6], ["-S", "/tmp/user-control", "-S", "none", "--", "host"]);
            }
        }
    }

    #[test]
    fn separate_media_is_default_and_shared_transport_is_an_explicit_opt_out() {
        let mut default = vec![OsString::from("host")];
        assert!(take_media_transport_flags(&mut default).unwrap());
        assert_eq!(default, [OsString::from("host")]);

        let mut shared = vec![OsString::from("--shared-media-transport"), OsString::from("host")];
        assert!(!take_media_transport_flags(&mut shared).unwrap());
        assert_eq!(shared, [OsString::from("host")]);

        let mut conflicting = vec![
            OsString::from("--shared-media-transport"),
            OsString::from("--separate-media-transport"),
            OsString::from("host"),
        ];
        assert!(take_media_transport_flags(&mut conflicting).is_err());
    }

    #[test]
    fn receiver_is_backgrounded_before_exec_and_can_be_disabled() {
        let enabled = build_ssh_arguments(
            invocation(&["host"], &[]),
            "tcp:127.0.0.1:4321",
            7,
            9,
            false,
            true,
            RemotePlatform::Posix,
        )
        .unwrap();
        let command = enabled.interactive.last().unwrap().to_string_lossy();
        assert!(
            command
                .contains("vvreceive --shell-pid $$ --signal-ready </dev/null >/dev/null 2>&1 &")
        );
        assert!(command.contains("trap '\\''_vvreceive_ready=1'\\'' USR1"));
        assert!(command.contains("exec \"$SHELL\" -l"));

        let disabled = build_ssh_arguments(
            invocation(&["host"], &[]),
            "tcp:127.0.0.1:4321",
            7,
            9,
            false,
            false,
            RemotePlatform::Posix,
        )
        .unwrap();
        assert!(!disabled.interactive.last().unwrap().to_string_lossy().contains("vvreceive"));

        let mut arguments = vec![OsString::from("--no-receive-drops"), OsString::from("host")];
        assert!(!take_receive_drop_flag(&mut arguments));
        assert_eq!(arguments, [OsString::from("host")]);
    }

    #[test]
    fn remote_shell_falls_back_when_vivido_terminfo_is_unavailable() {
        let built = build_ssh_arguments(
            invocation(&["host"], &[]),
            "tcp:127.0.0.1:4321",
            7,
            9,
            false,
            false,
            RemotePlatform::Posix,
        )
        .unwrap();
        let command = built.interactive.last().unwrap().to_string_lossy();
        assert!(command.contains("case \"${TERM-}\" in vivido|vivido-direct)"));
        assert!(command.contains("infocmp \"$TERM\""));
        assert!(command.contains("TERM=xterm-256color; export TERM"));
    }

    #[cfg(unix)]
    #[test]
    fn windows_server_uses_loopback_tcp_forward_and_powershell_bootstrap() {
        let built = build_ssh_arguments(
            invocation(&["wensh@192.168.2.246"], &["pwsh.exe"]),
            "unix:/private/tmp/vivido/endpoint.sock",
            42,
            99,
            true,
            true,
            RemotePlatform::Windows,
        )
        .unwrap();
        let (control_port, realtime_port, bulk_port) = windows_remote_ports(42, 99);
        assert_ne!(control_port, realtime_port);
        assert_ne!(control_port, bulk_port);
        assert_ne!(realtime_port, bulk_port);

        assert!(built.interactive.iter().any(|argument| {
            argument
                .to_string_lossy()
                .contains(&format!("127.0.0.1:{control_port}:/private/tmp/vivido/endpoint.sock"))
        }));
        assert!(
            !built
                .interactive
                .iter()
                .any(|argument| { argument.to_string_lossy().contains("StreamLocalBind") })
        );
        let setup_script = decoded_powershell_script(built.setup.last().unwrap());
        assert!(setup_script.contains("icacls.exe"));
        assert!(setup_script.contains("/inheritance:r"));
        assert!(setup_script.contains("OpenStandardInput"));
        assert!(setup_script.contains(&built.remote_directory));

        let login_script = decoded_powershell_script(built.interactive.last().unwrap());
        assert!(login_script.contains(&format!("tcp:127.0.0.1:{control_port}")));
        assert!(login_script.contains(&format!("tcp:127.0.0.1:{realtime_port}")));
        assert!(login_script.contains(&format!("tcp:127.0.0.1:{bulk_port}")));
        assert!(login_script.contains("$env:VIVID_ROOT_SECRET=$secret"));
        assert!(login_script.contains("$env:VIVID_ANCHOR_TRANSPORT='conpty'"));
        assert!(login_script.contains("& 'pwsh.exe'"));
        assert!(!login_script.contains("0123abcd"));

        assert_eq!(built.media.len(), 2);
        let realtime = &built.media[0];
        let bulk = &built.media[1];
        assert!(realtime.arguments.iter().any(|argument| {
            argument
                .to_string_lossy()
                .contains(&format!("127.0.0.1:{realtime_port}:/private/tmp/vivido/endpoint.sock"))
        }));
        assert!(bulk.arguments.iter().any(|argument| {
            argument
                .to_string_lossy()
                .contains(&format!("127.0.0.1:{bulk_port}:/private/tmp/vivido/endpoint.sock"))
        }));
        let realtime_script = decoded_powershell_script(realtime.arguments.last().unwrap());
        assert!(realtime_script.contains("VIVID-REAL-READY"));
        assert!(realtime_script.contains("Sleep([Threading.Timeout]::Infinite)"));
        assert!(!realtime_script.contains("OpenStandardInput"));
        let bulk_script = decoded_powershell_script(bulk.arguments.last().unwrap());
        assert!(bulk_script.contains("VIVID-BULK-READY"));
        assert!(bulk_script.contains("Sleep([Threading.Timeout]::Infinite)"));
        assert!(!bulk_script.contains("OpenStandardInput"));
    }

    #[test]
    fn remote_shell_arguments_are_quoted_for_each_platform() {
        assert_eq!(
            posix_login_shell(&[OsString::from("fish"), OsString::from("a'b")]).unwrap(),
            "exec 'fish' 'a'\\''b'"
        );
        assert_eq!(powershell_quote("a'b"), "'a''b'");
    }
}
