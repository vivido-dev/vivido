//! Bounded OSC 7/9/99/133 parsing and desktop-notification lifecycle management.

use std::collections::{HashMap, VecDeque};
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as BASE64, STANDARD_NO_PAD as BASE64_NO_PAD};
use log::warn;
use memchr::{memchr, memchr2};

use crate::event::{EventProxy, EventType};
use crate::terminal::event::Notify;
use crate::terminal::vvte::Perform;

const MAX_OSC_BYTES: usize = 8 * 1024;
const MAX_PLAIN_PAYLOAD_BYTES: usize = 2 * 1024;
const MAX_ENCODED_PAYLOAD_BYTES: usize = 4 * 1024;
const MAX_ASSEMBLED_BYTES: usize = 16 * 1024;
const MAX_IDENTIFIER_BYTES: usize = 128;
const MAX_PENDING: usize = 64;
const WORKER_QUEUE_CAPACITY: usize = 64;
const TASK_QUEUE_CAPACITY: usize = 4;
const ASSEMBLY_TIMEOUT: Duration = Duration::from_secs(30);
const RATE_BURST: f64 = 5.;
const RATE_REFILL_PER_SECOND: f64 = 1.;

/// One complete, bounded notification escape observed in the PTY stream.
#[derive(Clone, Debug)]
pub enum OscNotification {
    Legacy(String),
    /// `OSC 777;notify`, with a separate title and body.
    Titled {
        title: String,
        body: String,
    },
    Kitty(KittyNotification),
}

/// One complete, bounded OSC sequence `vvte` does not dispatch itself.
#[derive(Clone, Debug)]
pub(crate) enum OscMessage {
    Notification(OscNotification),
    WorkingDirectory(OscWorkingDirectory),
    #[cfg(test)]
    ShellIntegration(ShellIntegrationMarker),
    Progress(ProgressReport),
}

/// One ConEmu `OSC 9;4;<state>[;<percent>]` progress report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProgressReport {
    pub state: ProgressState,
    /// Percent complete, clamped to `0..=100`. Absent when the report carried none.
    pub percent: Option<u8>,
}

/// The state field of an `OSC 9;4` progress report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgressState {
    /// `0`: remove the progress indicator.
    Remove,
    /// `1`: normal determinate progress.
    Normal,
    /// `2`: the operation failed.
    Error,
    /// `3`: busy, with no known completion.
    Indeterminate,
    /// `4`: the operation is paused.
    Paused,
}

/// One FinalTerm/FTCS `OSC 133` shell-lifecycle marker.
///
/// Payloads stay tiny (`133;A`, `133;D;0`), so capturing them costs nothing beyond the
/// terminator scan every other OSC body pays. Markers from a shell that never emits them
/// simply never arrive, and waiting on them times out rather than guessing.
///
/// Every marker may carry `;key=value` options (`aid`, `cl`, `k`, `redraw`, `click_events`, …);
/// none of them change the lifecycle, so they are accepted and ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellIntegrationMarker {
    /// `133;A`, `133;N`, or `133;P`: the shell is drawing a prompt, or one line of it.
    PromptStart,
    /// `133;B` or `133;I`: the prompt ended and the user's input begins; no command runs yet.
    InputStart,
    /// `133;C`: input ended; the command runs and its output begins.
    CommandOutputStart,
    /// `133;D[;<exit>]`: the command finished, optionally with an exit code.
    CommandFinished { exit_code: Option<i32> },
}

/// A parsed OSC 7 `file://host/path` report; the consumer validates the host.
///
/// The body is bounded by [`MAX_OSC_BYTES`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OscWorkingDirectory {
    pub(crate) host: String,
    pub(crate) path: String,
}

#[derive(Clone, Debug)]
pub struct KittyNotification {
    id: Option<String>,
    payload: Payload,
    done: bool,
    focus: Option<bool>,
    occasion: Option<Occasion>,
    urgency: Option<Urgency>,
    expiry: Option<Expiry>,
    sound: Option<Sound>,
}

#[derive(Clone, Debug)]
enum Payload {
    Title(String),
    Body(String),
    Close,
    Query,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Default)]
enum Occasion {
    #[default]
    Always,
    Unfocused,
    Invisible,
}

#[derive(Clone, Copy, Debug, Default)]
enum Urgency {
    Low,
    #[default]
    Normal,
    Critical,
}

#[derive(Clone, Copy, Debug, Default)]
enum Expiry {
    #[default]
    Default,
    Never,
    Milliseconds(u32),
}

#[derive(Clone, Copy, Debug, Default)]
enum Sound {
    #[default]
    System,
    Silent,
}

/// A second VTE parser confirms that a captured `ESC ]` sequence is a real top-level OSC.
///
/// The raw capture is necessary because VTE intentionally exposes at most sixteen semicolon
/// parameters, while notification bodies are arbitrary plain text and may contain more.
///
/// Both machines only ever disagree about a delimited body, so the confirming parser replays one
/// completed body at a time rather than reading every byte that crosses the PTY.
#[derive(Default)]
pub(crate) struct OscNotificationParser {
    parser: vvte::Parser<8193>,
    capture: OscCapture,
}

impl OscNotificationParser {
    /// Whether the capture scanner is awaiting an OSC terminator.
    ///
    /// This is only a read-coalescing hint; it never controls terminal dispatch.
    #[cfg(target_os = "macos")]
    pub(crate) fn has_pending_osc(&self) -> bool {
        matches!(self.capture.state, CaptureState::Osc { .. })
    }

    pub(crate) fn advance(&mut self, bytes: &[u8]) -> Vec<OscMessage> {
        let mut messages = Vec::new();
        let mut rest = bytes;

        while !rest.is_empty() {
            // Scan inert runs without changing the bytewise capture's boundaries. Non-OSC
            // strings only care about ESC; discarded OSC bodies also recognize BEL.
            let next = match self.capture.state {
                CaptureState::Ground | CaptureState::OtherString { escape: false } => {
                    memchr(0x1b, rest)
                },
                CaptureState::Osc { discarding: true, escape: false, .. } => {
                    memchr2(0x07, 0x1b, rest)
                },
                _ => Some(0),
            };
            let Some(index) = next else { break };
            let byte = rest[index];
            rest = &rest[index + 1..];

            if let CaptureObservation::Complete(Some(raw)) = self.capture.advance(byte)
                && self.is_top_level_notification(&raw)
                && let Some(message) = parse_osc(&raw)
            {
                messages.push(message);
            }
        }

        messages
    }

    /// Confirm a captured body is a real top-level OSC whose first parameter is 7, 9, 99, 133, or 777.
    ///
    /// The body is bounded by [`MAX_OSC_BYTES`] and the parser is reset first, so one sequence can
    /// never leak a dispatch into the decision made about the next one.
    fn is_top_level_notification(&mut self, raw: &[u8]) -> bool {
        self.parser = vvte::Parser::default();
        let mut performer = OscDispatch::default();
        self.parser.advance(&mut performer, b"\x1b]");
        self.parser.advance(&mut performer, raw);
        self.parser.advance(&mut performer, b"\x07");
        performer.dispatched
    }
}

#[derive(Default)]
struct OscDispatch {
    dispatched: bool,
}

impl Perform for OscDispatch {
    fn osc_dispatch(&mut self, params: &[&[u8]], _bell_terminated: bool) {
        self.dispatched = params
            .first()
            .is_some_and(|param| matches!(*param, b"7" | b"9" | b"99" | b"133" | b"777"));
    }
}

#[derive(Default)]
struct OscCapture {
    state: CaptureState,
}

#[derive(Default)]
enum CaptureState {
    #[default]
    Ground,
    Escape,
    OtherString {
        escape: bool,
    },
    Osc {
        raw: Vec<u8>,
        escape: bool,
        discarding: bool,
    },
}

enum CaptureObservation {
    None,
    /// A string sequence ended. `Some` carries the body of an OSC still worth inspecting.
    Complete(Option<Vec<u8>>),
}

impl OscCapture {
    fn advance(&mut self, byte: u8) -> CaptureObservation {
        match &mut self.state {
            CaptureState::Ground => {
                if byte == b'\x1b' {
                    self.state = CaptureState::Escape;
                }
            },
            CaptureState::Escape => match byte {
                b']' => {
                    self.state = CaptureState::Osc {
                        raw: Vec::with_capacity(128),
                        escape: false,
                        discarding: false,
                    };
                },
                b'P' | b'_' | b'^' | b'X' => {
                    self.state = CaptureState::OtherString { escape: false };
                },
                b'\x1b' => (),
                _ => self.state = CaptureState::Ground,
            },
            CaptureState::OtherString { escape } => {
                if *escape && byte == b'\\' {
                    self.state = CaptureState::Ground;
                    return CaptureObservation::Complete(None);
                } else {
                    *escape = byte == b'\x1b';
                }
            },
            CaptureState::Osc { raw, escape, discarding } => {
                let complete = byte == b'\x07' || (*escape && byte == b'\\');
                if complete {
                    let raw = (!*discarding).then(|| std::mem::take(raw));
                    self.state = CaptureState::Ground;
                    return CaptureObservation::Complete(raw);
                }

                if *discarding {
                    *escape = byte == b'\x1b';
                    return CaptureObservation::None;
                }

                if *escape {
                    raw.push(b'\x1b');
                }
                *escape = byte == b'\x1b';
                if !*escape {
                    raw.push(byte);
                }

                // Only OSC 7, 9, 99, and 777 are captured. Stop retaining a body once it cannot be
                // one of them, so an unrelated sequence is scanned for its terminator rather
                // than buffered and re-parsed. Oversized bodies drop out the same way.
                if raw.len() > MAX_OSC_BYTES || !may_be_captured(raw) {
                    raw.clear();
                    *discarding = true;
                }
            },
        }

        CaptureObservation::None
    }
}

/// Whether a body captured so far can still turn out to be a captured OSC 7, 9, 99, 133, or 777
/// message.
///
/// This mirrors the prefixes [`parse_osc`] accepts, so discarding a body that fails it cannot
/// suppress a message that would otherwise have been produced.
fn may_be_captured(prefix: &[u8]) -> bool {
    let prefixes: &[&[u8]] = if cfg!(test) {
        &[b"7;", b"9;", b"99;", b"777;notify;", b"133;"]
    } else {
        &[b"7;", b"9;", b"99;", b"777;notify;"]
    };
    prefixes.iter().any(|candidate| {
        let shared = prefix.len().min(candidate.len());
        prefix[..shared] == candidate[..shared]
    })
}

fn parse_osc(raw: &[u8]) -> Option<OscMessage> {
    if let Some(url) = raw.strip_prefix(b"7;") {
        return parse_working_directory(url).map(OscMessage::WorkingDirectory);
    }

    if let Some(report) = raw.strip_prefix(b"9;4;") {
        return parse_progress(report).map(OscMessage::Progress);
    }

    if let Some(message) = raw.strip_prefix(b"9;") {
        return parse_legacy(message).map(OscNotification::Legacy).map(OscMessage::Notification);
    }

    if let Some(message) = raw.strip_prefix(b"777;notify;") {
        return parse_titled(message).map(OscMessage::Notification);
    }

    #[cfg(test)]
    if let Some(marker) = raw.strip_prefix(b"133;") {
        return parse_shell_integration(marker).map(OscMessage::ShellIntegration);
    }

    let rest = raw.strip_prefix(b"99;")?;
    let separator = rest.iter().position(|&byte| byte == b';')?;
    parse_kitty(&rest[..separator], &rest[separator + 1..])
        .map(OscNotification::Kitty)
        .map(OscMessage::Notification)
}

/// Parse one `OSC 9;4` progress report body (the bytes after `9;4;`).
///
/// The state is one digit. The percent is optional, decimal, and clamped to 100; a malformed one
/// rejects the whole report rather than guessing a value. Fields past the percent are ignored,
/// as ConEmu and Windows Terminal ignore them.
fn parse_progress(report: &[u8]) -> Option<ProgressReport> {
    let mut fields = report.split(|&byte| byte == b';');
    let state = match fields.next()? {
        b"0" => ProgressState::Remove,
        b"1" => ProgressState::Normal,
        b"2" => ProgressState::Error,
        b"3" => ProgressState::Indeterminate,
        b"4" => ProgressState::Paused,
        _ => return None,
    };
    let percent = match fields.next() {
        None | Some(b"") => None,
        Some(digits) if digits.len() <= 10 && digits.iter().all(u8::is_ascii_digit) => {
            let value = std::str::from_utf8(digits).ok()?.parse::<u64>().ok()?;
            Some(value.min(100) as u8)
        },
        Some(_) => return None,
    };
    Some(ProgressReport { state, percent })
}

/// Parse one `OSC 133` shell-lifecycle marker body (the bytes after `133;`).
///
/// Only the single-letter markers of the semantic-prompts proposal that move the shell lifecycle
/// are recognized; anything else — `L` fresh-line, an unknown letter, or a bare terminator with
/// no marker — is not shell integration and yields no message.
#[cfg(test)]
fn parse_shell_integration(marker: &[u8]) -> Option<ShellIntegrationMarker> {
    let mut fields = marker.split(|&byte| byte == b';');
    shell_integration_marker(fields.next()?, fields.next())
}

pub(crate) fn shell_integration_marker(
    kind: &[u8],
    argument: Option<&[u8]>,
) -> Option<ShellIntegrationMarker> {
    match kind {
        b"A" | b"N" | b"P" => Some(ShellIntegrationMarker::PromptStart),
        b"B" | b"I" => Some(ShellIntegrationMarker::InputStart),
        b"C" => Some(ShellIntegrationMarker::CommandOutputStart),
        b"D" => {
            // The exit code is the first field; options may follow it (`D;0;aid=7`) or stand in
            // for it (`D;aid=7`).
            let field = argument.filter(|field| !field.is_empty() && !field.contains(&b'='));
            let exit_code = match field {
                Some(field) => {
                    // A non-numeric code is malformed, not a finish without a code: a garbage
                    // exit code must never resolve `wait command-finish` as success.
                    Some(std::str::from_utf8(field).ok()?.parse::<i32>().ok()?)
                },
                None => None,
            };
            Some(ShellIntegrationMarker::CommandFinished { exit_code })
        },
        _ => None,
    }
}

/// Parse an OSC 7 `file://host/path` working-directory report.
///
/// Only the `file` scheme is accepted. The host ends at the first `/` after the prefix — an
/// empty one for `file:///path` — and a report without any `/` names no directory. The path is
/// percent-decoded and must decode to control-free UTF-8.
pub(crate) fn parse_working_directory(url: &[u8]) -> Option<OscWorkingDirectory> {
    if !is_escape_safe(url) {
        return None;
    }

    let (scheme, rest) = url.split_at_checked(b"file://".len())?;
    if !scheme.eq_ignore_ascii_case(b"file://") {
        return None;
    }
    let separator = rest.iter().position(|&byte| byte == b'/')?;
    let host = std::str::from_utf8(&rest[..separator]).ok()?;
    let valid_host =
        host.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte))
            || host
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .is_some_and(|host| host.parse::<std::net::Ipv6Addr>().is_ok());
    if !valid_host {
        return None;
    }

    let path = decode_file_path(std::str::from_utf8(&rest[separator..]).ok()?)?;
    Some(OscWorkingDirectory { host: host.to_ascii_lowercase(), path })
}

/// Decode a file URI path, rejecting malformed percent escapes and controls.
pub(crate) fn decode_file_path(encoded: &str) -> Option<String> {
    let mut bytes = encoded.as_bytes().iter().copied();
    while let Some(byte) = bytes.next() {
        match byte {
            b'?' | b'#' => return None,
            b'%' if !bytes.next().is_some_and(|b| b.is_ascii_hexdigit())
                || !bytes.next().is_some_and(|b| b.is_ascii_hexdigit()) =>
            {
                return None;
            },
            _ => (),
        }
    }
    let path = percent_encoding::percent_decode_str(encoded).decode_utf8().ok()?;
    (!path.chars().any(is_control)).then(|| path.into_owned())
}

fn parse_legacy(message: &[u8]) -> Option<String> {
    if message.len() > MAX_PLAIN_PAYLOAD_BYTES || !is_escape_safe(message) {
        return None;
    }

    // OSC 9 has incompatible numeric subfamilies. `9;4` progress is parsed before this; the rest
    // are not notifications either.
    if message.iter().position(|&byte| byte == b';').is_some_and(|separator| {
        let selector = &message[..separator];
        !selector.is_empty() && selector.iter().all(u8::is_ascii_digit)
    }) {
        return None;
    }

    String::from_utf8(message.to_vec()).ok()
}

/// Parse the `title;body` of an `OSC 777;notify` request.
///
/// The body may contain semicolons, and may be missing.
fn parse_titled(message: &[u8]) -> Option<OscNotification> {
    if message.len() > MAX_PLAIN_PAYLOAD_BYTES || !is_escape_safe(message) {
        return None;
    }
    let message = std::str::from_utf8(message).ok()?;
    let (title, body) = message.split_once(';').unwrap_or((message, ""));
    (!title.is_empty() || !body.is_empty())
        .then(|| OscNotification::Titled { title: title.to_owned(), body: body.to_owned() })
}

fn parse_kitty(metadata: &[u8], payload: &[u8]) -> Option<KittyNotification> {
    let mut id = None;
    let mut payload_type = b"title".as_slice();
    let mut done = true;
    let mut encoded = false;
    let mut focus = None;
    let mut occasion = None;
    let mut urgency = None;
    let mut expiry = None;
    let mut sound = None;

    for field in metadata.split(|&byte| byte == b':').filter(|field| !field.is_empty()) {
        let separator = field.iter().position(|&byte| byte == b'=')?;
        let (key, value) = (&field[..separator], &field[separator + 1..]);
        if key.len() != 1 || !key[0].is_ascii_alphabetic() || !valid_metadata_value(value) {
            return None;
        }

        match key[0] {
            b'i' => id = Some(parse_identifier(value)?),
            b'p' => payload_type = value,
            b'd' => done = parse_bool(value)?,
            b'e' => encoded = parse_bool(value)?,
            b'a' => {
                let mut requested_focus = true;
                for action in value.split(|&byte| byte == b',') {
                    match action {
                        b"focus" => requested_focus = true,
                        b"-focus" => requested_focus = false,
                        _ => (),
                    }
                }
                focus = Some(requested_focus);
            },
            b'o' => {
                occasion = Some(match value {
                    b"always" => Occasion::Always,
                    b"unfocused" => Occasion::Unfocused,
                    b"invisible" => Occasion::Invisible,
                    _ => return None,
                });
            },
            b'u' => {
                urgency = Some(match value {
                    b"0" => Urgency::Low,
                    b"1" => Urgency::Normal,
                    b"2" => Urgency::Critical,
                    _ => return None,
                });
            },
            b'w' => {
                let value = std::str::from_utf8(value).ok()?.parse::<i64>().ok()?;
                expiry = Some(if value == -1 {
                    Expiry::Default
                } else if value == 0 {
                    Expiry::Never
                } else if (1..=i32::MAX as i64).contains(&value) {
                    Expiry::Milliseconds(value as u32)
                } else {
                    return None;
                });
            },
            b's' => {
                let decoded = decode_base64(value)?;
                sound = Some(match decoded.as_slice() {
                    b"system" => Sound::System,
                    b"silent" => Sound::Silent,
                    _ => Sound::System,
                });
            },
            // Application/type/icon metadata and PTY callbacks are intentionally unsupported.
            _ => (),
        }
    }

    let payload = match payload_type {
        b"close" => Payload::Close,
        b"?" => Payload::Query,
        b"title" | b"body" => {
            let text = decode_payload(payload, encoded)?;
            if payload_type == b"title" { Payload::Title(text) } else { Payload::Body(text) }
        },
        _ => Payload::Unsupported,
    };

    Some(KittyNotification { id, payload, done, focus, occasion, urgency, expiry, sound })
}

fn parse_bool(value: &[u8]) -> Option<bool> {
    match value {
        b"0" => Some(false),
        b"1" => Some(true),
        _ => None,
    }
}

fn parse_identifier(value: &[u8]) -> Option<String> {
    if value.is_empty()
        || value.len() > MAX_IDENTIFIER_BYTES
        || !value.iter().all(|byte| byte.is_ascii_alphanumeric() || b"_-+.".contains(byte))
    {
        return None;
    }
    String::from_utf8(value.to_vec()).ok()
}

fn valid_metadata_value(value: &[u8]) -> bool {
    value
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || b"-_/+.,(){}[]*&^%$#@!`~?=".contains(byte))
}

fn decode_payload(payload: &[u8], encoded: bool) -> Option<String> {
    let decoded = if encoded {
        if payload.len() > MAX_ENCODED_PAYLOAD_BYTES {
            return None;
        }
        decode_base64(payload)?
    } else {
        if payload.len() > MAX_PLAIN_PAYLOAD_BYTES || !is_escape_safe(payload) {
            return None;
        }
        payload.to_vec()
    };

    if decoded.len() > MAX_PLAIN_PAYLOAD_BYTES {
        return None;
    }
    let text = String::from_utf8(decoded).ok()?;
    (!text.chars().any(is_control)).then_some(text)
}

fn decode_base64(encoded: &[u8]) -> Option<Vec<u8>> {
    BASE64.decode(encoded).or_else(|_| BASE64_NO_PAD.decode(encoded)).ok()
}

fn is_escape_safe(value: &[u8]) -> bool {
    std::str::from_utf8(value).is_ok_and(|text| !text.chars().any(is_control))
}

fn is_control(character: char) -> bool {
    matches!(character as u32, 0x00..=0x1f | 0x7f..=0x9f)
}

#[derive(Clone, Debug)]
struct Assembly {
    title: String,
    body: String,
    focus: bool,
    occasion: Occasion,
    urgency: Urgency,
    expiry: Expiry,
    sound: Sound,
    updated_at: Option<Instant>,
}

impl Default for Assembly {
    fn default() -> Self {
        Self {
            title: String::new(),
            body: String::new(),
            focus: true,
            occasion: Occasion::default(),
            urgency: Urgency::default(),
            expiry: Expiry::default(),
            sound: Sound::default(),
            updated_at: None,
        }
    }
}

impl Assembly {
    fn append(&mut self, payload: Payload) -> bool {
        let (is_title, text) = match payload {
            Payload::Title(text) => (true, text),
            Payload::Body(text) => (false, text),
            _ => return false,
        };
        if self.title.len() + self.body.len() + text.len() > MAX_ASSEMBLED_BYTES {
            return false;
        }
        if is_title {
            self.title.push_str(&text);
        } else {
            self.body.push_str(&text);
        }
        true
    }

    fn apply_options(&mut self, request: &KittyNotification) {
        if let Some(focus) = request.focus {
            self.focus = focus;
        }
        if let Some(occasion) = request.occasion {
            self.occasion = occasion;
        }
        if let Some(urgency) = request.urgency {
            self.urgency = urgency;
        }
        if let Some(expiry) = request.expiry {
            self.expiry = expiry;
        }
        if let Some(sound) = request.sound {
            self.sound = sound;
        }
        self.updated_at = Some(Instant::now());
    }

    fn display(mut self, id: Option<String>) -> Option<DesktopNotification> {
        if self.title.is_empty() {
            self.title = std::mem::take(&mut self.body);
        }
        if self.title.is_empty() {
            return None;
        }
        Some(DesktopNotification {
            id,
            title: self.title,
            body: self.body,
            focus: self.focus,
            urgency: self.urgency,
            expiry: self.expiry,
            sound: self.sound,
        })
    }
}

#[derive(Clone, Debug)]
struct DesktopNotification {
    id: Option<String>,
    title: String,
    body: String,
    focus: bool,
    urgency: Urgency,
    expiry: Expiry,
    sound: Sound,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowNotificationState {
    pub focused: bool,
    pub visible: bool,
    pub occluded: bool,
    pub headless: bool,
}

pub(crate) struct NotificationController {
    enabled: bool,
    can_focus: bool,
    pending: HashMap<String, Assembly>,
    worker: Box<dyn DesktopBackend>,
    limiter: RateLimiter,
}

impl NotificationController {
    pub(crate) fn new(enabled: bool, can_focus: bool, event_proxy: EventProxy) -> Self {
        Self {
            enabled,
            can_focus,
            pending: HashMap::new(),
            worker: Box::new(NotificationWorker::new(event_proxy)),
            limiter: RateLimiter::default(),
        }
    }

    #[cfg(test)]
    fn with_backend(enabled: bool, can_focus: bool, worker: Box<dyn DesktopBackend>) -> Self {
        Self {
            enabled,
            can_focus,
            pending: HashMap::new(),
            worker,
            limiter: RateLimiter::default(),
        }
    }

    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        if self.enabled && !enabled {
            self.pending.clear();
            self.worker.clear();
        }
        self.enabled = enabled;
    }

    /// Show a notification Vivido itself composed, such as a finished long command.
    ///
    /// Unlike program requests this answers the user's own configuration, so it does not consult
    /// the OSC allow-switch; it still shares the rate limiter, and clicking it focuses the window
    /// where the backend supports it.
    pub(crate) fn notify_local(&mut self, title: String, body: String) {
        if !self.limiter.take() {
            return;
        }
        self.worker.display(DesktopNotification {
            id: None,
            title,
            body,
            focus: self.can_focus,
            urgency: Urgency::Normal,
            expiry: Expiry::Default,
            sound: Sound::System,
        });
    }

    pub(crate) fn handle<N: Notify>(
        &mut self,
        notification: OscNotification,
        state: WindowNotificationState,
        notifier: &N,
    ) {
        if !self.enabled {
            return;
        }
        self.expire_pending();

        match notification {
            OscNotification::Legacy(title) => {
                let assembly = Assembly { title, ..Default::default() };
                self.submit(assembly, None, state);
            },
            OscNotification::Titled { title, body } => {
                self.submit(Assembly { title, body, ..Default::default() }, None, state);
            },
            OscNotification::Kitty(request) => self.handle_kitty(request, state, notifier),
        }
    }

    fn handle_kitty<N: Notify>(
        &mut self,
        request: KittyNotification,
        state: WindowNotificationState,
        notifier: &N,
    ) {
        match &request.payload {
            Payload::Query => {
                if let Err(error) = notifier.notify(self.query_response(request.id.as_deref())) {
                    warn!("Failed to send notification query response: {error}");
                }
                return;
            },
            Payload::Close => {
                if let Some(id) = request.id {
                    self.pending.remove(&id);
                    self.worker.close(id);
                }
                return;
            },
            Payload::Unsupported => return,
            Payload::Title(_) | Payload::Body(_) => (),
        }

        let Some(id) = request.id.clone() else {
            if !request.done {
                return;
            }
            let mut assembly = Assembly::default();
            assembly.apply_options(&request);
            if assembly.append(request.payload) {
                self.submit(assembly, None, state);
            }
            return;
        };

        if !self.pending.contains_key(&id)
            && self.pending.len() >= MAX_PENDING
            && let Some(oldest) = self
                .pending
                .iter()
                .min_by_key(|(_, value)| value.updated_at)
                .map(|(id, _)| id.clone())
        {
            self.pending.remove(&oldest);
        }

        let assembly = self.pending.entry(id.clone()).or_default();
        assembly.apply_options(&request);
        if !assembly.append(request.payload) {
            self.pending.remove(&id);
            return;
        }

        if request.done {
            let assembly = self.pending.remove(&id).unwrap();
            self.submit(assembly, Some(id), state);
        }
    }

    fn submit(&mut self, assembly: Assembly, id: Option<String>, state: WindowNotificationState) {
        if !occasion_matches(assembly.occasion, state) || !self.limiter.take() {
            return;
        }
        if let Some(mut notification) = assembly.display(id) {
            notification.focus &= self.can_focus;
            self.worker.display(notification);
        }
    }

    fn query_response(&self, id: Option<&str>) -> Vec<u8> {
        let capabilities = self.worker.capabilities();
        let mut fields = vec![
            if self.can_focus { "a=focus" } else { "" },
            "o=always,unfocused,invisible",
            if capabilities.update_close { "p=title,body,close" } else { "p=title,body" },
            if capabilities.sound { "s=system,silent" } else { "" },
            if capabilities.urgency { "u=0,1,2" } else { "" },
            if capabilities.expiry { "w=1" } else { "" },
        ];
        fields.retain(|field| !field.is_empty());
        format!("\x1b]99;i={}:p=?;{}\x1b\\", id.unwrap_or("0"), fields.join(":")).into_bytes()
    }

    fn expire_pending(&mut self) {
        let now = Instant::now();
        self.pending.retain(|_, assembly| {
            assembly
                .updated_at
                .is_some_and(|updated| now.duration_since(updated) < ASSEMBLY_TIMEOUT)
        });
    }
}

fn occasion_matches(occasion: Occasion, state: WindowNotificationState) -> bool {
    match occasion {
        Occasion::Always => true,
        Occasion::Unfocused => !state.focused,
        Occasion::Invisible => {
            !state.focused && (state.headless || !state.visible || state.occluded)
        },
    }
}

/// Title and body announcing one finished long command.
pub(crate) fn command_finished_text(
    exit_code: Option<i32>,
    duration: Duration,
) -> (String, String) {
    let title = match exit_code {
        None => "Command Finished",
        Some(0) => "Command Succeeded",
        Some(_) => "Command Failed",
    }
    .to_owned();
    let runtime = format_command_duration(duration);
    let body = match exit_code {
        None => format!("Command took {runtime}."),
        Some(code) => format!("Command took {runtime} and exited with code {code}."),
    };
    (title, body)
}

/// Compact runtime for a finished command: `900ms`, `7s`, `3m 4s`, `2h 5m`.
fn format_command_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs < 1 {
        return format!("{}ms", duration.as_millis());
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    let minutes = secs / 60;
    if minutes < 60 {
        let remainder = secs % 60;
        return if remainder == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m {remainder}s")
        };
    }
    let hours = minutes / 60;
    let remainder = minutes % 60;
    if remainder == 0 { format!("{hours}h") } else { format!("{hours}h {remainder}m") }
}

struct RateLimiter {
    tokens: f64,
    updated_at: Instant,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self { tokens: RATE_BURST, updated_at: Instant::now() }
    }
}

impl RateLimiter {
    fn take(&mut self) -> bool {
        let now = Instant::now();
        self.tokens = (self.tokens
            + now.duration_since(self.updated_at).as_secs_f64() * RATE_REFILL_PER_SECOND)
            .min(RATE_BURST);
        self.updated_at = now;
        if self.tokens < 1. {
            return false;
        }
        self.tokens -= 1.;
        true
    }
}

#[derive(Clone, Copy)]
struct BackendCapabilities {
    update_close: bool,
    urgency: bool,
    expiry: bool,
    sound: bool,
}

trait DesktopBackend {
    fn capabilities(&self) -> BackendCapabilities;
    fn display(&self, notification: DesktopNotification);
    fn close(&self, id: String);
    fn clear(&self);
}

struct NotificationWorker {
    sender: SyncSender<WorkerMessage>,
    thread: Option<JoinHandle<()>>,
}

impl NotificationWorker {
    fn new(event_proxy: EventProxy) -> Self {
        let (sender, receiver) = mpsc::sync_channel(WORKER_QUEUE_CAPACITY);
        let task_sender = sender.clone();
        let thread = std::thread::Builder::new()
            .name("desktop notifications".into())
            .spawn(move || worker_loop(receiver, task_sender, event_proxy))
            .ok();
        Self { sender, thread }
    }
}

impl DesktopBackend for NotificationWorker {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            update_close: cfg!(all(unix, not(target_os = "macos"))),
            urgency: true,
            expiry: cfg!(unix),
            sound: cfg!(unix),
        }
    }

    fn display(&self, notification: DesktopNotification) {
        let _ = self.sender.try_send(WorkerMessage::Display(notification));
    }

    fn close(&self, id: String) {
        let _ = self.sender.try_send(WorkerMessage::Close(id));
    }

    fn clear(&self) {
        let _ = self.sender.try_send(WorkerMessage::Clear);
    }
}

impl Drop for NotificationWorker {
    fn drop(&mut self) {
        match self.sender.try_send(WorkerMessage::Shutdown) {
            Ok(()) | Err(TrySendError::Disconnected(_)) => (),
            Err(TrySendError::Full(_)) => {
                // The receiver is still live and bounded; a blocking send is safe during teardown.
                let _ = self.sender.send(WorkerMessage::Shutdown);
            },
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

enum WorkerMessage {
    Display(DesktopNotification),
    Close(String),
    Clear,
    Done(u64),
    Shutdown,
}

enum TaskCommand {
    #[cfg(all(unix, not(target_os = "macos")))]
    Update(DesktopNotification),
    #[cfg(all(unix, not(target_os = "macos")))]
    Close,
}

struct LiveTask {
    id: Option<String>,
    #[cfg(all(unix, not(target_os = "macos")))]
    sender: async_channel::Sender<TaskCommand>,
}

fn worker_loop(
    receiver: mpsc::Receiver<WorkerMessage>,
    sender: SyncSender<WorkerMessage>,
    event_proxy: EventProxy,
) {
    let mut live = HashMap::<u64, LiveTask>::new();
    let mut by_id = HashMap::<String, u64>::new();
    let mut order = VecDeque::new();
    let mut next_token = 0u64;

    while let Ok(message) = receiver.recv() {
        match message {
            WorkerMessage::Display(notification) => {
                if let Some(token) = notification.id.as_ref().and_then(|id| by_id.get(id)).copied()
                    && let Some(task) = live.get(&token)
                    && try_update_task(task, notification.clone())
                {
                    continue;
                }

                while live.len() >= MAX_PENDING {
                    let Some(token) = order.pop_front() else { break };
                    remove_task(token, &mut live, &mut by_id, true);
                }

                next_token = next_token.wrapping_add(1);
                let token = next_token;
                let (task_sender, task_receiver) = async_channel::bounded(TASK_QUEUE_CAPACITY);
                #[cfg(any(target_os = "macos", windows))]
                let _ = task_sender;
                if let Some(id) = &notification.id {
                    by_id.insert(id.clone(), token);
                }
                live.insert(
                    token,
                    LiveTask {
                        id: notification.id.clone(),
                        #[cfg(all(unix, not(target_os = "macos")))]
                        sender: task_sender,
                    },
                );
                order.push_back(token);
                spawn_notification_task(
                    token,
                    notification,
                    task_receiver,
                    sender.clone(),
                    event_proxy.clone(),
                );
            },
            WorkerMessage::Close(id) => {
                if let Some(token) = by_id.remove(&id) {
                    remove_task(token, &mut live, &mut by_id, true);
                }
            },
            WorkerMessage::Clear => {
                for (_, task) in live.drain() {
                    close_task(&task);
                }
                by_id.clear();
                order.clear();
            },
            WorkerMessage::Done(token) => {
                remove_task(token, &mut live, &mut by_id, false);
                order.retain(|candidate| *candidate != token);
            },
            WorkerMessage::Shutdown => {
                for (_, task) in live.drain() {
                    close_task(&task);
                }
                break;
            },
        }
    }
}

fn remove_task(
    token: u64,
    live: &mut HashMap<u64, LiveTask>,
    by_id: &mut HashMap<String, u64>,
    close: bool,
) {
    if let Some(task) = live.remove(&token) {
        if let Some(id) = &task.id {
            by_id.remove(id);
        }
        if close {
            close_task(&task);
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn close_task(task: &LiveTask) {
    let _ = task.sender.send_blocking(TaskCommand::Close);
}

#[cfg(any(target_os = "macos", windows))]
fn close_task(_task: &LiveTask) {}

#[cfg(all(unix, not(target_os = "macos")))]
fn try_update_task(task: &LiveTask, notification: DesktopNotification) -> bool {
    task.sender.try_send(TaskCommand::Update(notification)).is_ok()
}

#[cfg(any(target_os = "macos", windows))]
fn try_update_task(_task: &LiveTask, _notification: DesktopNotification) -> bool {
    false
}

fn spawn_notification_task(
    token: u64,
    notification: DesktopNotification,
    receiver: async_channel::Receiver<TaskCommand>,
    worker: SyncSender<WorkerMessage>,
    event_proxy: EventProxy,
) {
    let _ = std::thread::Builder::new().name("desktop notification".into()).spawn(move || {
        run_notification_task(notification, receiver, event_proxy);
        let _ = worker.try_send(WorkerMessage::Done(token));
    });
}

#[cfg(all(unix, not(target_os = "macos")))]
fn run_notification_task(
    mut notification: DesktopNotification,
    receiver: async_channel::Receiver<TaskCommand>,
    event_proxy: EventProxy,
) {
    use futures_lite::future::{block_on, race};
    use notify_rust::NotificationResponse;

    let Ok(mut handle) = build_native_notification(&notification).show() else { return };

    block_on(async {
        loop {
            enum Outcome {
                Response(bool),
                Command(Option<TaskCommand>),
                Expired,
            }

            let focus = notification.focus;
            let response = async {
                let mut activated = false;
                handle
                    .wait_for_action_async(|response| {
                        activated = matches!(
                            response,
                            NotificationResponse::Default | NotificationResponse::Action(_)
                        );
                    })
                    .await;
                Outcome::Response(activated && focus)
            };
            let command = async { Outcome::Command(receiver.recv().await.ok()) };
            let expiry = async {
                match notification.expiry {
                    Expiry::Milliseconds(milliseconds) => {
                        futures_timer::Delay::new(Duration::from_millis(milliseconds.into())).await;
                    },
                    Expiry::Default | Expiry::Never => std::future::pending::<()>().await,
                }
                Outcome::Expired
            };

            match race(race(response, expiry), command).await {
                Outcome::Response(activate) => {
                    if activate {
                        event_proxy.send_event(EventType::NotificationActivated);
                    }
                    break;
                },
                Outcome::Command(Some(TaskCommand::Update(update))) => {
                    notification = update;
                    let native_id = handle.id();
                    let mut replacement = build_native_notification(&notification);
                    replacement.id(native_id);
                    *handle = replacement;
                    let _ = handle.update();
                },
                Outcome::Command(Some(TaskCommand::Close) | None) => {
                    handle.close();
                    break;
                },
                Outcome::Expired => {
                    handle.close();
                    break;
                },
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn run_notification_task(
    notification: DesktopNotification,
    _receiver: async_channel::Receiver<TaskCommand>,
    event_proxy: EventProxy,
) {
    if !desktop_notifications_authorized() {
        return;
    }

    let handle =
        match futures_lite::future::block_on(build_macos_notification(&notification).send()) {
            Ok(handle) => handle,
            Err(error) => {
                log::warn!("could not display a desktop notification: {error}");
                return;
            },
        };
    let focus = notification.focus;
    match futures_lite::future::block_on(handle.response()) {
        Ok(response) => {
            if focus && response.is_default_action() {
                event_proxy.send_event(EventType::NotificationActivated);
            }
        },
        Err(error) => {
            log::warn!("could not observe a desktop notification response: {error}");
        },
    }
}

#[cfg(windows)]
fn run_notification_task(
    notification: DesktopNotification,
    _receiver: async_channel::Receiver<TaskCommand>,
    event_proxy: EventProxy,
) {
    use notify_rust::NotificationResponse;

    let handle = match build_native_notification(&notification).show() {
        Ok(handle) => handle,
        Err(error) => {
            log::warn!("could not display a desktop notification: {error}");
            return;
        },
    };
    let focus = notification.focus;
    if let Err(error) = handle.wait_for_response(move |response: &NotificationResponse| {
        if focus
            && matches!(response, NotificationResponse::Default | NotificationResponse::Action(_))
        {
            event_proxy.send_event(EventType::NotificationActivated);
        }
    }) {
        log::warn!("could not observe a desktop notification response: {error}");
    }
}

#[cfg(target_os = "macos")]
fn desktop_notifications_authorized() -> bool {
    static AUTHORIZED: OnceLock<bool> = OnceLock::new();

    *AUTHORIZED.get_or_init(|| match notify_rust::request_auth_blocking() {
        Ok(granted) => granted,
        Err(error) => {
            log::warn!("could not request desktop notification permission: {error}");
            false
        },
    })
}

#[cfg(target_os = "macos")]
fn build_macos_notification(data: &DesktopNotification) -> mac_usernotifications::Notification {
    use mac_usernotifications::InterruptionLevel;

    let mut notification = mac_usernotifications::Notification::new()
        .title(native_text(&data.title))
        .message(native_text(&data.body))
        .interruption_level(match data.urgency {
            Urgency::Low => InterruptionLevel::Passive,
            Urgency::Normal => InterruptionLevel::Active,
            Urgency::Critical => InterruptionLevel::TimeSensitive,
        });
    if matches!(data.sound, Sound::System) {
        notification = notification.default_sound();
    }
    if let Expiry::Milliseconds(milliseconds) = data.expiry {
        notification = notification.timeout(Duration::from_millis(milliseconds.into()));
    }
    notification
}

#[cfg(not(target_os = "macos"))]
fn build_native_notification(data: &DesktopNotification) -> notify_rust::Notification {
    let mut notification = notify_rust::Notification::new();
    apply_native_notification(&mut notification, data);
    notification
}

#[cfg(not(target_os = "macos"))]
fn apply_native_notification(
    notification: &mut notify_rust::Notification,
    data: &DesktopNotification,
) {
    notification
        .appname("Vivido")
        .summary(&native_text(&data.title))
        .body(&native_text(&data.body))
        .urgency(match data.urgency {
            Urgency::Low => notify_rust::Urgency::Low,
            Urgency::Normal => notify_rust::Urgency::Normal,
            Urgency::Critical => notify_rust::Urgency::Critical,
        })
        .timeout(match data.expiry {
            Expiry::Default => notify_rust::Timeout::Default,
            Expiry::Never => notify_rust::Timeout::Never,
            Expiry::Milliseconds(milliseconds) => notify_rust::Timeout::Milliseconds(milliseconds),
        });
    apply_default_action(notification);
    apply_sound(notification, data.sound);
}

#[cfg(all(unix, not(target_os = "macos")))]
fn apply_default_action(notification: &mut notify_rust::Notification) {
    notification.action("default", "Open Vivido");
}

#[cfg(windows)]
fn apply_default_action(_notification: &mut notify_rust::Notification) {}

#[cfg(all(unix, not(target_os = "macos")))]
fn apply_sound(notification: &mut notify_rust::Notification, sound: Sound) {
    if matches!(sound, Sound::Silent) {
        notification.hint(notify_rust::Hint::SuppressSound(true));
    }
}

#[cfg(windows)]
fn apply_sound(_notification: &mut notify_rust::Notification, _sound: Sound) {}

#[cfg(all(unix, not(target_os = "macos")))]
fn native_text(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(any(target_os = "macos", windows))]
fn native_text(text: &str) -> String {
    text.to_owned()
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::cell::RefCell;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::terminal::event_loop::EventLoopSendError;

    fn parse(bytes: &[u8]) -> Vec<OscNotification> {
        parse_messages(bytes)
            .into_iter()
            .filter_map(|message| match message {
                OscMessage::Notification(notification) => Some(notification),
                OscMessage::WorkingDirectory(_)
                | OscMessage::ShellIntegration(_)
                | OscMessage::Progress(_) => None,
            })
            .collect()
    }

    fn parse_messages(bytes: &[u8]) -> Vec<OscMessage> {
        OscNotificationParser::default().advance(bytes)
    }

    #[derive(Default)]
    struct FakeState {
        displayed: Vec<DesktopNotification>,
        closed: Vec<String>,
        clears: usize,
    }

    struct FakeBackend {
        state: Arc<Mutex<FakeState>>,
        capabilities: BackendCapabilities,
    }

    impl DesktopBackend for FakeBackend {
        fn capabilities(&self) -> BackendCapabilities {
            self.capabilities
        }

        fn display(&self, notification: DesktopNotification) {
            self.state.lock().unwrap().displayed.push(notification);
        }

        fn close(&self, id: String) {
            self.state.lock().unwrap().closed.push(id);
        }

        fn clear(&self) {
            self.state.lock().unwrap().clears += 1;
        }
    }

    #[derive(Default)]
    struct TestNotifier(RefCell<Vec<u8>>);

    impl Notify for TestNotifier {
        fn notify<B: Into<Cow<'static, [u8]>>>(&self, bytes: B) -> Result<(), EventLoopSendError> {
            self.0.borrow_mut().extend_from_slice(bytes.into().as_ref());
            Ok(())
        }
    }

    fn controller() -> (NotificationController, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let backend = FakeBackend {
            state: state.clone(),
            capabilities: BackendCapabilities {
                update_close: true,
                urgency: true,
                expiry: true,
                sound: true,
            },
        };
        (NotificationController::with_backend(true, true, Box::new(backend)), state)
    }

    fn visible_window() -> WindowNotificationState {
        WindowNotificationState { focused: false, visible: true, occluded: false, headless: false }
    }

    #[test]
    fn parses_legacy_bel_and_st() {
        assert!(
            matches!(parse(b"\x1b]9;hello\x07").as_slice(), [OscNotification::Legacy(value)] if value == "hello")
        );
        assert!(
            matches!(parse(b"\x1b]9;hello\x1b\\").as_slice(), [OscNotification::Legacy(value)] if value == "hello")
        );
    }

    #[test]
    fn titled_notifications_parse_at_every_split() {
        let input = b"\x1b]777;notify;Build;done; 2 warnings\x07\x1b]777;notify;Only title\x1b\\";
        for split in 0..=input.len() {
            let mut parser = OscNotificationParser::default();
            let mut messages = parser.advance(&input[..split]);
            messages.extend(parser.advance(&input[split..]));
            let texts: Vec<_> = messages
                .iter()
                .map(|message| match message {
                    OscMessage::Notification(OscNotification::Titled { title, body }) => {
                        (title.as_str(), body.as_str())
                    },
                    other => panic!("unexpected {other:?}"),
                })
                .collect();
            assert_eq!(texts, [("Build", "done; 2 warnings"), ("Only title", "")], "{split}");
        }
    }

    #[test]
    fn other_osc_777_commands_and_unsafe_text_are_ignored() {
        assert!(parse(b"\x1b]777;precmd\x07").is_empty());
        assert!(parse(b"\x1b]777;notify;;\x07").is_empty());
        assert!(parse(b"\x1b]777;notify;a\x01b;c\x07").is_empty());
        assert!(parse(b"\x1b]777;notify;\xff;c\x07").is_empty());
        let long = [b"\x1b]777;notify;".as_slice(), &[b'a'; MAX_PLAIN_PAYLOAD_BYTES + 1], b"\x07"];
        assert!(parse(&long.concat()).is_empty());
    }

    #[test]
    fn titled_notification_keeps_its_body_and_obeys_the_switch() {
        let (mut controller, state) = controller();
        let request = || parse(b"\x1b]777;notify;Build;done\x07").remove(0);
        controller.handle(request(), visible_window(), &TestNotifier::default());
        controller.set_enabled(false);
        controller.handle(request(), visible_window(), &TestNotifier::default());

        let state = state.lock().unwrap();
        assert_eq!(state.displayed.len(), 1);
        assert_eq!(state.displayed[0].title, "Build");
        assert_eq!(state.displayed[0].body, "done");
    }

    #[test]
    fn ignores_numeric_osc9_families() {
        assert!(parse(b"\x1b]9;4;1;50\x1b\\").is_empty());
        assert!(parse(b"\x1b]9;1;500\x1b\\").is_empty());
    }

    fn parse_progress_reports(bytes: &[u8]) -> Vec<ProgressReport> {
        parse_messages(bytes)
            .into_iter()
            .filter_map(|message| match message {
                OscMessage::Progress(report) => Some(report),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn progress_reports_parse_every_state_with_both_terminators() {
        let report = |state, percent| ProgressReport { state, percent };
        assert_eq!(
            parse_progress_reports(
                b"\x1b]9;4;1;42\x07\x1b]9;4;3\x1b\\\x1b]9;4;2;\x07\x1b]9;4;4;7\x07\x1b]9;4;0\x07"
            ),
            [
                report(ProgressState::Normal, Some(42)),
                report(ProgressState::Indeterminate, None),
                report(ProgressState::Error, None),
                report(ProgressState::Paused, Some(7)),
                report(ProgressState::Remove, None),
            ]
        );
    }

    #[test]
    fn progress_percent_clamps_and_trailing_fields_are_ignored() {
        assert_eq!(
            parse_progress_reports(b"\x1b]9;4;1;250;extra\x07\x1b]9;4;1;99999999999\x07"),
            [ProgressReport { state: ProgressState::Normal, percent: Some(100) }],
            "an over-long percent is malformed, not clamped"
        );
    }

    #[test]
    fn malformed_progress_reports_are_dropped() {
        for bytes in [
            b"\x1b]9;4;5;10\x07".as_slice(),
            b"\x1b]9;4;;10\x07",
            b"\x1b]9;4;1;-3\x07",
            b"\x1b]9;4;1;4x\x07",
            b"\x1b]9;4;01\x07",
        ] {
            let messages = parse_messages(bytes);
            assert!(messages.is_empty(), "{bytes:?} produced {messages:?}");
        }
    }

    #[test]
    fn progress_report_survives_every_byte_boundary() {
        let bytes = b"\x1b]9;4;1;64\x1b\\";
        let mut parser = OscNotificationParser::default();
        let messages = bytes
            .iter()
            .flat_map(|byte| parser.advance(std::slice::from_ref(byte)))
            .collect::<Vec<_>>();
        assert!(matches!(
            messages.as_slice(),
            [OscMessage::Progress(ProgressReport {
                state: ProgressState::Normal,
                percent: Some(64)
            })]
        ));
    }

    #[test]
    fn handles_every_byte_boundary() {
        let bytes = b"\x1b]99;i=test:d=0;title\x1b\\\x1b]99;i=test:p=body;body\x1b\\";
        let mut parser = OscNotificationParser::default();
        let notifications = bytes
            .iter()
            .flat_map(|byte| parser.advance(std::slice::from_ref(byte)))
            .collect::<Vec<_>>();
        assert_eq!(notifications.len(), 2);
    }

    #[test]
    fn preserves_semicolons_in_payload() {
        let notifications = parse(b"\x1b]99;;one;two;three\x1b\\");
        assert!(matches!(
            notifications.as_slice(),
            [OscNotification::Kitty(KittyNotification { payload: Payload::Title(value), .. })]
                if value == "one;two;three"
        ));
    }

    #[test]
    fn ignores_osc_inside_dcs() {
        assert!(parse(b"\x1bPignored\x1b]9;nope\x1b\\\x1b\\").is_empty());
    }

    #[test]
    fn other_strings_preserve_notification_boundaries() {
        for introducer in *b"P_^X" {
            let mut bytes = vec![0x1b, introducer];
            // Every non-escape byte is inert in the observer's OtherString state, including
            // BEL, CAN, SUB, and C1 bytes. Only ESC followed by backslash ends this capture.
            bytes.extend((0..=255).filter(|byte| *byte != 0x1b));
            bytes.extend_from_slice(b"\x1b]9;inside\x07\x1b\x1b!still inside");
            bytes.extend_from_slice(b"\x1b\\\x1b]9;after\x07");
            for split in 0..=bytes.len() {
                let mut parser = OscNotificationParser::default();
                let mut messages = parser.advance(&bytes[..split]);
                messages.extend(parser.advance(&bytes[split..]));
                assert!(
                    matches!(
                        messages.as_slice(),
                        [OscMessage::Notification(OscNotification::Legacy(value))] if value == "after"
                    ),
                    "introducer={introducer}, split={split}"
                );
            }
        }
    }

    #[test]
    fn bulk_observer_matches_bytewise_capture() {
        let mut bytes = Vec::new();
        for introducer in *b"P_^X]" {
            bytes.extend_from_slice(&[0x1b, introducer]);
            bytes.extend_from_slice(b"6;");
            bytes.extend(std::iter::repeat_n(b'A', 128 * 1024));
            bytes.extend_from_slice(b"\x1b\x1b\\\x1b]7;file:///tmp\x07\x1b]9;after\x07");
        }
        let mut scalar = OscNotificationParser::default();
        let mut expected = Vec::new();
        for &byte in &bytes {
            if let CaptureObservation::Complete(Some(raw)) = scalar.capture.advance(byte)
                && scalar.is_top_level_notification(&raw)
                && let Some(message) = parse_osc(&raw)
            {
                expected.push(message);
            }
        }
        for chunk_size in [1, 2, 3, 127, 4096, 65535, bytes.len()] {
            let mut parser = OscNotificationParser::default();
            let actual = bytes
                .chunks(chunk_size)
                .flat_map(|chunk| parser.advance(chunk))
                .collect::<Vec<_>>();
            assert_eq!(format!("{actual:?}"), format!("{expected:?}"), "chunk_size={chunk_size}");
        }
    }

    #[test]
    fn rejects_oversized_sequences_and_resynchronizes() {
        let mut bytes = b"\x1b]9;".to_vec();
        bytes.extend(std::iter::repeat_n(b'a', MAX_OSC_BYTES + 1));
        bytes.extend_from_slice(b"\x1b\\\x1b]9;ok\x07");
        assert!(
            matches!(parse(&bytes).as_slice(), [OscNotification::Legacy(value)] if value == "ok")
        );
    }

    #[test]
    fn skips_ordinary_output_without_losing_a_following_sequence() {
        let mut parser = OscNotificationParser::default();
        assert!(parser.advance(b"plain text with no escape at all").is_empty());
        // An escape can be the last byte of a read, so the open sequence must survive the split.
        assert!(parser.advance(b"more text\x1b").is_empty());
        assert!(matches!(
            parser.advance(b"]9;split\x07").as_slice(),
            [OscMessage::Notification(OscNotification::Legacy(value))] if value == "split"
        ));
    }

    #[test]
    fn an_unrelated_osc_is_discarded_and_resynchronizes() {
        // OSC 6 can never be captured, so its body is dropped instead of buffered. The
        // sequence must still be scanned to its terminator so the next OSC is seen.
        let mut bytes = b"\x1b]6;".to_vec();
        bytes.extend(std::iter::repeat_n(b'x', MAX_OSC_BYTES * 2));
        bytes.extend_from_slice(b"\x07\x1b]9;after\x07");
        assert!(
            matches!(parse(&bytes).as_slice(), [OscNotification::Legacy(value)] if value == "after")
        );
    }

    #[test]
    fn an_escape_inside_a_discarded_body_does_not_end_it_early() {
        // While skipping an unwanted body only BEL and ESC are examined, so an ESC that is not a
        // string terminator must not resynchronize the scan onto the wrong byte.
        let bytes = b"\x1b]6;aaa\x1bXbbb;9;still-not-a-notification\x1b\\\x1b]9;after\x07";
        assert!(
            matches!(parse(bytes).as_slice(), [OscNotification::Legacy(value)] if value == "after")
        );
    }

    #[test]
    fn only_the_first_parameter_selects_a_message_family() {
        assert!(parse(b"\x1b]999;nope\x07").is_empty());
        assert!(parse(b"\x1b]98;nope\x07").is_empty());
        assert!(parse(b"\x1b];9;nope\x07").is_empty());
        assert!(parse(b"\x1b]9\x07").is_empty());
        assert!(parse_messages(b"\x1b]77;file:///nope\x07").is_empty());
        assert!(parse_messages(b"\x1b]7\x07").is_empty());
        assert!(parse_messages(b"\x1b]7;file\x07").is_empty());
        assert!(matches!(
            parse(b"\x1b]9;yes\x07").as_slice(),
            [OscNotification::Legacy(value)] if value == "yes"
        ));
    }

    #[test]
    fn parses_osc7_working_directory() {
        assert!(matches!(
            parse_messages(b"\x1b]7;file://host/tmp\x07").as_slice(),
            [OscMessage::WorkingDirectory(OscWorkingDirectory { host, path })]
                if host == "host" && path == "/tmp"
        ));
        assert!(matches!(
            parse_messages(b"\x1b]7;file:///home/user\x1b\\").as_slice(),
            [OscMessage::WorkingDirectory(OscWorkingDirectory { host, path })]
                if host.is_empty() && path == "/home/user"
        ));
    }

    #[test]
    fn decodes_percent_encoded_osc7_paths() {
        assert!(matches!(
            parse_messages(b"\x1b]7;file://host/tmp/my%20dir\x07").as_slice(),
            [OscMessage::WorkingDirectory(OscWorkingDirectory { path, .. })] if path == "/tmp/my dir"
        ));
    }

    #[test]
    fn rejects_malformed_osc7_reports() {
        // A scheme other than `file` names no local directory.
        assert!(parse_messages(b"\x1b]7;ssh://host/tmp\x07").is_empty());
        // An authority without a path names no directory.
        assert!(parse_messages(b"\x1b]7;file://host\x07").is_empty());
        // Invalid UTF-8, raw or percent-encoded, is rejected.
        assert!(parse_messages(b"\x1b]7;file:///tmp/\xff\x07").is_empty());
        assert!(parse_messages(b"\x1b]7;file:///tmp/%ff\x07").is_empty());
        // Control characters never reach a decoded path.
        assert!(parse_messages(b"\x1b]7;file:///tmp/a\tb\x07").is_empty());
    }

    #[test]
    fn osc7_survives_read_boundaries() {
        let mut parser = OscNotificationParser::default();
        let messages = b"\x1b]7;file:///tmp\x07"
            .iter()
            .flat_map(|byte| parser.advance(std::slice::from_ref(byte)))
            .collect::<Vec<_>>();
        assert!(matches!(
            messages.as_slice(),
            [OscMessage::WorkingDirectory(OscWorkingDirectory { path, .. })] if path == "/tmp"
        ));
    }

    #[test]
    fn unrelated_osc7_and_notifications_keep_their_order() {
        let messages = parse_messages(b"\x1b]6;noise\x07\x1b]7;file:///tmp\x07\x1b]9;after\x07");
        assert!(matches!(
            messages.as_slice(),
            [
                OscMessage::WorkingDirectory(OscWorkingDirectory { path, .. }),
                OscMessage::Notification(OscNotification::Legacy(value)),
            ] if path == "/tmp" && value == "after"
        ));
    }

    #[test]
    fn a_dispatch_does_not_leak_between_sequences() {
        // A body VTE would not dispatch as OSC 9/99 must not inherit the preceding one's verdict.
        let notifications = parse(b"\x1b]9;first\x07\x1b]6;second\x07");
        assert!(matches!(notifications.as_slice(), [OscNotification::Legacy(v)] if v == "first"));
    }

    #[test]
    fn parses_base64_and_rejects_controls() {
        let notifications = parse(b"\x1b]99;e=1;aGVsbG8=\x1b\\");
        assert!(matches!(
            notifications.as_slice(),
            [OscNotification::Kitty(KittyNotification { payload: Payload::Title(value), .. })]
                if value == "hello"
        ));
        assert!(parse(b"\x1b]99;;bad\tvalue\x1b\\").is_empty());
        assert_eq!(parse("\x1b]99;;done 🎉\x1b\\".as_bytes()).len(), 1);
    }

    #[test]
    fn validates_identifiers() {
        assert!(parse(b"\x1b]99;i=../../bad;;hello\x1b\\").is_empty());
        assert_eq!(parse(b"\x1b]99;i=good_ID-1.2;;hello\x1b\\").len(), 1);
    }

    #[test]
    fn shell_integration_markers_parse_with_both_terminators() {
        use ShellIntegrationMarker as Marker;
        // BEL and ST terminators both terminate, and surrounding output is ignored.
        for terminator in [b"\x07".as_slice(), b"\x1b\\".as_slice()] {
            let mut input = b"prompt$\x1b]133;A".to_vec();
            input.extend_from_slice(terminator);
            input.extend_from_slice(b"\x1b]133;B");
            input.extend_from_slice(terminator);
            input.extend_from_slice(b"echo hi\x1b]133;C");
            input.extend_from_slice(terminator);
            input.extend_from_slice(b"hi\x1b]133;D;3");
            input.extend_from_slice(terminator);
            let messages = parse_messages(&input);
            assert_eq!(messages.len(), 4, "terminator {terminator:?}: {messages:?}");
            assert!(
                matches!(messages[0], OscMessage::ShellIntegration(Marker::PromptStart)),
                "terminator {terminator:?}",
            );
            assert!(
                matches!(messages[1], OscMessage::ShellIntegration(Marker::InputStart)),
                "terminator {terminator:?}",
            );
            assert!(
                matches!(messages[2], OscMessage::ShellIntegration(Marker::CommandOutputStart)),
                "terminator {terminator:?}",
            );
            match messages[3] {
                OscMessage::ShellIntegration(Marker::CommandFinished { exit_code }) => {
                    assert_eq!(exit_code, Some(3), "terminator {terminator:?}");
                },
                ref unexpected => panic!("terminator {terminator:?}: {unexpected:?}"),
            }
        }
    }

    #[test]
    fn shell_integration_markers_accept_options_and_prompt_variants() {
        use ShellIntegrationMarker as Marker;
        // What real integrations send (Ghostty's bash, zsh, fish, and elvish scripts, and the
        // semantic-prompts proposal): options on every marker, explicit prompt lines, and an exit
        // code followed or replaced by options.
        let cases: [(&str, Marker); 12] = [
            ("A;cl=line;aid=4242", Marker::PromptStart),
            ("A;redraw=last;cl=line;aid=4242", Marker::PromptStart),
            ("N;aid=4242", Marker::PromptStart),
            ("P;k=i", Marker::PromptStart),
            ("P;k=s", Marker::PromptStart),
            ("B", Marker::InputStart),
            ("I", Marker::InputStart),
            ("C;", Marker::CommandOutputStart),
            ("C;cmdline_url=echo%20hi", Marker::CommandOutputStart),
            ("D;0;aid=4242", Marker::CommandFinished { exit_code: Some(0) }),
            ("D;aid=4242", Marker::CommandFinished { exit_code: None }),
            ("D;;aid=4242", Marker::CommandFinished { exit_code: None }),
        ];
        for (body, expected) in cases {
            let input = format!("\x1b]133;{body}\x07");
            match parse_messages(input.as_bytes()).as_slice() {
                [OscMessage::ShellIntegration(marker)] => assert_eq!(*marker, expected, "{body}"),
                unexpected => panic!("{body} parsed as {unexpected:?}"),
            }
        }
    }

    #[test]
    fn shell_integration_rejects_malformed_markers() {
        // No marker letter, an unknown letter, a letter with trailing bytes, fresh-line only, and
        // a non-numeric exit code are not integration events: garbage must never resolve a
        // semantic wait.
        for body in [
            "\x1b]133;\x07",
            "\x1b]133;Q\x07",
            "\x1b]133;Aextra\x07",
            "\x1b]133;L\x07",
            "\x1b]133;D;ok\x07",
            "\x1b]133;D;ok;aid=1\x07",
            "\x1b]1337;foo\x07",
        ] {
            assert!(
                parse_messages(body.as_bytes()).is_empty(),
                "malformed marker parsed: {body:?}"
            );
        }
        // A bare finish without a code is still a finish.
        match parse_messages(b"\x1b]133;D\x07").as_slice() {
            [
                OscMessage::ShellIntegration(ShellIntegrationMarker::CommandFinished {
                    exit_code: None,
                }),
            ] => (),
            unexpected => panic!("bare finish parsed as {unexpected:?}"),
        }
        // OSC 1 icon titles share the `1` prefix but must keep their old meaning.
        assert!(parse_messages(b"\x1b]1;icon title\x07").is_empty());
    }

    #[test]
    fn visibility_policy_matches_protocol() {
        let focused = WindowNotificationState {
            focused: true,
            visible: true,
            occluded: false,
            headless: false,
        };
        let hidden = WindowNotificationState {
            focused: false,
            visible: false,
            occluded: false,
            headless: false,
        };
        assert!(!occasion_matches(Occasion::Unfocused, focused));
        assert!(occasion_matches(Occasion::Invisible, hidden));
    }

    #[test]
    fn rate_limiter_is_bounded() {
        let mut limiter = RateLimiter::default();
        assert!((0..RATE_BURST as usize).all(|_| limiter.take()));
        assert!(!limiter.take());
    }

    #[test]
    fn controller_assembles_updates_and_closes_by_id() {
        let (mut controller, state) = controller();
        let notifier = TestNotifier::default();
        for request in parse(b"\x1b]99;i=shared:d=0;Title\x1b\\\x1b]99;i=shared:p=body;Body\x1b\\")
        {
            controller.handle(request, visible_window(), &notifier);
        }
        controller.handle(
            parse(b"\x1b]99;i=shared;Replacement\x1b\\").pop().unwrap(),
            visible_window(),
            &notifier,
        );
        controller.handle(
            parse(b"\x1b]99;i=shared:p=close;\x1b\\").pop().unwrap(),
            visible_window(),
            &notifier,
        );

        let state = state.lock().unwrap();
        assert_eq!(state.displayed.len(), 2);
        assert_eq!(state.displayed[0].id.as_deref(), Some("shared"));
        assert_eq!(state.displayed[0].title, "Title");
        assert_eq!(state.displayed[0].body, "Body");
        assert!(state.displayed[0].focus);
        assert_eq!(state.closed, ["shared"]);
    }

    #[test]
    fn controller_displays_anonymous_default_title() {
        let (mut controller, state) = controller();
        let notifier = TestNotifier::default();
        let request = parse(b"\x1b]99;;OSC 99 works\x1b\\").pop().unwrap();

        controller.handle(request, visible_window(), &notifier);

        let state = state.lock().unwrap();
        assert_eq!(state.displayed.len(), 1);
        assert_eq!(state.displayed[0].title, "OSC 99 works");
        assert!(state.displayed[0].body.is_empty());
        assert!(state.displayed[0].id.is_none());
    }

    #[test]
    fn capability_query_is_sanitized_and_disabled_is_silent() {
        let (mut controller, state) = controller();
        let notifier = TestNotifier::default();
        let query = parse(b"\x1b]99;i=query_ID:p=?;\x1b\\").pop().unwrap();
        controller.handle(query.clone(), visible_window(), &notifier);
        let response = String::from_utf8(notifier.0.take()).unwrap();
        assert!(response.starts_with("\x1b]99;i=query_ID:p=?;"));
        assert!(response.contains("a=focus"));
        assert!(response.contains("p=title,body,close"));
        assert!(!response.contains("report"));
        assert!(!response.contains("c=1"));

        controller.set_enabled(false);
        controller.handle(query, visible_window(), &notifier);
        assert!(notifier.0.borrow().is_empty());
        assert_eq!(state.lock().unwrap().clears, 1);
    }

    #[test]
    fn same_protocol_id_is_isolated_between_windows() {
        let (mut first, first_state) = controller();
        let (mut second, second_state) = controller();
        let notifier = TestNotifier::default();
        let request = parse(b"\x1b]99;i=same;message\x1b\\").pop().unwrap();
        first.handle(request.clone(), visible_window(), &notifier);
        second.handle(request, visible_window(), &notifier);
        assert_eq!(first_state.lock().unwrap().displayed.len(), 1);
        assert_eq!(second_state.lock().unwrap().displayed.len(), 1);
    }

    #[test]
    fn incomplete_assemblies_expire() {
        let (mut controller, _state) = controller();
        let notifier = TestNotifier::default();
        let request = parse(b"\x1b]99;i=old:d=0;message\x1b\\").pop().unwrap();
        controller.handle(request, visible_window(), &notifier);
        controller.pending.get_mut("old").unwrap().updated_at =
            Some(Instant::now() - ASSEMBLY_TIMEOUT - Duration::from_secs(1));
        controller.expire_pending();
        assert!(!controller.pending.contains_key("old"));
    }

    #[test]
    fn local_notifications_ignore_the_osc_switch_but_keep_the_limiter() {
        let (mut controller, state) = controller();
        controller.set_enabled(false);

        controller.notify_local("done".into(), "a command finished".into());

        {
            let state = state.lock().unwrap();
            assert_eq!(state.displayed.len(), 1);
            assert_eq!(state.displayed[0].title, "done");
            assert_eq!(state.displayed[0].body, "a command finished");
            assert!(state.displayed[0].focus);
            assert!(matches!(state.displayed[0].urgency, Urgency::Normal));
        }

        for _ in 0..10 {
            controller.notify_local("done".into(), "a command finished".into());
        }
        assert!(state.lock().unwrap().displayed.len() <= RATE_BURST as usize + 1);
    }

    #[test]
    fn finished_command_text_names_exit_code_and_runtime() {
        assert_eq!(
            command_finished_text(Some(0), Duration::from_secs(7)),
            (
                String::from("Command Succeeded"),
                String::from("Command took 7s and exited with code 0.")
            )
        );
        assert_eq!(
            command_finished_text(Some(2), Duration::from_secs(184)),
            (
                String::from("Command Failed"),
                String::from("Command took 3m 4s and exited with code 2.")
            )
        );
        assert_eq!(
            command_finished_text(None, Duration::from_millis(900)),
            (String::from("Command Finished"), String::from("Command took 900ms."))
        );
    }

    #[test]
    fn command_durations_format_compactly() {
        for (duration, expected) in [
            (Duration::from_millis(0), "0ms"),
            (Duration::from_millis(999), "999ms"),
            (Duration::from_secs(1), "1s"),
            (Duration::from_secs(59), "59s"),
            (Duration::from_secs(60), "1m"),
            (Duration::from_secs(61), "1m 1s"),
            (Duration::from_secs(3599), "59m 59s"),
            (Duration::from_secs(3600), "1h"),
            (Duration::from_secs(7500), "2h 5m"),
        ] {
            assert_eq!(format_command_duration(duration), expected);
        }
    }
}
