//! Versioned, owner-only local automation protocol.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Error as IoError, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;
use log::{error, warn};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::cli::{
    IpcAutomationPlan, IpcAutomationPlanStep, IpcCapture, IpcMouseAction, IpcPlanErrorPolicy,
    IpcPlanReport, IpcRunPlan, IpcTest, IpcVividCommand, IpcWait, IpcWaitCondition, MessageOptions,
    Options, SocketMessage,
};
use crate::client_fault::{self, ClientFaultClass};
use crate::event::{Event, EventSink, EventType};
use crate::polling::transport::{LocalListener, LocalStream};
use crate::terminal::thread;

/// Formal Vivido automation protocol version.
pub const PROTOCOL_VERSION: u16 = 2;

/// Maximum request frame size.
pub const MAX_REQUEST_FRAME_BYTES: usize = 1024 * 1024;

/// Maximum reply or event frame size.
pub const MAX_REPLY_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum terminal text returned through IPC.
pub const MAX_IPC_TEXT_BYTES: usize = MAX_REPLY_FRAME_BYTES;

/// Maximum `find-text` pattern bytes.
pub const MAX_FIND_TEXT_PATTERN_BYTES: usize = 1024;

/// Maximum `find-text` matches collected from one window.
pub const MAX_FIND_TEXT_MATCHES_PER_WINDOW: usize = 100;

/// Maximum `find-text` matches across every searched window.
pub const MAX_FIND_TEXT_MATCHES_TOTAL: usize = 200;

/// Maximum accepted client connections.
pub const MAX_CONNECTIONS: usize = 32;

/// Maximum concurrent request IDs for one connection.
pub const MAX_IN_FLIGHT_REQUESTS: usize = 64;

/// Maximum subscriptions across the process.
pub const MAX_SUBSCRIPTIONS: usize = 32;

/// Maximum queued events for one subscriber.
///
/// Sized for agent bursts well above a thousand events: every queued frame is bounded by
/// [`MAX_REPLY_FRAME_BYTES`], dead clients are reaped by [`IPC_WRITE_TIMEOUT`], and the
/// [`AutomationHub`](crate::automation::AutomationHub) still reports the exact dropped
/// `event_sequence` range through `overflow` envelopes when a client falls behind anyway.
pub const MAX_SUBSCRIBER_EVENTS: usize = 2048;

/// Maximum literal input/paste request.
pub const MAX_INPUT_BYTES: usize = 1024 * 1024;

/// Environment variable name for the IPC socket path.
const VIVIDO_SOCKET_ENV: &str = "VIVIDO_SOCKET";

/// Environment variable naming the headless session a client should reach.
const VIVIDO_SESSION_ENV: &str = "VIVIDO_SESSION";

/// Vivida-side spelling of [`VIVIDO_SESSION_ENV`], honored by the same discovery.
const VIVIDA_TARGET_ENV: &str = "VIVIDA_TARGET";

/// Number of serialized frames buffered for one connection.
const OUTPUT_QUEUE_FRAMES: usize = MAX_SUBSCRIBER_EVENTS + MAX_IN_FLIGHT_REQUESTS;

/// Write timeout prevents a dead client from retaining a writer forever.
const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Methods advertised by the protocol handshake.
pub const METHODS: &[&str] = &[
    "hello",
    "ping",
    "reset_terminal",
    "restart_terminal",
    "unsubscribe",
    "create_window",
    "close_window",
    "config",
    "get_config",
    "typing",
    "act",
    "control_status",
    "grant_control",
    "revoke_control",
    "semantic_regions",
    "publish_regions",
    "get_text",
    "find_text",
    "screenshot",
    "key",
    "paste",
    "drop_file",
    "mouse",
    "resize",
    "set_geometry",
    "set_geometry_batch",
    "set_visible",
    "set_level",
    "focus",
    "signal",
    "exec",
    "list_windows",
    "inspect",
    "diagnose",
    "vivid_sessions",
    "vivid_surfaces",
    "vivid_surface_status",
    "vivid_tracks",
    "vivid_track_status",
    "vivid_scene_status",
    "vivid_trace",
    "get_grid",
    "wait_text",
    "wait_output",
    "wait_screen_change",
    "wait_screen_stable",
    "wait_frame",
    "wait_exit",
    "wait_prompt",
    "wait_command_finish",
    "quit",
    "wait_vivid_track",
    "transcript",
    "subscribe",
];

/// Stable high-level effect class for one automation method.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MethodClass {
    /// Read or wait for state without mutation.
    Observe,
    /// Deliver terminal input.
    Input,
    /// Window state or a window-operation failure.
    Window,
    /// Read or update configuration.
    Config,
    /// Operate on a child process.
    Process,
    /// Create, close, reset, or restart an owned resource.
    Lifecycle,
    /// An embedding-host extension method.
    Extension,
}

/// Additive method metadata advertised by the version-2 handshake.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct MethodCapability {
    /// Name identifying this item.
    pub name: String,
    /// Effect or failure classification.
    pub class: MethodClass,
    /// Whether this method changes host state.
    pub mutating: bool,
    /// Whether the embedding host owns dispatch for this method.
    pub host_claimed: bool,
}

impl MethodCapability {
    /// Describe a method whose dispatch belongs to the embedding host.
    pub fn host(name: impl Into<String>, class: MethodClass, mutating: bool) -> Self {
        Self { name: name.into(), class, mutating, host_claimed: true }
    }
}

/// Every method the handshake advertises: Vivido's own plus the host's claimed names.
fn advertised_methods(host_methods: &std::collections::BTreeSet<String>) -> Vec<String> {
    let mut methods = METHODS.iter().map(|method| (*method).to_owned()).collect::<Vec<_>>();
    for method in host_methods.iter() {
        if !methods.iter().any(|advertised| advertised == method) {
            methods.push(method.clone());
        }
    }
    methods
}

fn method_class(name: &str) -> (MethodClass, bool) {
    match name {
        "hello"
        | "ping"
        | "get_config"
        | "control_status"
        | "semantic_regions"
        | "get_text"
        | "find_text"
        | "screenshot"
        | "list_windows"
        | "inspect"
        | "diagnose"
        | "vivid_sessions"
        | "vivid_surfaces"
        | "vivid_surface_status"
        | "vivid_tracks"
        | "vivid_track_status"
        | "vivid_scene_status"
        | "vivid_trace"
        | "get_grid"
        | "wait_text"
        | "wait_output"
        | "wait_screen_change"
        | "wait_screen_stable"
        | "wait_frame"
        | "wait_exit"
        | "wait_prompt"
        | "wait_command_finish"
        | "wait_vivid_track"
        | "transcript"
        | "subscribe"
        | "unsubscribe" => (MethodClass::Observe, false),
        "grant_control" | "revoke_control" => (MethodClass::Lifecycle, true),
        "publish_regions" => (MethodClass::Window, true),
        "act" | "typing" | "key" | "paste" | "mouse" | "drop_file" => (MethodClass::Input, true),
        "create_window" | "resize" | "set_geometry" | "set_geometry_batch" | "set_visible"
        | "set_level" => (MethodClass::Window, true),
        "config" => (MethodClass::Config, true),
        "focus" | "signal" | "exec" => (MethodClass::Process, true),
        "quit" | "reset_terminal" | "restart_terminal" | "close_window" => {
            (MethodClass::Lifecycle, true)
        },
        _ => (MethodClass::Extension, true),
    }
}

fn advertised_method_capabilities(
    host_methods: &std::collections::BTreeSet<String>,
    host: &[MethodCapability],
) -> Vec<MethodCapability> {
    let methods = advertised_methods(host_methods);
    methods
        .into_iter()
        .map(|name| {
            if let Some(capability) = host.iter().find(|capability| capability.name == name) {
                return capability.clone();
            }
            let (class, mutating) = method_class(&name);
            MethodCapability {
                host_claimed: host_methods.iter().any(|method| method == &name),
                name,
                class,
                mutating,
            }
        })
        .collect()
}

/// Event kinds advertised by the protocol handshake.
///
/// This is also the `subscribe` allowlist, so a kind missing here is one no client can ask for even
/// though the event loop still delivers it to unfiltered subscriptions. `AutomationHub::emit_payload`
/// debug-asserts against this list to keep the two from drifting apart again.
pub const EVENT_KINDS: &[&str] = &[
    "screen_changed",
    "output",
    "frame_presented",
    "title_changed",
    "directory_changed",
    "progress_changed",
    "focus_changed",
    "resized",
    "moved",
    "bell",
    "child_exit",
    "window_created",
    "window_closed",
    "client_fault",
    "client_recovered",
    "overflow",
];

/// Request envelope for one newline-delimited JSON frame.
#[derive(Deserialize, Serialize)]
pub struct RequestEnvelope {
    pub version: u16,
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

// The handshake can carry a control credential. Other requests can carry terminal input.
impl fmt::Debug for RequestEnvelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RequestEnvelope")
            .field("version", &self.version)
            .field("id", &self.id)
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

/// Structured stable IPC error.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct IpcError {
    /// Stable machine-readable error code.
    pub code: String,
    /// Human-readable diagnostic.
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// Optional structured error context.
    pub data: Option<Value>,
}

impl IpcError {
    /// Create an IPC error with a stable code and diagnostic.
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self { code: code.into(), message: message.into(), data: None }
    }

    /// Attach structured context to this IPC error.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// Reply envelope for one correlated request.
#[derive(Debug, Deserialize, Serialize)]
pub struct ResponseEnvelope {
    pub version: u16,
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<IpcError>,
}

impl ResponseEnvelope {
    fn success(id: u64, result: Value) -> Self {
        Self { version: PROTOCOL_VERSION, id, ok: true, result: Some(result), error: None }
    }

    fn error(id: u64, error: IpcError) -> Self {
        Self { version: PROTOCOL_VERSION, id, ok: false, result: None, error: Some(error) }
    }
}

/// Subscription event envelope.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SubscriptionEventEnvelope {
    /// The protocol version, the same one requests and responses carry.
    ///
    /// This was a literal `1` written when the protocol was version 1, and it stayed behind when
    /// the protocol moved to 2 — so an event frame disagreed with every other frame on the same
    /// connection. [`SubscriptionEventEnvelope::new`] is the only place it is set.
    pub version: u16,
    pub subscription_id: u64,
    pub event_sequence: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
    pub event: Value,
}

impl SubscriptionEventEnvelope {
    /// An event frame for the current protocol version.
    pub fn new(
        subscription_id: u64,
        event_sequence: u64,
        window_id: Option<u64>,
        event: Value,
    ) -> Self {
        Self { version: PROTOCOL_VERSION, subscription_id, event_sequence, window_id, event }
    }
}

/// A request delivered to the main UI event loop.
#[derive(Clone)]
pub struct IpcRequest {
    /// Connection on which to send this request's reply.
    pub connection: IpcConnection,
    /// Identifier scoped to this value's owning context.
    pub id: u64,
    /// Automation method name.
    pub method: String,
    /// Method parameters encoded as a JSON object.
    pub params: Value,
}

impl fmt::Debug for IpcRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IpcRequest")
            .field("connection_id", &self.connection.id())
            .field("id", &self.id)
            .field("method", &self.method)
            .field("params", &"<redacted>")
            .finish()
    }
}

/// Cloneable response/event endpoint for one socket connection.
#[derive(Clone)]
pub struct IpcConnection {
    inner: Arc<ConnectionInner>,
}

struct ConnectionInner {
    id: u64,
    output: SyncSender<OutputFrame>,
    in_flight: Mutex<HashSet<u64>>,
    alive: AtomicBool,
    shutdown: Mutex<Option<LocalStream>>,
    authority: std::sync::OnceLock<Option<crate::event::control::Binding>>,
}

impl fmt::Debug for IpcConnection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("IpcConnection").field("id", &self.id()).finish()
    }
}

impl IpcConnection {
    /// Return the identifier assigned to this object.
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    pub(crate) fn bind_control(&self, binding: Option<crate::event::control::Binding>) {
        let _ = self.inner.authority.set(binding);
    }

    pub(crate) fn bound_control(&self) -> Option<Option<&crate::event::control::Binding>> {
        self.inner.authority.get().map(Option::as_ref)
    }

    pub(crate) fn may_deliver_capture(&self) -> bool {
        self.bound_control().is_none_or(|scope| scope.is_some_and(|binding| binding.active()))
    }

    /// Whether this connection still accepts replies and events.
    pub fn is_alive(&self) -> bool {
        self.inner.alive.load(Ordering::Acquire)
    }

    fn close(&self) {
        self.inner.alive.store(false, Ordering::Release);
        if let Some(stream) =
            self.inner.shutdown.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
        {
            let _ = stream.shutdown();
        }
    }

    /// Queue a successful reply and finish the corresponding in-flight request.
    pub fn reply(&self, request_id: u64, result: Value) {
        self.finish_request(request_id, ResponseEnvelope::success(request_id, result));
    }

    /// Queue an error reply and finish the corresponding in-flight request.
    pub fn error(&self, request_id: u64, error: IpcError) {
        self.finish_request(request_id, ResponseEnvelope::error(request_id, error));
    }

    fn protocol_error(&self, request_id: u64, error: IpcError) {
        let _ = self.queue_json(&ResponseEnvelope::error(request_id, error));
    }

    /// Queue one subscription event within per-connection resource limits.
    ///
    /// # Errors
    ///
    /// Returns an IPC error if this connection is closed or its bounded output queue is full.
    pub fn event(
        &self,
        event: SubscriptionEventEnvelope,
        queued_events: &Arc<AtomicUsize>,
    ) -> Result<(), IpcError> {
        let slot = EventQueueSlot::reserve(queued_events.clone()).ok_or_else(|| {
            IpcError::new("subscription_overflow", "subscriber event queue is full")
        })?;
        self.queue_json_with_slot(&event, Some(slot)).map_err(|kind| match kind {
            QueueError::TooLarge => IpcError::new("limit_exceeded", "IPC event exceeds 16 MiB"),
            QueueError::Full => {
                IpcError::new("subscription_overflow", "subscriber output queue is full")
            },
            QueueError::Closed => IpcError::new("invalid_request", "IPC connection is closed"),
            QueueError::Serialize(message) => IpcError::new("invalid_request", message),
        })
    }

    fn finish_request(&self, request_id: u64, response: ResponseEnvelope) {
        if !self.is_alive() {
            return;
        }
        match self.inner.in_flight.lock() {
            Ok(mut requests) => {
                requests.remove(&request_id);
            },
            Err(poisoned) => {
                // Only discard poisoned connection state; never dispatch through it again.
                drop(poisoned.into_inner());
                self.close();
                return;
            },
        }
        match self.queue_json(&response) {
            Err(QueueError::TooLarge) => {
                if self
                    .queue_json(&ResponseEnvelope::error(
                        request_id,
                        IpcError::new("limit_exceeded", "encoded IPC reply exceeds 16 MiB"),
                    ))
                    .is_err()
                {
                    self.close();
                }
            },
            Err(err) if !matches!(err, QueueError::Closed) => {
                warn!("failed to queue IPC response on connection {}: {err}", self.id());
                self.close();
            },
            Err(_) | Ok(()) => (),
        }
    }

    fn queue_json<T: Serialize>(&self, value: &T) -> Result<(), QueueError> {
        self.queue_json_with_slot(value, None)
    }

    fn queue_json_with_slot<T: Serialize>(
        &self,
        value: &T,
        event_slot: Option<EventQueueSlot>,
    ) -> Result<(), QueueError> {
        if !self.is_alive() {
            return Err(QueueError::Closed);
        }
        let mut frame =
            serde_json::to_vec(value).map_err(|err| QueueError::Serialize(err.to_string()))?;
        frame.push(b'\n');
        if frame.len() > MAX_REPLY_FRAME_BYTES {
            return Err(QueueError::TooLarge);
        }
        self.inner.output.try_send(OutputFrame { bytes: frame, _event_slot: event_slot }).map_err(
            |err| match err {
                TrySendError::Full(_) => QueueError::Full,
                TrySendError::Disconnected(_) => QueueError::Closed,
            },
        )
    }
}

pub(crate) struct OutputFrame {
    bytes: Vec<u8>,
    _event_slot: Option<EventQueueSlot>,
}

impl OutputFrame {
    /// The serialized frame, so tests in other modules can assert on replies.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

struct EventQueueSlot(Arc<AtomicUsize>);

impl EventQueueSlot {
    fn reserve(counter: Arc<AtomicUsize>) -> Option<Self> {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                (queued < MAX_SUBSCRIBER_EVENTS).then_some(queued + 1)
            })
            .ok()
            .map(|_| Self(counter))
    }
}

impl Drop for EventQueueSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Debug)]
enum QueueError {
    TooLarge,
    Full,
    Closed,
    Serialize(String),
}

impl fmt::Display for QueueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => formatter.write_str("frame is too large"),
            Self::Full => formatter.write_str("output queue is full"),
            Self::Closed => formatter.write_str("connection is closed"),
            Self::Serialize(message) => write!(formatter, "serialization failed: {message}"),
        }
    }
}

struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// IPC socket listener.
pub struct IpcListener {
    pub socket: LocalListener,
    event_proxy: EventSink,
    connection_count: Arc<AtomicUsize>,
    next_connection_id: AtomicU64,
}

impl IpcListener {
    pub fn new(_options: &Options, event_proxy: EventSink, path: &Path) -> Result<Self, IoError> {
        let socket = bind_socket(path)?;

        Ok(Self {
            socket,
            event_proxy,
            connection_count: Arc::new(AtomicUsize::new(0)),
            next_connection_id: AtomicU64::new(1),
        })
    }

    /// Accept and start one persistent full-duplex IPC session.
    pub fn process_message(&mut self) -> Result<(), IoError> {
        // `accept` verifies the peer's process owner in addition to the endpoint ACL/mode.
        let stream = self.socket.accept()?;

        let previous = self.connection_count.fetch_add(1, Ordering::AcqRel);
        if previous >= MAX_CONNECTIONS {
            self.connection_count.fetch_sub(1, Ordering::AcqRel);
            send_direct_error(
                stream,
                0,
                IpcError::new("limit_exceeded", "Vivido accepts at most 32 IPC connections"),
            );
            return Ok(());
        }

        let connection_id = self.next_connection_id.fetch_add(1, Ordering::Relaxed);
        spawn_connection(
            stream,
            connection_id,
            self.event_proxy.clone(),
            ConnectionGuard(self.connection_count.clone()),
        );
        Ok(())
    }
}

fn spawn_connection(
    stream: LocalStream,
    connection_id: u64,
    event_proxy: EventSink,
    guard: ConnectionGuard,
) {
    // The listener is nonblocking for the polling thread. Accepted sockets inherit that flag on
    // some Unix platforms (notably macOS), but each connection has a dedicated reader thread and
    // must block while the client waits for a reply before sending its next request.
    if let Err(err) = configure_connection(&stream) {
        error!("failed to configure IPC connection: {err}");
        return;
    }
    let writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(err) => {
            error!("failed to clone IPC connection: {err}");
            return;
        },
    };
    let shutdown = match stream.try_clone() {
        Ok(shutdown) => shutdown,
        Err(err) => {
            error!("failed to clone IPC connection shutdown handle: {err}");
            return;
        },
    };
    let (output, output_rx) = mpsc::sync_channel::<OutputFrame>(OUTPUT_QUEUE_FRAMES);
    let inner = Arc::new(ConnectionInner {
        id: connection_id,
        output,
        in_flight: Mutex::new(HashSet::new()),
        alive: AtomicBool::new(true),
        authority: Default::default(),
        shutdown: Mutex::new(Some(shutdown)),
    });
    let writer_inner = Arc::downgrade(&inner);
    thread::spawn_named("IPC writer", move || {
        supervise_ipc_worker("IPC writer worker panicked", &writer_inner, true, || {
            drain_ipc_output(writer, output_rx, IPC_WRITE_TIMEOUT);
        });
    });

    thread::spawn_named("IPC reader", move || {
        let _guard = guard;
        let _ = event_proxy.send_event(Event::new(EventType::IpcConnect(connection_id), None));
        let connection = IpcConnection { inner };
        supervise_ipc_worker(
            "IPC reader worker panicked",
            &Arc::downgrade(&connection.inner),
            false,
            || run_connection(stream, connection.clone(), &event_proxy),
        );
        let _ = event_proxy.send_event(Event::new(EventType::IpcDisconnect(connection_id), None));
    });
}

fn drain_ipc_output(
    mut writer: LocalStream,
    output: mpsc::Receiver<OutputFrame>,
    timeout: Duration,
) {
    if writer.set_write_timeout(Some(timeout)).is_err() {
        let _ = writer.shutdown();
        return;
    }
    for frame in output {
        if writer.write_all(&frame.bytes).and_then(|()| writer.flush()).is_err() {
            // A partially written JSON line cannot be followed by another reply.
            let _ = writer.shutdown();
            break;
        }
    }
}

/// Retire one connection on ordinary return or panic, without retaining its output sender.
fn supervise_ipc_worker(
    diagnostic: &'static str,
    connection: &std::sync::Weak<ConnectionInner>,
    close_on_return: bool,
    work: impl FnOnce(),
) {
    let fault = client_fault::catch(ClientFaultClass::Ipc, diagnostic, work).err();
    if let Some(fault) = &fault {
        error!(event = "ipc_worker_fault", fault_id = fault.id, class = "ipc";
            "IPC worker retired after an internal fault");
    }
    if let Some(inner) = connection.upgrade() {
        if close_on_return || fault.is_some() {
            IpcConnection { inner }.close();
        } else {
            // A normal reader return may have queued a final protocol error. Let the writer
            // flush it before it closes the transport; a panic always cancels immediately.
            inner.alive.store(false, Ordering::Release);
        }
    }
}

fn configure_connection(stream: &LocalStream) -> io::Result<()> {
    stream.set_nonblocking(false)
}

fn run_connection(stream: LocalStream, connection: IpcConnection, event_proxy: &EventSink) {
    let mut reader = BufReader::new(stream);
    let Some(first) = read_request_frame(&mut reader, &connection) else {
        return;
    };

    let first = match decode_request(&first) {
        Ok(first) => first,
        Err(error) => {
            connection.error(0, error);
            return;
        },
    };
    if first.version != PROTOCOL_VERSION {
        connection.error(
            first.id,
            IpcError::new("unsupported_version", "Vivido IPC requires protocol version 2")
                .with_data(json!({"supported_versions": [PROTOCOL_VERSION]})),
        );
        return;
    }
    if first.method != "hello" {
        connection.error(
            first.id,
            IpcError::new("invalid_request", "the first IPC request must be hello"),
        );
        return;
    }
    if !insert_request_id(&connection, first.id) {
        return;
    }
    // Resolve the handshake on the processor that owns this event sink. Embedding hosts may
    // have independent method claims and session identities in the same process.
    let hello = IpcRequest {
        connection: connection.clone(),
        id: first.id,
        method: first.method,
        params: first.params,
    };
    if event_proxy.send_event(Event::new(EventType::IpcRequest(hello), None)).is_err() {
        connection
            .error(first.id, IpcError::new("unsupported", "Vivido event loop is shutting down"));
        return;
    }

    while let Some(frame) = read_request_frame(&mut reader, &connection) {
        let request = match decode_request(&frame) {
            Ok(request) => request,
            Err(error) => {
                connection.protocol_error(0, error);
                continue;
            },
        };
        if !insert_request_id(&connection, request.id) {
            continue;
        }
        if request.version != PROTOCOL_VERSION {
            connection.error(
                request.id,
                IpcError::new("unsupported_version", "Vivido IPC requires protocol version 2"),
            );
            continue;
        }
        if request.method == "hello" {
            connection.error(
                request.id,
                IpcError::new("invalid_request", "hello is only valid as the first request"),
            );
            continue;
        }

        let ipc_request = IpcRequest {
            connection: connection.clone(),
            id: request.id,
            method: request.method,
            params: request.params,
        };
        if event_proxy.send_event(Event::new(EventType::IpcRequest(ipc_request), None)).is_err() {
            connection.error(
                request.id,
                IpcError::new("unsupported", "Vivido event loop is shutting down"),
            );
            break;
        }
    }
}

fn insert_request_id(connection: &IpcConnection, id: u64) -> bool {
    let mut in_flight = connection.inner.in_flight.lock().unwrap();
    if in_flight.contains(&id) {
        drop(in_flight);
        connection.protocol_error(
            id,
            IpcError::new("duplicate_request_id", format!("request ID {id} is already active")),
        );
        return false;
    }
    if in_flight.len() >= MAX_IN_FLIGHT_REQUESTS {
        drop(in_flight);
        connection.protocol_error(
            id,
            IpcError::new("limit_exceeded", "at most 64 requests may be in flight"),
        );
        return false;
    }
    in_flight.insert(id);
    true
}

fn read_request_frame<R: BufRead>(reader: &mut R, connection: &IpcConnection) -> Option<Vec<u8>> {
    let mut frame = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(_) => return None,
        };
        if available.is_empty() {
            return (!frame.is_empty()).then_some(frame);
        }
        let take =
            available.iter().position(|byte| *byte == b'\n').map_or(available.len(), |i| i + 1);
        let remaining = MAX_REQUEST_FRAME_BYTES.saturating_add(1).saturating_sub(frame.len());
        frame.extend_from_slice(&available[..take.min(remaining)]);
        reader.consume(take);
        if frame.len() > MAX_REQUEST_FRAME_BYTES || take > remaining {
            connection.protocol_error(
                0,
                IpcError::new("limit_exceeded", "IPC request frame exceeds 1 MiB"),
            );
            return None;
        }
        if frame.last() == Some(&b'\n') {
            return Some(frame);
        }
    }
}

fn decode_request(frame: &[u8]) -> Result<RequestEnvelope, IpcError> {
    serde_json::from_slice(frame)
        .map_err(|err| IpcError::new("invalid_request", format!("invalid IPC request: {err}")))
}

/// Concurrent ConPTY ceiling for `capabilities.limits`: the Windows desktop heap supports
/// roughly 64 sessions per process, while other platforms have no ConPTY ceiling (null).
fn max_conpty_windows() -> Value {
    #[cfg(windows)]
    {
        json!(64)
    }
    #[cfg(not(windows))]
    {
        Value::Null
    }
}

pub(crate) fn hello_result(
    options: &Options,
    host_methods: &std::collections::BTreeSet<String>,
    capabilities: &[MethodCapability],
) -> Value {
    json!({
        "server_version": env!("CARGO_PKG_VERSION"),
        "protocol_version": PROTOCOL_VERSION,
        // Lets an automation client tell a windowless instance from a windowed one without
        // inferring it from a failed `focus`.
        "headless": options.headless,
        "session": options.session,
        "automation_name": options.automation_name.as_ref().or(options.session.as_ref()),
        "methods": advertised_methods(host_methods),
        "method_capabilities": advertised_method_capabilities(host_methods, capabilities),
        "event_kinds": EVENT_KINDS,
        "error_codes": [
            "unsupported_version", "invalid_request", "invalid_params",
            "stale_target", "stale_state", "stale_action", "idempotency_conflict", "action_pending",
            "duplicate_request_id", "limit_exceeded", "window_not_found",
            "no_focused_window", "unsupported", "timeout", "sequence_gap", "pty_closed",
            "resize_mismatch", "focus_denied", "regex_invalid", "subscription_overflow", "exec_failed",
            "invalid_state", "client_fault"
        ],
        "limits": {
            "request_frame_bytes": MAX_REQUEST_FRAME_BYTES,
            "reply_event_frame_bytes": MAX_REPLY_FRAME_BYTES,
            "connections": MAX_CONNECTIONS,
            "in_flight_requests_per_connection": MAX_IN_FLIGHT_REQUESTS,
            "subscriptions": MAX_SUBSCRIPTIONS,
            "queued_events_per_subscriber": MAX_SUBSCRIBER_EVENTS,
            "transcript_bytes_per_window": 1024 * 1024,
            "event_replay_bytes": 4 * 1024 * 1024,
            "event_replay_count": 4096,
            "max_conpty_windows": max_conpty_windows(),
        }
    })
}

fn send_direct_error(mut stream: LocalStream, id: u64, error: IpcError) {
    let response = ResponseEnvelope::error(id, error);
    if let Ok(mut frame) = serde_json::to_vec(&response) {
        frame.push(b'\n');
        let _ = stream.write_all(&frame);
    }
}

/// Bind and secure the Vivido IPC socket.
fn bind_socket(path: &Path) -> io::Result<LocalListener> {
    let socket = LocalListener::bind(path)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

const AUTOMATION_PLAN_VERSION: u16 = 1;
/// Declarative plans: the same method/params steps plus per-step `assert` checks.
const AUTOMATION_PLAN_VERSION_2: u16 = 2;
const MAX_AUTOMATION_PLAN_STEPS: usize = 256;
/// Bounds for failure excerpts (assertion observations, spawn stderr) in reports.
const MAX_REPORT_EXCERPT_CHARS: usize = 2_000;
const MAX_PLAN_NAME_BYTES: usize = 64;

struct AutomationClient {
    stream: LocalStream,
    reader: BufReader<LocalStream>,
    hello: Value,
    next_request_id: u64,
}

impl AutomationClient {
    fn connect(socket: Option<PathBuf>, target: Option<&str>) -> io::Result<Self> {
        let mut stream = find_socket(socket, target)?;
        stream.set_nonblocking(false)?;
        let mut reader = BufReader::new(stream.try_clone()?);
        send_client_request(&mut stream, 1, "hello", json!({}))?;
        let hello = read_client_response(&mut reader, 1)?;
        Ok(Self { stream, reader, hello, next_request_id: 2 })
    }

    fn request(&mut self, method: &str, params: Value) -> io::Result<Value> {
        validate_method_name(method)?;
        grant_focus_activation_for_method(&self.stream, method);
        let id = self.next_request_id;
        self.next_request_id = self
            .next_request_id
            .checked_add(1)
            .ok_or_else(|| IoError::other("IPC request ID exhausted"))?;
        send_client_request(&mut self.stream, id, method, params)?;
        read_client_response(&mut self.reader, id)
    }
}

fn validate_method_name(method: &str) -> io::Result<()> {
    if method.is_empty()
        || method.len() > 128
        || !method.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            "IPC method must contain 1-128 ASCII letters, digits, or underscores",
        ));
    }
    Ok(())
}

fn read_plan(options: &IpcRunPlan) -> io::Result<IpcAutomationPlan> {
    match options.file.as_deref() {
        Some(path) if path != Path::new("-") => load_plan_file(path, 0, &mut Vec::new()),
        _ => {
            let mut bytes = Vec::new();
            io::stdin().take((MAX_REQUEST_FRAME_BYTES + 1) as u64).read_to_end(&mut bytes)?;
            if bytes.len() > MAX_REQUEST_FRAME_BYTES {
                return Err(IoError::new(ErrorKind::InvalidInput, "automation plan exceeds 1 MiB"));
            }
            let plan: IpcAutomationPlan = serde_json::from_slice(&bytes).map_err(|error| {
                IoError::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "invalid plan JSON at line {}, column {}",
                        error.line(),
                        error.column()
                    ),
                )
            })?;
            if !plan.include.is_empty() {
                return Err(IoError::new(
                    ErrorKind::InvalidInput,
                    "plan includes require --file; standard input has no directory to resolve them",
                ));
            }
            Ok(plan)
        },
    }
}

/// Load one plan file, flattening `include` depth-first with cycle detection.
///
/// Included steps run first in include order; later includes and finally the including file
/// itself override variables, while secret names union. Step IDs must still be unique after
/// flattening, enforced by plan validation.
fn load_plan_file(
    path: &Path,
    depth: usize,
    stack: &mut Vec<PathBuf>,
) -> io::Result<IpcAutomationPlan> {
    if depth > MAX_PLAN_INCLUDE_DEPTH {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!("plan includes nest deeper than {MAX_PLAN_INCLUDE_DEPTH}"),
        ));
    }
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        IoError::new(
            ErrorKind::InvalidInput,
            format!("cannot load plan {}: {error}", path.display()),
        )
    })?;
    if stack.contains(&canonical) {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!("cyclic plan include of {}", path.display()),
        ));
    }
    stack.push(canonical);
    let result = load_plan_file_inner(path, depth, stack);
    stack.pop();
    result
}

fn load_plan_file_inner(
    path: &Path,
    depth: usize,
    stack: &mut Vec<PathBuf>,
) -> io::Result<IpcAutomationPlan> {
    let mut bytes = Vec::new();
    fs::File::open(path)?.take((MAX_REQUEST_FRAME_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_REQUEST_FRAME_BYTES {
        return Err(IoError::new(ErrorKind::InvalidInput, "automation plan exceeds 1 MiB"));
    }
    let mut plan: IpcAutomationPlan = serde_json::from_slice(&bytes).map_err(|error| {
        IoError::new(
            ErrorKind::InvalidInput,
            format!("invalid plan JSON at line {}, column {}", error.line(), error.column()),
        )
    })?;
    if plan.vars.len() > MAX_PLAN_VARS {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!("automation plan exceeds {MAX_PLAN_VARS} variables"),
        ));
    }
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let mut steps = Vec::new();
    let mut vars = BTreeMap::new();
    let mut secrets = Vec::new();
    for include in std::mem::take(&mut plan.include) {
        let child = load_plan_file(&base.join(include), depth + 1, stack)?;
        steps.extend(child.steps);
        vars.extend(child.vars);
        for secret in child.secrets {
            if !secrets.contains(&secret) {
                secrets.push(secret);
            }
        }
    }
    steps.extend(plan.steps);
    vars.extend(plan.vars);
    for secret in plan.secrets {
        if !secrets.contains(&secret) {
            secrets.push(secret);
        }
    }
    if vars.len() > MAX_PLAN_VARS {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!("automation plan exceeds {MAX_PLAN_VARS} variables"),
        ));
    }
    plan.steps = steps;
    plan.vars = vars;
    plan.secrets = secrets;
    Ok(plan)
}

/// Maximum `include` nesting when loading an automation plan.
const MAX_PLAN_INCLUDE_DEPTH: usize = 8;
/// Maximum variables in one automation plan after `--set` overrides.
const MAX_PLAN_VARS: usize = 256;
/// Maximum bytes in one plan variable value.
const MAX_PLAN_VAR_VALUE_BYTES: usize = 16 * 1024;
/// Maximum secret names in one automation plan.
const MAX_PLAN_SECRETS: usize = 64;

/// Whether a plan variable name is usable inside `${...}` references.
fn valid_plan_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Parse `--set KEY=VALUE` bindings.
fn parse_plan_set(sets: &[String]) -> io::Result<BTreeMap<String, String>> {
    let mut vars = BTreeMap::new();
    for set in sets {
        let (key, value) = set.split_once('=').ok_or_else(|| {
            IoError::new(ErrorKind::InvalidInput, format!("--set {set:?} must be KEY=VALUE"))
        })?;
        if !valid_plan_var_name(key) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("--set has invalid variable name {key:?}"),
            ));
        }
        if value.len() > MAX_PLAN_VAR_VALUE_BYTES {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("--set value for {key:?} exceeds 16 KiB"),
            ));
        }
        vars.insert(key.to_owned(), value.to_owned());
    }
    Ok(vars)
}

/// Substitute `${name}` variables in one plan value, leaving `$ref` aliases alone.
///
/// `$ref` objects name step bindings, a separate namespace resolved at execution; touching
/// them here would confuse bindings with variables.
fn substitute_plan_vars(
    value: &Value,
    vars: &BTreeMap<String, String>,
    step_id: &str,
) -> io::Result<Value> {
    match value {
        Value::String(text) => substitute_plan_text(text, vars, step_id).map(Value::String),
        Value::Array(values) => values
            .iter()
            .map(|value| substitute_plan_vars(value, vars, step_id))
            .collect::<io::Result<Vec<_>>>()
            .map(Value::Array),
        Value::Object(map) if map.len() == 1 && map.contains_key("$ref") => Ok(value.clone()),
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| {
                Ok((
                    substitute_plan_text(key, vars, step_id)?,
                    substitute_plan_vars(value, vars, step_id)?,
                ))
            })
            .collect::<io::Result<serde_json::Map<_, _>>>()
            .map(Value::Object),
        _ => Ok(value.clone()),
    }
}

/// Substitute `${name}` variables in one string.
fn substitute_plan_text(
    text: &str,
    vars: &BTreeMap<String, String>,
    step_id: &str,
) -> io::Result<String> {
    let mut substituted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        substituted.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after.find('}').ok_or_else(|| {
            IoError::new(
                ErrorKind::InvalidInput,
                format!("step {step_id:?} has an unterminated variable reference"),
            )
        })?;
        let name = &after[..end];
        if !valid_plan_var_name(name) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("step {step_id:?} has an invalid variable reference ${{{name}}}"),
            ));
        }
        let value = vars.get(name).ok_or_else(|| {
            IoError::new(
                ErrorKind::InvalidInput,
                format!("step {step_id:?} references unknown plan variable {name:?}"),
            )
        })?;
        substituted.push_str(value);
        rest = &after[end + 1..];
    }
    substituted.push_str(rest);
    Ok(substituted)
}

/// Substitute variables in a typed step field via a JSON round trip.
fn substitute_plan_field<T>(
    field: &T,
    vars: &BTreeMap<String, String>,
    step_id: &str,
) -> io::Result<T>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let substituted =
        substitute_plan_vars(&serde_json::to_value(field).map_err(IoError::other)?, vars, step_id)?;
    serde_json::from_value(substituted).map_err(|error| {
        IoError::new(
            ErrorKind::InvalidInput,
            format!("substituted field in step {step_id:?} is invalid: {error}"),
        )
    })
}

/// Substitute variables in every user-string field of one plan step.
///
/// Method and step IDs stay literal, `$ref` objects and alias references keep the binding
/// namespace, and everything else — params, assertions, conditions, bind pointers, and
/// verification targets — resolves against plan `vars` with `--set` overrides.
fn substitute_step_vars(
    step: &IpcAutomationPlanStep,
    vars: &BTreeMap<String, String>,
) -> io::Result<IpcAutomationPlanStep> {
    let mut step = step.clone();
    step.params = substitute_plan_vars(&step.params, vars, &step.id)?;
    if step.assert.is_some() {
        step.assert =
            Some(substitute_plan_field(step.assert.as_ref().expect("checked"), vars, &step.id)?);
    }
    if let Some(when) = &step.when {
        step.when = Some(crate::cli::IpcPlanCondition {
            reference: when.reference.clone(),
            equals: substitute_plan_vars(&when.equals, vars, &step.id)?,
        });
    }
    step.bind = step
        .bind
        .iter()
        .map(|(alias, pointer)| Ok((alias.clone(), substitute_plan_text(pointer, vars, &step.id)?)))
        .collect::<io::Result<_>>()?;
    if step.verify.is_some() {
        step.verify =
            Some(substitute_plan_field(step.verify.as_ref().expect("checked"), vars, &step.id)?);
    }
    Ok(step)
}

/// Merge `--set` over plan `vars`, substitute every step, and collect secret values.
///
/// Returns the secret values for report redaction, longest first so overlapping values mask
/// completely. Fails closed: an unknown secret name is an error rather than silently
/// unredacted output.
fn apply_plan_bindings(
    plan: &mut IpcAutomationPlan,
    sets: &BTreeMap<String, String>,
) -> io::Result<Vec<String>> {
    for (key, value) in plan.vars.iter().chain(sets.iter()) {
        if !valid_plan_var_name(key) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("plan has invalid variable name {key:?}"),
            ));
        }
        if value.len() > MAX_PLAN_VAR_VALUE_BYTES {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("plan value for {key:?} exceeds 16 KiB"),
            ));
        }
    }
    if plan.vars.len() + sets.len() > MAX_PLAN_VARS {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!("automation plan exceeds {MAX_PLAN_VARS} variables"),
        ));
    }
    if plan.secrets.len() > MAX_PLAN_SECRETS {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!("automation plan exceeds {MAX_PLAN_SECRETS} secrets"),
        ));
    }
    let mut vars = plan.vars.clone();
    vars.extend(sets.iter().map(|(key, value)| (key.clone(), value.clone())));
    for name in &plan.secrets {
        if !valid_plan_var_name(name) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("plan has invalid secret name {name:?}"),
            ));
        }
        if !vars.contains_key(name) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("plan secret {name:?} has no value in vars or --set"),
            ));
        }
    }
    plan.steps = plan
        .steps
        .iter()
        .map(|step| substitute_step_vars(step, &vars))
        .collect::<io::Result<_>>()?;
    plan.vars = vars;
    let mut secrets: Vec<String> = plan
        .secrets
        .iter()
        .filter_map(|name| plan.vars.get(name))
        .filter(|value| !value.is_empty())
        .cloned()
        .collect();
    secrets.sort();
    secrets.dedup();
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    Ok(secrets)
}

fn valid_plan_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PLAN_NAME_BYTES
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn collect_references(value: &Value, references: &mut Vec<String>) -> io::Result<()> {
    match value {
        Value::Array(values) => {
            for value in values {
                collect_references(value, references)?;
            }
        },
        Value::Object(map) if map.len() == 1 && map.contains_key("$ref") => {
            let reference = map["$ref"].as_str().ok_or_else(|| {
                IoError::new(ErrorKind::InvalidInput, "$ref value must be a string")
            })?;
            references.push(reference.to_owned());
        },
        Value::Object(map) => {
            for value in map.values() {
                collect_references(value, references)?;
            }
        },
        _ => (),
    }
    Ok(())
}

fn validate_plan(plan: &IpcAutomationPlan, methods: &HashSet<String>) -> io::Result<()> {
    if plan.version != AUTOMATION_PLAN_VERSION && plan.version != AUTOMATION_PLAN_VERSION_2 {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!(
                "unsupported automation plan version {}; expected {AUTOMATION_PLAN_VERSION} or {AUTOMATION_PLAN_VERSION_2}",
                plan.version
            ),
        ));
    }
    if plan.steps.is_empty() || plan.steps.len() > MAX_AUTOMATION_PLAN_STEPS {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!("automation plan must contain 1 through {MAX_AUTOMATION_PLAN_STEPS} steps"),
        ));
    }

    let mut ids = HashSet::new();
    let mut aliases = HashSet::new();
    for step in &plan.steps {
        if !valid_plan_name(&step.id) || !ids.insert(step.id.clone()) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("invalid or duplicate plan step ID {:?}", step.id),
            ));
        }
        validate_method_name(&step.method)?;
        if step.method == "hello" || !methods.contains(&step.method) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("plan step {:?} uses unsupported method {:?}", step.id, step.method),
            ));
        }
        if !step.params.is_object() {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("plan step {:?} params must be a JSON object", step.id),
            ));
        }
        let mut references = Vec::new();
        collect_references(&step.params, &mut references)?;
        if let Some(verification) = &step.verify {
            collect_references(&verification.window_id, &mut references)?;
            if !(1..=86_400_000).contains(&verification.timeout) {
                return Err(IoError::new(
                    ErrorKind::InvalidInput,
                    format!("plan step {:?} verification timeout is invalid", step.id),
                ));
            }
        }
        if let Some(assertion) = &step.assert {
            validate_assertion(&step.id, assertion)?;
            if let Some(window_id) = &assertion.window_id {
                collect_references(window_id, &mut references)?;
            }
        }
        if let Some(condition) = &step.when {
            references.push(condition.reference.clone());
        }
        if let Some(reference) = references.iter().find(|reference| !aliases.contains(*reference)) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                format!("plan step {:?} has unavailable reference {:?}", step.id, reference),
            ));
        }
        for (alias, pointer) in &step.bind {
            if !valid_plan_name(alias) || !aliases.insert(alias.clone()) {
                return Err(IoError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid or duplicate plan alias {alias:?}"),
                ));
            }
            if !pointer.is_empty() && !pointer.starts_with('/') {
                return Err(IoError::new(
                    ErrorKind::InvalidInput,
                    format!("binding {alias:?} must use a JSON Pointer"),
                ));
            }
        }
    }
    Ok(())
}

/// Validate one step assertion without executing anything.
fn validate_assertion(step_id: &str, assertion: &crate::cli::IpcPlanAssertion) -> io::Result<()> {
    let invalid = |reason: &str| {
        IoError::new(
            ErrorKind::InvalidInput,
            format!("plan step {step_id:?} assertion is invalid: {reason}"),
        )
    };
    if assertion.text_contains.as_ref().is_some_and(String::is_empty) {
        return Err(invalid("text_contains must not be empty"));
    }
    if assertion.text_contains.is_some() && assertion.window_id.is_none() {
        return Err(invalid("a text assertion needs window_id"));
    }
    if !(1..=86_400_000).contains(&assertion.timeout_ms) {
        return Err(invalid("timeout_ms must be 1 ms through 24 hours"));
    }
    if assertion.lines_from_bottom.is_some_and(|rows| rows == 0 || rows > 1000) {
        return Err(invalid("lines_from_bottom must be 1 through 1000"));
    }
    match (&assertion.result_pointer, &assertion.result_equals) {
        (None, None) => {},
        (Some(pointer), Some(_)) if pointer.is_empty() || pointer.starts_with('/') => {},
        _ => {
            return Err(invalid(
                "result_pointer (a JSON Pointer) and result_equals must be given together",
            ));
        },
    }
    if assertion.text_contains.is_none() && assertion.result_equals.is_none() {
        return Err(invalid("nothing to check: give text_contains or result_equals"));
    }
    Ok(())
}

/// Evaluate one step assertion against the live session after a successful action.
fn evaluate_plan_assertion(
    client: &mut AutomationClient,
    aliases: &BTreeMap<String, Value>,
    step_id: &str,
    action: &Value,
    assertion: &crate::cli::IpcPlanAssertion,
) -> io::Result<()> {
    if let (Some(pointer), Some(expected)) = (&assertion.result_pointer, &assertion.result_equals) {
        let actual = if pointer.is_empty() { Some(action) } else { action.pointer(pointer) };
        if actual != Some(expected) {
            let observed =
                actual.map(|actual| format!("{actual}")).unwrap_or_else(|| String::from("absent"));
            return Err(IoError::other(format!(
                "plan step {step_id:?} assertion failed: result{pointer:?} is {}, expected {expected}",
                truncate_excerpt(&observed),
            )));
        }
    }
    if let Some(expected) = &assertion.text_contains {
        let window_id = assertion
            .window_id
            .as_ref()
            .map(|window_id| resolve_plan_references(window_id, aliases))
            .transpose()?
            .and_then(|window_id| window_id.as_u64())
            .ok_or_else(|| {
                IoError::new(
                    ErrorKind::InvalidInput,
                    format!("plan step {step_id:?} assertion window_id is not u64"),
                )
            })?;
        let target = json!({"window_id": window_id});
        // Wait on the full viewport, then check the scope: a match outside the requested
        // rows must fail the assertion rather than silently pass it.
        let wait = client.request(
            "wait_text",
            json!({"text": expected, "common": {"timeout": assertion.timeout_ms, "target": target}}),
        );
        if let Err(error) = wait {
            let observed = client
                .request(
                    "get_text",
                    json!({"rows": assertion.lines_from_bottom, "window_id": window_id}),
                )
                .ok()
                .and_then(|reply| reply.get("text").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_default();
            return Err(IoError::other(format!(
                "plan step {step_id:?} assertion failed: terminal never showed {expected:?} ({error}); observed: {:?}",
                truncate_excerpt(&observed),
            )));
        }
        let observed = client
            .request(
                "get_text",
                json!({"rows": assertion.lines_from_bottom, "window_id": window_id}),
            )?
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !observed.contains(expected) {
            return Err(IoError::other(format!(
                "plan step {step_id:?} assertion failed: {expected:?} matched outside the last {:?} rows; observed: {:?}",
                assertion.lines_from_bottom,
                truncate_excerpt(&observed),
            )));
        }
    }
    Ok(())
}

/// Mask substituted for secret plan values in reports and excerpts.
const PLAN_SECRET_MASK: &str = "***";

/// Replace every secret value in reporting text with a fixed mask.
///
/// Empty values are skipped: masking the empty string would wedge the mask between every
/// character. With no secrets this returns the text untouched, keeping secret-free plans on
/// the exact previous code path.
fn redact_secret_text(text: &str, secrets: &[String]) -> String {
    if secrets.is_empty() {
        return text.to_owned();
    }
    let mut redacted = text.to_owned();
    for secret in secrets {
        if secret.is_empty() {
            continue;
        }
        redacted = redacted.replace(secret, PLAN_SECRET_MASK);
    }
    redacted
}

/// Bound failure excerpts so a fullscreen of unexpected output cannot flood the report.
fn truncate_excerpt(text: &str) -> String {
    if text.chars().count() <= MAX_REPORT_EXCERPT_CHARS {
        return text.to_owned();
    }
    let kept: String = text.chars().take(MAX_REPORT_EXCERPT_CHARS).collect();
    format!("{kept}…[truncated]")
}

fn resolve_plan_references(value: &Value, aliases: &BTreeMap<String, Value>) -> io::Result<Value> {
    match value {
        Value::Array(values) => values
            .iter()
            .map(|value| resolve_plan_references(value, aliases))
            .collect::<io::Result<Vec<_>>>()
            .map(Value::Array),
        Value::Object(map) if map.len() == 1 && map.contains_key("$ref") => {
            let reference = map["$ref"].as_str().ok_or_else(|| {
                IoError::new(ErrorKind::InvalidInput, "$ref value must be a string")
            })?;
            aliases.get(reference).cloned().ok_or_else(|| {
                IoError::new(
                    ErrorKind::InvalidInput,
                    format!("plan reference {reference:?} is unavailable"),
                )
            })
        },
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| Ok((key.clone(), resolve_plan_references(value, aliases)?)))
            .collect::<io::Result<serde_json::Map<_, _>>>()
            .map(Value::Object),
        _ => Ok(value.clone()),
    }
}

fn plan_capabilities(hello: &Value) -> io::Result<Vec<MethodCapability>> {
    if let Some(capabilities) = hello.get("method_capabilities") {
        return serde_json::from_value(capabilities.clone()).map_err(|error| {
            IoError::new(ErrorKind::InvalidData, format!("invalid method capabilities: {error}"))
        });
    }
    Ok(hello
        .get("methods")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|name| {
            let (class, mutating) = method_class(name);
            MethodCapability { name: name.to_owned(), class, mutating, host_claimed: false }
        })
        .collect())
}

fn write_plan_event(output: &mut impl Write, value: Value) -> io::Result<()> {
    write_json_to(output, &value)?;
    output.flush()
}

fn resolve_verification_window(
    step: &IpcAutomationPlanStep,
    aliases: &BTreeMap<String, Value>,
) -> io::Result<Option<(u64, u64, bool)>> {
    let Some(verification) = &step.verify else {
        return Ok(None);
    };
    let window_id =
        resolve_plan_references(&verification.window_id, aliases)?.as_u64().ok_or_else(|| {
            IoError::new(ErrorKind::InvalidInput, "verification window_id is not u64")
        })?;
    Ok(Some((window_id, verification.timeout, verification.screenshot)))
}

/// Execute an automation plan, returning the outcome plus per-step records for reports.
///
/// Records come back on every path — including abort-early failures — so callers can render
/// JUnit or capture failure evidence without re-running the plan.
fn run_plan(
    socket: Option<PathBuf>,
    target: Option<&str>,
    options: &IpcRunPlan,
) -> (io::Result<()>, Vec<PlanStepRecord>) {
    let mut plan = match read_plan(options) {
        Ok(plan) => plan,
        Err(error) => return (Err(error), Vec::new()),
    };
    if options.include_failure_content && !plan.secrets.is_empty() {
        return (
            Err(IoError::new(
                ErrorKind::InvalidInput,
                "content-bearing failure dumps are unavailable for plans that declare secrets",
            )),
            Vec::new(),
        );
    }
    let protected = !plan.secrets.is_empty();
    let plan_error = |error: io::Error| {
        if protected {
            IoError::new(error.kind(), "invalid protected plan or variable bindings")
        } else {
            error
        }
    };
    let sets = match parse_plan_set(&options.set) {
        Ok(sets) => sets,
        Err(error) => return (Err(plan_error(error)), Vec::new()),
    };
    let secrets = match apply_plan_bindings(&mut plan, &sets) {
        Ok(secrets) => secrets,
        Err(error) => return (Err(plan_error(error)), Vec::new()),
    };
    if !plan.secrets.is_empty()
        && plan.steps.iter().any(|step| {
            step.method == "screenshot"
                || step.verify.as_ref().is_some_and(|verify| verify.screenshot)
        })
    {
        return (
            Err(IoError::new(
                ErrorKind::InvalidInput,
                "screenshots are unavailable for plans that declare secrets",
            )),
            Vec::new(),
        );
    }
    let file_report = match report_destination(options.report, &options.output, options.dry_run) {
        Ok(destination) => destination,
        Err(error) => return (Err(error), Vec::new()),
    };
    let mut client = match AutomationClient::connect(socket, target) {
        Ok(client) => client,
        Err(error) => return (Err(error), Vec::new()),
    };
    let capabilities = match plan_capabilities(&client.hello) {
        Ok(capabilities) => capabilities,
        Err(error) => return (Err(error), Vec::new()),
    };
    let methods =
        capabilities.iter().map(|capability| capability.name.clone()).collect::<HashSet<_>>();
    if let Err(error) = validate_plan(&plan, &methods) {
        return (Err(plan_error(error)), Vec::new());
    }
    let classes = capabilities
        .iter()
        .map(|capability| (capability.name.as_str(), capability))
        .collect::<HashMap<_, _>>();
    let suite = plan.name.clone().unwrap_or_else(|| {
        options
            .file
            .as_ref()
            .and_then(|file| file.file_stem())
            .and_then(|stem| stem.to_str())
            .unwrap_or("vivido-plan")
            .to_owned()
    });
    let suite = redact_secret_text(&suite, &secrets);
    let mut output = io::stdout().lock();
    if let Err(error) = write_plan_event(
        &mut output,
        json!({"type":"plan_started","version":plan.version,"name":suite,"steps":plan.steps.len(),"mode":if options.dry_run {"dry_run"} else if options.preflight {"preflight"} else {"execute"}}),
    ) {
        return (Err(error), Vec::new());
    }

    let mut aliases = BTreeMap::new();
    let mut failures = 0_u64;
    let mut records = Vec::new();
    for step in &plan.steps {
        let capability = classes[step.method.as_str()];
        let step_started = std::time::Instant::now();
        if options.dry_run {
            if let Err(error) = write_plan_event(
                &mut output,
                json!({"type":"step","id":step.id,"method":step.method,"class":capability.class,"mutating":capability.mutating,"status":"planned"}),
            ) {
                return (Err(error), records);
            }
            continue;
        }
        if options.preflight && capability.mutating {
            if let Err(error) = write_plan_event(
                &mut output,
                json!({"type":"step","id":step.id,"method":step.method,"class":capability.class,"mutating":true,"status":"skipped","reason":"preflight_mutation"}),
            ) {
                return (Err(error), records);
            }
            records.push(PlanStepRecord::skipped(step, "preflight_mutation", &step_started));
            continue;
        }
        if options.preflight {
            let mut references = Vec::new();
            if let Err(error) = collect_references(&step.params, &mut references).and_then(|()| {
                match &step.verify {
                    Some(verification) => {
                        collect_references(&verification.window_id, &mut references)
                    },
                    None => Ok(()),
                }
            }) {
                return (Err(error), records);
            }
            if let Some(condition) = &step.when {
                references.push(condition.reference.clone());
            }
            if references.iter().any(|reference| !aliases.contains_key(reference)) {
                if let Err(error) = write_plan_event(
                    &mut output,
                    json!({"type":"step","id":step.id,"method":step.method,"status":"skipped","reason":"dependency_unavailable"}),
                ) {
                    return (Err(error), records);
                }
                records.push(PlanStepRecord::skipped(
                    step,
                    "dependency_unavailable",
                    &step_started,
                ));
                continue;
            }
        }
        if let Some(condition) = &step.when
            && aliases.get(&condition.reference) != Some(&condition.equals)
        {
            if let Err(error) = write_plan_event(
                &mut output,
                json!({"type":"step","id":step.id,"method":step.method,"status":"skipped","reason":"condition_false"}),
            ) {
                return (Err(error), records);
            }
            records.push(PlanStepRecord::skipped(step, "condition_false", &step_started));
            continue;
        }

        let execution = (|| -> io::Result<Value> {
            let params = resolve_plan_references(&step.params, &aliases)?;
            if serde_json::to_vec(&params).map_err(IoError::other)?.len() > MAX_REQUEST_FRAME_BYTES
            {
                return Err(IoError::new(
                    ErrorKind::InvalidInput,
                    format!("resolved params for step {:?} exceed 1 MiB", step.id),
                ));
            }
            let verification = resolve_verification_window(step, &aliases)?;
            let before_frame = if let Some((window_id, _, _)) = verification {
                Some(
                    client
                        .request("inspect", json!({"window_id":window_id}))?
                        .pointer("/window/sequences/frame")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| {
                            IoError::new(
                                ErrorKind::InvalidData,
                                "inspect reply is missing frame sequence",
                            )
                        })?,
                )
            } else {
                None
            };
            let action = client.request(&step.method, params)?;
            let mut result = json!({"action":action});
            if let Some((window_id, timeout, screenshot)) = verification {
                let mut verification_result = serde_json::Map::new();
                if step.verify.as_ref().is_some_and(|verification| verification.frame_changed) {
                    let frame = client.request(
                        "wait_frame",
                        json!({"after_frame":before_frame,"common":{"timeout":timeout,"target":{"window_id":window_id}}}),
                    )?;
                    verification_result.insert("frame".into(), frame);
                }
                if screenshot {
                    let screenshot =
                        client.request("screenshot", json!({"window_id":window_id}))?;
                    verification_result.insert("screenshot".into(), screenshot);
                }
                result["verification"] = Value::Object(verification_result);
            }
            Ok(result)
        })();

        let outcome = match execution {
            Ok(result) => {
                let binding_source = result.get("action").unwrap_or(&result);
                let binding_result = step.bind.iter().try_for_each(|(alias, pointer)| {
                    let value = if pointer.is_empty() {
                        Some(binding_source)
                    } else {
                        binding_source.pointer(pointer)
                    }
                    .ok_or_else(|| {
                        IoError::new(
                            ErrorKind::InvalidData,
                            format!("step {:?} result has no binding pointer {pointer:?}", step.id),
                        )
                    })?;
                    aliases.insert(alias.clone(), value.clone());
                    Ok::<_, io::Error>(())
                });
                match binding_result {
                    Ok(()) => {
                        if let Some(assertion) = &step.assert {
                            let action = result.get("action").unwrap_or(&result);
                            evaluate_plan_assertion(
                                &mut client,
                                &aliases,
                                &step.id,
                                action,
                                assertion,
                            )
                            .map(|()| result)
                            .map_err(|error| IoError::other(format!("assertion failed: {error}")))
                        } else {
                            Ok(result)
                        }
                    },
                    Err(error) => Err(error),
                }
            },
            Err(error) => Err(error),
        };
        match outcome {
            Ok(mut result) => {
                // Action results echo terminal text, which replays anything the step typed:
                // mask secrets before the result reaches NDJSON.
                if !plan.secrets.is_empty() {
                    // A split grid or encoded transcript cannot be safely scrubbed as strings.
                    result = json!({"redacted":true});
                }
                if let Err(error) = write_plan_event(
                    &mut output,
                    json!({"type":"step","id":step.id,"method":step.method,"class":capability.class,"mutating":capability.mutating,"status":"ok","result":result}),
                ) {
                    return (Err(error), records);
                }
                records.push(PlanStepRecord::ok(step, &step_started));
            },
            Err(error) => {
                failures = failures.saturating_add(1);
                // Assertion messages quote the expected plan text and the observed terminal
                // text; either can carry a secret, so mask before reporting or recording.
                let message = if plan.secrets.is_empty() {
                    truncate_excerpt(&error.to_string())
                } else {
                    "protected step failed; terminal content withheld".to_owned()
                };
                if let Err(error) = write_plan_event(
                    &mut output,
                    json!({"type":"step","id":step.id,"method":step.method,"status":"error","error":message}),
                ) {
                    return (Err(error), records);
                }
                if let Some(dir) = &options.on_failure_dump {
                    let window = assert_window_id(step, &aliases).or_else(|| {
                        client
                            .request("list_windows", json!({}))
                            .ok()
                            .and_then(|reply| {
                                reply.get("windows").and_then(Value::as_array)?.first().cloned()
                            })
                            .and_then(|window| window.get("window_id").and_then(Value::as_u64))
                    });
                    match window {
                        Some(window) => {
                            let files = write_failure_dump(
                                &mut client,
                                dir,
                                &step.id,
                                &step.method,
                                window,
                                options.include_failure_content,
                            );
                            if !files.is_empty()
                                && let Err(error) = write_plan_event(
                                    &mut output,
                                    json!({"type":"failure_dump","id":step.id,"dir":dir,"files":files}),
                                )
                            {
                                return (Err(error), records);
                            }
                        },
                        None => eprintln!(
                            "run-plan: step {:?} failed but the session has no window to dump",
                            step.id
                        ),
                    }
                }
                let window = assert_window_id(step, &aliases);
                records.push(PlanStepRecord::error(step, &message, window, &step_started));
                if step.on_error == IpcPlanErrorPolicy::Abort {
                    if let Err(error) = write_plan_event(
                        &mut output,
                        json!({"type":"plan_completed","status":"failed","failures":failures}),
                    ) {
                        return (Err(error), records);
                    }
                    if let Err(error) =
                        write_file_report(options.report, &file_report, &suite, &records, failures)
                    {
                        return (Err(error), records);
                    }
                    return (
                        Err(IoError::other(format!(
                            "automation plan failed at step {:?}",
                            step.id
                        ))),
                        records,
                    );
                }
            },
        }
    }

    if let Err(error) = write_plan_event(
        &mut output,
        json!({"type":"plan_completed","status":if failures == 0 {"ok"} else {"completed_with_errors"},"failures":failures}),
    ) {
        return (Err(error), records);
    }
    if let Err(error) = write_file_report(options.report, &file_report, &suite, &records, failures)
    {
        return (Err(error), records);
    }
    let outcome = if failures == 0 {
        Ok(())
    } else {
        Err(IoError::other("automation plan completed with errors"))
    };
    (outcome, records)
}

/// One executed plan step as recorded for the JUnit/SARIF report and failure captures.
pub(crate) struct PlanStepRecord {
    id: String,
    method: String,
    elapsed_secs: f64,
    outcome: PlanStepOutcome,
}

pub(crate) enum PlanStepOutcome {
    Ok,
    Error { message: String, window: Option<u64> },
    Skipped(String),
}

impl PlanStepRecord {
    fn ok(step: &IpcAutomationPlanStep, started: &std::time::Instant) -> Self {
        Self {
            id: step.id.clone(),
            method: step.method.clone(),
            elapsed_secs: started.elapsed().as_secs_f64(),
            outcome: PlanStepOutcome::Ok,
        }
    }

    fn error(
        step: &IpcAutomationPlanStep,
        message: &str,
        window: Option<u64>,
        started: &std::time::Instant,
    ) -> Self {
        Self {
            id: step.id.clone(),
            method: step.method.clone(),
            elapsed_secs: started.elapsed().as_secs_f64(),
            outcome: PlanStepOutcome::Error { message: message.to_owned(), window },
        }
    }

    fn skipped(step: &IpcAutomationPlanStep, reason: &str, started: &std::time::Instant) -> Self {
        Self {
            id: step.id.clone(),
            method: step.method.clone(),
            elapsed_secs: started.elapsed().as_secs_f64(),
            outcome: PlanStepOutcome::Skipped(reason.to_owned()),
        }
    }
}

/// Window an assertion reads, after resolving `$ref` aliases.
///
/// A step whose assertion has no window contributes no capture target; the runner then falls
/// back to the session's first window.
fn assert_window_id(
    step: &IpcAutomationPlanStep,
    aliases: &BTreeMap<String, Value>,
) -> Option<u64> {
    step.assert
        .as_ref()?
        .window_id
        .as_ref()
        .and_then(|window_id| resolve_plan_references(window_id, aliases).ok())
        .and_then(|window_id| window_id.as_u64())
}

/// Validate `--report`/`--output` combinations shared by `run-plan` and `test`.
fn report_destination(
    report: IpcPlanReport,
    output: &Option<PathBuf>,
    dry_run: bool,
) -> io::Result<Option<PathBuf>> {
    match (report, output) {
        (IpcPlanReport::Junit | IpcPlanReport::Sarif, None) => Err(IoError::new(
            ErrorKind::InvalidInput,
            "--report junit/sarif requires --output PATH",
        )),
        (IpcPlanReport::Junit | IpcPlanReport::Sarif, Some(_)) if dry_run => Err(IoError::new(
            ErrorKind::InvalidInput,
            "--report junit/sarif is only written for executed runs, not --dry-run",
        )),
        (IpcPlanReport::Ndjson, Some(_)) => Err(IoError::new(
            ErrorKind::InvalidInput,
            "--output PATH requires --report junit or --report sarif",
        )),
        (IpcPlanReport::Junit | IpcPlanReport::Sarif, Some(path)) => Ok(Some(path.clone())),
        (IpcPlanReport::Ndjson, None) => Ok(None),
    }
}

/// Write the file report requested by `--report` (JUnit or SARIF); otherwise a no-op.
fn write_file_report(
    report: IpcPlanReport,
    path: &Option<PathBuf>,
    suite: &str,
    records: &[PlanStepRecord],
    failures: u64,
) -> io::Result<()> {
    match report {
        IpcPlanReport::Junit => write_junit_report(path, suite, records, failures),
        IpcPlanReport::Sarif => write_sarif_report(path, suite, records, failures),
        IpcPlanReport::Ndjson => Ok(()),
    }
}

/// Write the JUnit XML report when `--report junit` was requested; otherwise a no-op.
fn write_junit_report(
    junit: &Option<PathBuf>,
    suite: &str,
    records: &[PlanStepRecord],
    failures: u64,
) -> io::Result<()> {
    let Some(path) = junit else {
        return Ok(());
    };
    let skipped = records
        .iter()
        .filter(|record| matches!(record.outcome, PlanStepOutcome::Skipped(_)))
        .count();
    let time: f64 = records.iter().map(|record| record.elapsed_secs).sum();
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuite name=\"{}\" tests=\"{}\" failures=\"{failures}\" skipped=\"{skipped}\" time=\"{time:.3}\">\n",
        junit_escape(suite),
        records.len(),
    );
    for record in records {
        xml.push_str(&format!(
            "  <testcase classname=\"{}\" name=\"{}\" time=\"{:.3}\"",
            junit_escape(&record.method),
            junit_escape(&record.id),
            record.elapsed_secs,
        ));
        match &record.outcome {
            PlanStepOutcome::Ok => xml.push_str("/>\n"),
            PlanStepOutcome::Error { message, .. } => {
                xml.push_str(&format!(
                    ">\n    <failure message=\"{}\">{}</failure>\n  </testcase>\n",
                    junit_escape(message),
                    junit_escape(message),
                ));
            },
            PlanStepOutcome::Skipped(reason) => {
                xml.push_str(&format!(
                    ">\n    <skipped message=\"{}\"/>\n  </testcase>\n",
                    junit_escape(reason),
                ));
            },
        }
    }
    xml.push_str("</testsuite>\n");
    fs::write(path, xml).map_err(|error| {
        IoError::new(
            error.kind(),
            format!("failed to write JUnit report {}: {error}", path.display()),
        )
    })
}

/// Escape text for JUnit XML attribute and element content.
fn junit_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// Write the SARIF 2.1.0 report when `--report sarif` was requested; otherwise a no-op.
///
/// Every executed step becomes one result: failed steps are `error`/`fail`, skipped steps
/// are `none`/`notApplicable`, and passing steps are `none`/`pass`. Rules are derived from
/// the distinct step methods so each result can name the automation method it covers.
fn write_sarif_report(
    sarif: &Option<PathBuf>,
    suite: &str,
    records: &[PlanStepRecord],
    failures: u64,
) -> io::Result<()> {
    let Some(path) = sarif else {
        return Ok(());
    };
    let mut methods = Vec::new();
    for record in records {
        if !methods.contains(&record.method) {
            methods.push(record.method.clone());
        }
    }
    let rules = methods
        .iter()
        .map(|method| {
            json!({
                "id": method,
                "shortDescription": {"text": format!("vivido plan step ({method})")},
            })
        })
        .collect::<Vec<_>>();
    let results = records
        .iter()
        .map(|record| {
            let index = methods.iter().position(|method| *method == record.method);
            let (level, kind, message) = match &record.outcome {
                PlanStepOutcome::Ok => ("none", "pass", String::from("ok")),
                PlanStepOutcome::Error { message, .. } => ("error", "fail", message.clone()),
                PlanStepOutcome::Skipped(reason) => ("none", "notApplicable", reason.clone()),
            };
            json!({
                "ruleId": record.method,
                "ruleIndex": index,
                "level": level,
                "kind": kind,
                "message": {"text": message},
                "properties": {"stepId": record.id},
            })
        })
        .collect::<Vec<_>>();
    let log = json!({
        "version": "2.1.0",
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "runs": [{
            "tool": {"driver": {
                "name": "vivido",
                "version": env!("CARGO_PKG_VERSION"),
                "informationUri": "https://vivido.dev",
                "rules": rules,
            }},
            "results": results,
            "invocations": [{"executionSuccessful": failures == 0}],
            "properties": {"suite": suite},
        }],
    });
    let text = serde_json::to_string_pretty(&log).map_err(IoError::other)?;
    fs::write(path, format!("{text}\n")).map_err(|error| {
        IoError::new(
            error.kind(),
            format!("failed to write SARIF report {}: {error}", path.display()),
        )
    })
}

/// Run an automation plan inside an ephemeral headless session.
///
/// The runner owns the whole lifecycle: it validates options before spawning anything, starts a
/// fresh session, executes the plan with `run-plan` semantics, captures failure evidence, and
/// shuts the session down — unless `--keep-failed` preserves a failed session for inspection.
/// Plan NDJSON events go to stdout; runner chatter goes to stderr so scripts can parse stdout.
///
/// # Errors
///
/// Returns an I/O error if the IPC endpoint, request, response, or requested check fails.
pub fn run_test(options: &IpcTest) -> io::Result<()> {
    report_destination(options.report, &options.output, false)?;
    let name = test_session_name(options.session.as_deref())?;
    let socket =
        spawn_test_session(&name, options.headless_size, &options.shell, options.deterministic)?;
    eprintln!("vivido test: session {name:?} is starting");
    await_test_session(&name)?;
    let plan = IpcRunPlan {
        file: options.file.clone(),
        dry_run: false,
        preflight: false,
        report: options.report,
        output: options.output.clone(),
        set: options.set.clone(),
        on_failure_dump: options.on_failure_dump.clone(),
        include_failure_content: options.include_failure_content,
    };
    let (outcome, records) = run_plan(None, Some(&name), &plan);
    if let Some(failed) =
        records.iter().find(|record| matches!(record.outcome, PlanStepOutcome::Error { .. }))
    {
        capture_test_failure(&socket, &name, failed, test_artifacts_dir(options));
    }
    if outcome.is_ok() || !options.keep_failed {
        quit_test_session(&socket, &name);
    }
    if outcome.is_err() && options.keep_failed {
        eprintln!(
            "vivido test: keeping failed session {name:?}; reattach with `vivido msg --target {name}` or `vivido kill-session --target {name}`"
        );
    }
    outcome
}

/// Pick a fresh session name: the explicit one, or a process-scoped generated name.
///
/// An explicit name that already exists is an error — a test plan must never drive windows it
/// did not create.
fn test_session_name(explicit: Option<&str>) -> io::Result<String> {
    if let Some(name) = explicit {
        if crate::session::registered_instance(name).is_ok() {
            return Err(IoError::new(
                ErrorKind::AlreadyExists,
                format!(
                    "session {name:?} already exists; `vivido test` never reuses a live session"
                ),
            ));
        }
        return Ok(name.to_owned());
    }
    let pid = std::process::id();
    for attempt in 0..100 {
        let name = if attempt == 0 {
            format!("vivido-test-{pid}")
        } else {
            format!("vivido-test-{pid}-{attempt}")
        };
        if crate::session::registered_instance(&name).is_err() {
            return Ok(name);
        }
    }
    Err(IoError::other("could not pick a fresh test session name"))
}

/// Spawn a detached headless session and return its socket path.
///
/// This mirrors the integration-test harness: the parent prints `VIVIDO_SOCKET=` and exits,
/// so waiting on the child both bounds startup and surfaces spawn errors with stderr.
fn spawn_test_session(
    name: &str,
    size: crate::cli::HeadlessSize,
    shell: &[String],
    deterministic: bool,
) -> io::Result<PathBuf> {
    let exe = std::env::current_exe().map_err(|error| {
        IoError::new(ErrorKind::NotFound, format!("cannot locate the vivido binary: {error}"))
    })?;
    let mut command = std::process::Command::new(exe);
    command.args(["--headless", "--session", name, "--headless-size", &size.as_arg()]);
    // This config lives until the detached child has loaded it and announced readiness.
    let mut profile = None;
    if deterministic {
        let mut config = tempfile::Builder::new().suffix(".toml").tempfile()?;
        let font = if cfg!(target_os = "macos") {
            "Menlo"
        } else if cfg!(windows) {
            "Consolas"
        } else {
            "DejaVu Sans Mono"
        };
        write!(
            config,
            "[general]\nlive_config_reload = false\n[font]\nsize = 12.0\nnormal.family = {font:?}\n[env]\nLC_ALL = 'C'\nLANG = 'C'\nTZ = 'UTC'\nTERM = 'xterm-256color'\nCOLORTERM = 'truecolor'\n"
        )?;
        command.arg("--config-file").arg(config.path());
        command
            .env("LC_ALL", "C")
            .env("LANG", "C")
            .env("TZ", "UTC")
            .env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor");
        profile = Some(config);
    }
    if !shell.is_empty() {
        command.arg("-e").args(shell);
    }
    // The session must serve this run, not inherit a socket or session pointer from it.
    command.env_remove("VIVIDO_SOCKET").env_remove("VIVIDO_SESSION");
    let output = command.output().map_err(|error| {
        IoError::new(ErrorKind::NotFound, format!("failed to spawn headless session: {error}"))
    })?;
    drop(profile);
    if !output.status.success() {
        return Err(IoError::other(format!(
            "headless session {name:?} failed to start: {}",
            truncate_excerpt(&String::from_utf8_lossy(&output.stderr))
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("VIVIDO_SOCKET="))
        .and_then(|line| line.split(';').next())
        .map(PathBuf::from)
        .ok_or_else(|| {
            IoError::new(
                ErrorKind::InvalidData,
                format!("headless session {name:?} printed no VIVIDO_SOCKET: {stdout:?}"),
            )
        })
}

/// Wait until the spawned session answers `capabilities`.
fn await_test_session(name: &str) -> io::Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        match request_once(None, Some(name), &SocketMessage::Capabilities) {
            Ok(_) => return Ok(()),
            Err(error) => {
                if std::time::Instant::now() >= deadline {
                    return Err(IoError::other(format!(
                        "headless session {name:?} never became ready: {error}"
                    )));
                }
                std::thread::sleep(Duration::from_millis(100));
            },
        }
    }
}

/// Shut a test session down; teardown trouble warns but never fails the run.
fn quit_test_session(socket: &Path, name: &str) {
    if let Err(error) =
        request_once(Some(socket.to_owned()), None, &SocketMessage::Quit).map(|_| ())
    {
        eprintln!(
            "vivido test: session {name:?} would not quit ({error}); remove it with `vivido kill-session --target {name}`"
        );
    }
}

fn test_artifacts_dir(options: &IpcTest) -> PathBuf {
    options.artifacts_dir.clone().unwrap_or_else(|| PathBuf::from("vivido-test-artifacts"))
}

/// Capture content-free failure metadata for the first failed step.
///
/// Captures are best-effort: a capture that fails warns on stderr and never masks the plan
/// error it was documenting.
fn capture_test_failure(socket: &Path, session: &str, failed: &PlanStepRecord, dir: PathBuf) {
    let Some(window) = failed_window(socket, failed) else { return };
    match AutomationClient::connect(Some(socket.to_owned()), Some(session)) {
        Ok(mut client) => {
            write_failure_dump(&mut client, &dir, &failed.id, &failed.method, window, false);
        },
        Err(error) => eprintln!("vivido test: cannot connect for failure metadata: {error}"),
    }
}

/// Capture content-free, bounded metadata by default. Raw terminal artifacts require a
/// separate opt-in and a plan with no declared secrets.
fn write_failure_dump(
    client: &mut AutomationClient,
    dir: &Path,
    step_id: &str,
    method: &str,
    window_id: u64,
    include_content: bool,
) -> Vec<String> {
    let mut files = Vec::new();
    if fs::create_dir_all(dir).is_err() {
        return files;
    }
    let mut write = |suffix: &str, data: io::Result<Vec<u8>>| {
        let name = format!("{step_id}.{suffix}");
        let saved = data.and_then(|data| {
            if data.len() > MAX_REPLY_FRAME_BYTES {
                return Err(IoError::new(ErrorKind::InvalidData, "artifact exceeds size limit"));
            }
            let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
            tmp.write_all(&data)?;
            tmp.persist(dir.join(&name))?;
            Ok(())
        });
        if saved.is_ok() {
            files.push(name);
        } else {
            eprintln!("run-plan: failure artifact {suffix} unavailable");
        }
    };
    let target = json!({"window_id":window_id});
    write(
        "metadata.json",
        client.request("inspect", target.clone()).and_then(|view| {
            let numeric = |pointer| view.pointer(pointer).and_then(Value::as_u64);
            serde_json::to_vec(&json!({
                "schema_version":1, "step":step_id, "method":method, "window_id":window_id,
                "columns":numeric("/window/grid/columns"), "rows":numeric("/window/grid/rows"),
                "screen_sequence":numeric("/window/sequences/screen"),
                "frame_sequence":numeric("/window/sequences/frame"),
                "output_sequence":numeric("/window/sequences/output"),
            }))
            .map_err(IoError::other)
        }),
    );
    if include_content {
        write(
            "frame.png",
            client.request("screenshot", target.clone()).and_then(|reply| {
                let path =
                    reply["path"].as_str().ok_or_else(|| IoError::other("missing screenshot"))?;
                let mut bytes = Vec::new();
                let result = fs::File::open(path).and_then(|file| {
                    file.take((MAX_REPLY_FRAME_BYTES + 1) as u64).read_to_end(&mut bytes)
                });
                let _ = fs::remove_file(path);
                result.map(|_| bytes)
            }),
        );
        write(
            "grid.json",
            client
                .request("get_grid", json!({"target":target}))
                .and_then(|grid| serde_json::to_vec(&grid).map_err(IoError::other)),
        );
        write(
            "transcript.bin",
            client
                .request(
                    "transcript",
                    json!({
                        "max_bytes":65536,"raw":true,"target":{"window_id":window_id}
                    }),
                )
                .and_then(|reply| {
                    let data = reply["data"]
                        .as_str()
                        .ok_or_else(|| IoError::other("missing transcript"))?;
                    base64::engine::general_purpose::STANDARD.decode(data).map_err(IoError::other)
                }),
        );
        write(
            "presenter_trace.json",
            client
                .request(
                    "vivid_trace",
                    json!({
                        "window_id":window_id,"tail":true,"limit":128
                    }),
                )
                .and_then(|trace| serde_json::to_vec(&trace).map_err(IoError::other)),
        );
    }
    files
}

/// Window to capture: the failed assertion's window, else the session's first window.
fn failed_window(socket: &Path, failed: &PlanStepRecord) -> Option<u64> {
    if let PlanStepOutcome::Error { window: Some(window), .. } = failed.outcome {
        return Some(window);
    }
    request_once(Some(socket.to_owned()), None, &SocketMessage::ListWindows)
        .ok()
        .and_then(|(_, reply)| reply.get("windows").and_then(Value::as_array)?.first().cloned())
        .and_then(|window| window.get("window_id").and_then(Value::as_u64))
}

fn run_capture(
    socket: Option<PathBuf>,
    target: Option<&str>,
    options: &IpcCapture,
) -> io::Result<()> {
    if !(1..=86_400_000).contains(&options.timeout) {
        return Err(IoError::new(ErrorKind::InvalidInput, "timeout must be 1 ms through 24 hours"));
    }
    let mut client = AutomationClient::connect(socket, target)?;
    let methods = client
        .hello
        .get("methods")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<HashSet<_>>();
    if options.activate {
        let window_id = options.window_id.ok_or_else(|| {
            IoError::new(ErrorKind::InvalidInput, "--activate requires --window-id")
        })?;
        if !methods.contains("vivida_activate_pane") {
            return Err(IoError::new(
                ErrorKind::Unsupported,
                "target does not advertise pane activation",
            ));
        }
        client.request("vivida_activate_pane", json!({"window_id":window_id}))?;
    }
    if let Some(after_frame) = options.after_frame {
        client.request(
            "wait_frame",
            json!({"after_frame":after_frame,"common":{"timeout":options.timeout,"target":{"window_id":options.window_id}}}),
        )?;
    }
    if let Some(quiet) = options.stable {
        client.request(
            "wait_screen_stable",
            json!({"quiet":quiet,"after_screen":null,"common":{"timeout":options.timeout,"target":{"window_id":options.window_id}}}),
        )?;
    }
    let screenshot = client.request("screenshot", json!({"window_id":options.window_id}))?;
    write_json(&screenshot)
}

/// Send one CLI command using a versioned protocol session.
///
/// # Errors
///
/// Returns an I/O error if endpoint discovery, connection, request encoding, or response handling fails.
pub fn send_message(options: MessageOptions) -> io::Result<()> {
    if let SocketMessage::GrantControl { file, output } = &options.message {
        use sha2::{Digest as _, Sha256};
        let mut spec = read_request_json(file.as_deref())?;
        let obj = spec.as_object_mut().ok_or_else(|| IoError::other("invalid control grant"))?;
        let window = obj
            .get("window_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| IoError::other("window_id required"))?;
        let incarnation = obj
            .get("incarnation")
            .and_then(Value::as_str)
            .ok_or_else(|| IoError::other("incarnation required"))?
            .to_owned();
        let mut secret = zeroize::Zeroizing::new([0u8; 32]);
        getrandom::fill(secret.as_mut()).map_err(IoError::other)?;
        obj.insert("verifier".into(), json!(<[u8; 32]>::from(Sha256::digest(&secret[..]))));
        let parent =
            output.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mut credential = tempfile::NamedTempFile::new_in(parent)?;
        let mut client = AutomationClient::connect(options.socket, options.target.as_deref())?;
        let receipt = client.request("grant_control", spec)?;
        let id = receipt["id"].as_u64().ok_or_else(|| IoError::other("missing lease ID"))?;
        let saved = write_json_to(
            credential.as_file_mut(),
            &json!({
                "window_id":window, "incarnation":incarnation, "id":id, "secret":*secret
            }),
        )
        .and_then(|()| credential.persist_noclobber(output).map(|_| ()).map_err(Into::into));
        if let Err(error) = saved {
            let _ = client.request(
                "revoke_control",
                json!({"window_id":window,"incarnation":incarnation,"id":id}),
            );
            return Err(error);
        }
        return write_json(&receipt);
    }
    if let SocketMessage::ScopedControl { lease, file } = &options.message {
        let control = read_request_json(Some(lease))?;
        let request = read_request_json(file.as_deref())?;
        let method =
            request["method"].as_str().ok_or_else(|| IoError::other("missing scoped method"))?;
        validate_method_name(method)?;
        let mut stream = find_socket(options.socket, options.target.as_deref())?;
        stream.set_nonblocking(false)?;
        let mut reader = BufReader::new(stream.try_clone()?);
        send_client_request(&mut stream, 1, "hello", json!({"control":control}))?;
        let hello = read_client_response(&mut reader, 1)?;
        if hello.get("control").and_then(|bound| bound["id"].as_u64()).is_none()
            || hello["control"]["id"] != control["id"]
            || hello["control"]["window_id"] != control["window_id"]
            || hello["control"]["incarnation"] != control["incarnation"]
        {
            return Err(IoError::new(
                ErrorKind::PermissionDenied,
                "server did not confirm scoped control",
            ));
        }
        send_client_request(&mut stream, 2, method, request["params"].clone())?;
        return write_json(&read_client_response(&mut reader, 2)?);
    }
    if let SocketMessage::RunPlan(params) = &options.message {
        let (outcome, _) = run_plan(options.socket, options.target.as_deref(), params);
        return outcome;
    }
    if let SocketMessage::Capture(params) = &options.message {
        return run_capture(options.socket, options.target.as_deref(), params);
    }
    validate_message(&options.message)?;
    let mut stream = find_socket(options.socket, options.target.as_deref())?;
    stream.set_nonblocking(false)?;
    grant_focus_activation_if_requested(&stream, &options.message);
    let mut reader = BufReader::new(stream.try_clone()?);

    send_client_request(&mut stream, 1, "hello", json!({}))?;
    let hello = read_client_response(&mut reader, 1)?;
    if matches!(options.message, SocketMessage::Capabilities) {
        return write_json(&hello);
    }

    if let SocketMessage::Vivid { command: IpcVividCommand::Trace(params) } = &options.message
        && params.follow
    {
        return run_vivid_trace_follow(&mut stream, &mut reader, params.clone());
    }

    let (method, params) = message_request(&options.message)?;
    send_client_request(&mut stream, 2, method, params)?;
    let result = read_client_response(&mut reader, 2)?;
    write_cli_result(&options.message, &result)?;

    if matches!(options.message, SocketMessage::Subscribe(_)) {
        let mut stdout = io::stdout().lock();
        loop {
            let Some(frame) = read_client_frame(&mut reader)? else {
                return Ok(());
            };
            let event: SubscriptionEventEnvelope = serde_json::from_slice(&frame)
                .map_err(|err| IoError::new(ErrorKind::InvalidData, err))?;
            serde_json::to_writer(&mut stdout, &event).map_err(IoError::other)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }

    Ok(())
}

/// Issue one bounded automation request without rendering CLI output.
///
/// # Errors
///
/// Returns an I/O error for connection failure, timeout, malformed responses, or a remote error.
pub fn request_once(
    socket: Option<PathBuf>,
    target: Option<&str>,
    message: &SocketMessage,
) -> io::Result<(Value, Value)> {
    validate_message(message)?;
    let mut stream = find_socket(socket, target)?;
    stream.set_nonblocking(false)?;
    grant_focus_activation_if_requested(&stream, message);
    let mut reader = BufReader::new(stream.try_clone()?);
    send_client_request(&mut stream, 1, "hello", json!({}))?;
    let hello = read_client_response(&mut reader, 1)?;
    if matches!(message, SocketMessage::Capabilities) {
        return Ok((hello.clone(), hello));
    }
    let (method, params) = message_request(message)?;
    send_client_request(&mut stream, 2, method, params)?;
    let result = read_client_response(&mut reader, 2)?;
    Ok((hello, result))
}

#[cfg(windows)]
fn grant_focus_activation_if_requested(stream: &LocalStream, message: &SocketMessage) {
    if !matches!(message, SocketMessage::Focus(_)) {
        return;
    }
    let Ok(server_pid) = stream.server_process_id() else {
        return;
    };
    // Windows accepts this grant only when the caller is itself foreground-eligible. Failure is
    // deliberately non-fatal: the server may already be foreground and still confirm focus.
    // SAFETY: The scalar PID came from the connected server handle; this call retains no Rust storage.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(server_pid);
    }
}

#[cfg(not(windows))]
fn grant_focus_activation_if_requested(_stream: &LocalStream, _message: &SocketMessage) {}

#[cfg(windows)]
fn grant_focus_activation_for_method(stream: &LocalStream, method: &str) {
    if method != "focus" {
        return;
    }
    let Ok(server_pid) = stream.server_process_id() else {
        return;
    };
    // SAFETY: This only grants the owner-verified local server process permission to request
    // foreground activation; Windows still applies its normal foreground policy.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(server_pid);
    }
}

#[cfg(not(windows))]
fn grant_focus_activation_for_method(_stream: &LocalStream, _method: &str) {}

/// Issue one bounded automation request by wire method name.
///
/// This is the extension point for an embedding host which adds methods beyond
/// [`SocketMessage`]. It performs the same endpoint discovery, owner checks, handshake, framing,
/// and response validation as [`send_message`].
///
/// # Errors
///
/// Returns an I/O error for endpoint discovery, connection, timeout, or a rejected request.
pub fn request_method(
    socket: Option<PathBuf>,
    target: Option<&str>,
    method: &str,
    params: Value,
) -> io::Result<(Value, Value)> {
    validate_method_name(method)?;
    let mut stream = find_socket(socket, target)?;
    stream.set_nonblocking(false)?;
    let mut reader = BufReader::new(stream.try_clone()?);
    send_client_request(&mut stream, 1, "hello", json!({}))?;
    let hello = read_client_response(&mut reader, 1)?;
    send_client_request(&mut stream, 2, method, params)?;
    let result = read_client_response(&mut reader, 2)?;
    Ok((hello, result))
}

fn run_vivid_trace_follow(
    stream: &mut LocalStream,
    reader: &mut BufReader<LocalStream>,
    mut params: crate::cli::IpcVividTrace,
) -> io::Result<()> {
    let mut request_id = 2_u64;
    let mut stdout = io::stdout().lock();
    loop {
        send_client_request(stream, request_id, "vivid_trace", vivid_trace_params(&params)?)?;
        let batch = read_client_response(reader, request_id)?;
        if let Some(gap) = batch.get("gap") {
            write_json_to(&mut stdout, &json!({"type": "gap", "gap": gap}))?;
        }
        if let Some(events) = batch.get("events").and_then(Value::as_array) {
            for event in events {
                write_json_to(&mut stdout, event)?;
            }
        }
        stdout.flush()?;
        params.after = batch.get("current_sequence").and_then(Value::as_u64);
        request_id = request_id
            .checked_add(1)
            .ok_or_else(|| IoError::other("Vivid trace request ID exhausted"))?;
    }
}

fn send_client_request(
    stream: &mut LocalStream,
    id: u64,
    method: &str,
    params: Value,
) -> io::Result<()> {
    let request = RequestEnvelope { version: PROTOCOL_VERSION, id, method: method.into(), params };
    let mut frame = serde_json::to_vec(&request).map_err(IoError::other)?;
    frame.push(b'\n');
    if frame.len() > MAX_REQUEST_FRAME_BYTES {
        return Err(IoError::new(ErrorKind::InvalidInput, "IPC request exceeds 1 MiB"));
    }
    stream.write_all(&frame)?;
    stream.flush()
}

fn read_client_response<R: BufRead>(reader: &mut R, expected_id: u64) -> io::Result<Value> {
    loop {
        let Some(frame) = read_client_frame(reader)? else {
            return Err(IoError::new(ErrorKind::UnexpectedEof, "Vivido closed the IPC connection"));
        };
        let value: Value = serde_json::from_slice(&frame)
            .map_err(|err| IoError::new(ErrorKind::InvalidData, err))?;
        // Subscription events can be interleaved with later responses on a plan's long-lived
        // connection. They have no request ID, so leave them out of the synchronous reply path.
        if value.get("id").is_none() {
            serde_json::from_value::<SubscriptionEventEnvelope>(value)
                .map_err(|err| IoError::new(ErrorKind::InvalidData, err))?;
            continue;
        }
        let response: ResponseEnvelope = serde_json::from_value(value)
            .map_err(|err| IoError::new(ErrorKind::InvalidData, err))?;
        if response.version != PROTOCOL_VERSION || response.id != expected_id {
            continue;
        }
        if response.ok {
            return Ok(response.result.unwrap_or(Value::Null));
        }
        let error = response
            .error
            .unwrap_or_else(|| IpcError::new("invalid_request", "missing IPC error payload"));
        return Err(IoError::other(format!("{}: {}", error.code, error.message)));
    }
}

fn read_client_frame<R: BufRead>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((!frame.is_empty()).then_some(frame));
        }
        let take =
            available.iter().position(|byte| *byte == b'\n').map_or(available.len(), |i| i + 1);
        let remaining = MAX_REPLY_FRAME_BYTES.saturating_add(1).saturating_sub(frame.len());
        frame.extend_from_slice(&available[..take.min(remaining)]);
        reader.consume(take);
        if frame.len() > MAX_REPLY_FRAME_BYTES || take > remaining {
            return Err(IoError::new(ErrorKind::InvalidData, "IPC reply exceeds 16 MiB"));
        }
        if frame.last() == Some(&b'\n') {
            return Ok(Some(frame));
        }
    }
}

fn read_request_json(path: Option<&Path>) -> io::Result<Value> {
    let reader: Box<dyn Read> = match path {
        Some(path) => Box::new(fs::File::open(path)?),
        None => Box::new(io::stdin()),
    };
    let mut data = Vec::new();
    reader.take((MAX_REQUEST_FRAME_BYTES + 1) as u64).read_to_end(&mut data)?;
    if data.len() > MAX_REQUEST_FRAME_BYTES {
        return Err(IoError::new(ErrorKind::InvalidInput, "request JSON exceeds 1 MiB"));
    }
    serde_json::from_slice(&data)
        .map_err(|_| IoError::new(ErrorKind::InvalidInput, "invalid request JSON"))
}

fn message_request(message: &SocketMessage) -> io::Result<(&'static str, Value)> {
    match message {
        SocketMessage::CreateWindow(params) => Ok(("create_window", serialize_params(params)?)),
        SocketMessage::CloseWindow(params) => Ok(("close_window", serialize_params(params)?)),
        SocketMessage::Quit => Ok(("quit", Value::Object(Default::default()))),
        SocketMessage::Ping => Ok(("ping", json!({}))),
        SocketMessage::ResetTerminal(params) => Ok(("reset_terminal", serialize_params(params)?)),
        SocketMessage::RestartTerminal(params) => {
            Ok(("restart_terminal", serialize_params(params)?))
        },
        SocketMessage::Config(params) => Ok(("config", serialize_params(params)?)),
        SocketMessage::GetConfig(params) => Ok(("get_config", serialize_params(params)?)),
        SocketMessage::Typing(params) => Ok(("typing", serialize_params(params)?)),
        SocketMessage::SemanticRegions(target) => {
            Ok(("semantic_regions", serialize_params(target)?))
        },
        SocketMessage::Act { file } => Ok(("act", read_request_json(file.as_deref())?)),
        SocketMessage::PublishRegions { file } => {
            Ok(("publish_regions", read_request_json(file.as_deref())?))
        },
        SocketMessage::RevokeControl { file } => {
            Ok(("revoke_control", read_request_json(file.as_deref())?))
        },
        SocketMessage::GrantControl { .. } | SocketMessage::ScopedControl { .. } => {
            Err(IoError::new(ErrorKind::Unsupported, "client-side control operation"))
        },
        SocketMessage::GetText(params) => Ok(("get_text", serialize_params(params)?)),
        SocketMessage::FindText(params) => Ok(("find_text", serialize_params(params)?)),
        SocketMessage::Exec(params) => Ok(("exec", serialize_params(params)?)),
        SocketMessage::Screenshot(params) => Ok(("screenshot", serialize_params(params)?)),
        SocketMessage::Capabilities | SocketMessage::RunPlan(_) | SocketMessage::Capture(_) => {
            unreachable!("client-only automation command")
        },
        SocketMessage::Key(params) => Ok(("key", serialize_params(params)?)),
        SocketMessage::Paste(params) => Ok(("paste", serialize_params(params)?)),
        SocketMessage::DropFile(params) => {
            // The file is opened by the Vivido process, whose working directory is not ours.
            let mut params = params.clone();
            params.path = std::path::absolute(&params.path)?;
            Ok(("drop_file", serialize_params(&params)?))
        },
        SocketMessage::Mouse(params) => Ok(("mouse", serialize_params(params)?)),
        SocketMessage::Resize(params) => Ok(("resize", serialize_params(params)?)),
        SocketMessage::SetGeometry(params) => Ok(("set_geometry", serialize_params(params)?)),
        SocketMessage::SetVisible(params) => Ok(("set_visible", serialize_params(params)?)),
        SocketMessage::SetLevel(params) => Ok(("set_level", serialize_params(params)?)),
        SocketMessage::Focus(params) => Ok(("focus", serialize_params(params)?)),
        SocketMessage::Signal(params) => Ok(("signal", serialize_params(params)?)),
        SocketMessage::ListWindows => Ok(("list_windows", json!({}))),
        SocketMessage::Inspect(params) => Ok(("inspect", serialize_params(params)?)),
        SocketMessage::Diagnose(params) => Ok(("diagnose", serialize_params(params)?)),
        SocketMessage::Vivid { command } => match command {
            IpcVividCommand::Sessions(target) => Ok(("vivid_sessions", serialize_params(target)?)),
            IpcVividCommand::Surfaces(target) => Ok(("vivid_surfaces", serialize_params(target)?)),
            IpcVividCommand::SurfaceStatus { identity, target } => Ok((
                "vivid_surface_status",
                json!({
                    "window_id": target.window_id,
                    "session_id": identity.session_id,
                    "context_id": identity.context_id,
                    "surface_id": identity.surface_id,
                }),
            )),
            IpcVividCommand::Tracks(target) => Ok(("vivid_tracks", serialize_params(target)?)),
            IpcVividCommand::TrackStatus { identity, target } => Ok((
                "vivid_track_status",
                json!({
                    "window_id": target.window_id,
                    "session_id": identity.session_id,
                    "context_id": identity.context_id,
                    "surface_id": identity.surface_id,
                    "track_id": identity.track_id,
                }),
            )),
            IpcVividCommand::SceneStatus { session_id, target } => Ok((
                "vivid_scene_status",
                json!({"window_id": target.window_id, "session_id": session_id}),
            )),
            IpcVividCommand::Trace(params) => Ok(("vivid_trace", vivid_trace_params(params)?)),
        },
        SocketMessage::GetGrid(params) => Ok(("get_grid", serialize_params(params)?)),
        SocketMessage::Transcript(params) => Ok(("transcript", serialize_params(params)?)),
        SocketMessage::Subscribe(params) => Ok(("subscribe", serialize_params(params)?)),
        SocketMessage::Wait(params) => match &params.condition {
            IpcWaitCondition::Text(params) => Ok(("wait_text", serialize_params(params)?)),
            IpcWaitCondition::Output(params) => Ok(("wait_output", serialize_params(params)?)),
            IpcWaitCondition::ScreenChange(params) => {
                Ok(("wait_screen_change", serialize_params(params)?))
            },
            IpcWaitCondition::ScreenStable(params) => {
                Ok(("wait_screen_stable", serialize_params(params)?))
            },
            IpcWaitCondition::Frame(params) => Ok(("wait_frame", serialize_params(params)?)),
            IpcWaitCondition::Prompt(params) => Ok(("wait_prompt", serialize_params(params)?)),
            IpcWaitCondition::CommandFinish(params) => {
                Ok(("wait_command_finish", serialize_params(params)?))
            },
            IpcWaitCondition::VividTrack(params) => Ok((
                "wait_vivid_track",
                json!({
                    "window_id": params.target.window_id,
                    "session_id": params.identity.session_id,
                    "context_id": params.identity.context_id,
                    "surface_id": params.identity.surface_id,
                    "track_id": params.identity.track_id,
                    "channel_generation": params.channel_generation,
                    "condition": params.condition.wire_value(),
                    "value": params.value,
                    "timeout": params.timeout,
                }),
            )),
            IpcWaitCondition::Exit(params) => Ok(("wait_exit", serialize_params(params)?)),
        },
    }
}

fn serialize_params<T: Serialize>(params: &T) -> io::Result<Value> {
    serde_json::to_value(params).map_err(IoError::other)
}

fn vivid_trace_params(params: &crate::cli::IpcVividTrace) -> io::Result<Value> {
    let mut value = serialize_params(params)?;
    if let Some(sequence) = params.around {
        value
            .as_object_mut()
            .ok_or_else(|| IoError::new(ErrorKind::InvalidData, "trace params are not an object"))?
            .insert(
                "around".into(),
                json!({
                    "sequence": sequence,
                    "preceding": params.preceding,
                    "following": params.following,
                }),
            );
    }
    Ok(value)
}

fn validate_message(message: &SocketMessage) -> io::Result<()> {
    let input_length = match message {
        SocketMessage::Typing(params) => Some(params.text.len()),
        SocketMessage::Paste(params) => Some(params.text.len()),
        _ => None,
    };
    if input_length.is_some_and(|length| length > MAX_INPUT_BYTES) {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            format!("terminal input exceeds {MAX_INPUT_BYTES} bytes"),
        ));
    }
    if let SocketMessage::GetText(params) = message
        && params.rows.is_some_and(|rows| rows == 0 || rows > 1000)
    {
        return Err(IoError::new(ErrorKind::InvalidInput, "row count must be between 1 and 1000"));
    }
    if let SocketMessage::Exec(params) = message {
        if params.command.len() > crate::exec::MAX_EXEC_COMMAND_BYTES {
            return Err(IoError::new(ErrorKind::InvalidInput, "exec command exceeds 64 KiB"));
        }
        if params.timeout == 0 || params.timeout > crate::exec::MAX_EXEC_TIMEOUT_MS {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "exec timeout must be 1 ms through 24 hours",
            ));
        }
    }
    if let SocketMessage::Resize(params) = message
        && !matches!(
            (params.columns, params.rows, params.width, params.height),
            (Some(_), Some(_), None, None) | (None, None, Some(_), Some(_))
        )
    {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            "resize requires either --columns/--rows or --width/--height",
        ));
    }
    if let SocketMessage::SetGeometry(params) = message {
        if params.x.is_none() && params.width.is_none() {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "set-geometry requires --x/--y, --width/--height, or both",
            ));
        }
        if params.x.is_some() != params.y.is_some()
            || params.width.is_some() != params.height.is_some()
        {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "set-geometry coordinate and size pairs must be complete",
            ));
        }
    }
    if let SocketMessage::Mouse(params) = message {
        let position = match &params.action {
            IpcMouseAction::Move(position) => position,
            IpcMouseAction::Click(action)
            | IpcMouseAction::DoubleClick(action)
            | IpcMouseAction::Down(action)
            | IpcMouseAction::Up(action)
            | IpcMouseAction::Drag(action) => &action.position,
            IpcMouseAction::Path(path) => {
                if !(2..=1000).contains(&path.points.len())
                    || path.points.iter().any(|point| !point.x.is_finite() || !point.y.is_finite())
                {
                    return Err(IoError::new(
                        ErrorKind::InvalidInput,
                        "mouse path requires 2 through 1000 finite physical-pixel points",
                    ));
                }
                if path.duration.is_some_and(|duration| !(1..=30_000).contains(&duration)) {
                    return Err(IoError::new(
                        ErrorKind::InvalidInput,
                        "paced mouse path duration must be 1 ms through 30 seconds",
                    ));
                }
                if path.wait_frame && !(1..=86_400_000).contains(&path.timeout) {
                    return Err(IoError::new(
                        ErrorKind::InvalidInput,
                        "mouse path timeout must be 1 ms through 24 hours",
                    ));
                }
                return Ok(());
            },
            IpcMouseAction::Scroll(action) => &action.position,
        };
        let cell = position.cell_column.is_some() && position.cell_row.is_some();
        let pixel = position.x.is_some() && position.y.is_some();
        let relative = position.relative_x.is_some() && position.relative_y.is_some();
        if usize::from(cell) + usize::from(pixel) + usize::from(relative) != 1 {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "mouse requires exactly one complete cell, pixel, or relative coordinate pair",
            ));
        }
        if relative
            && [position.relative_x, position.relative_y]
                .into_iter()
                .flatten()
                .any(|coordinate| !coordinate.is_finite() || !(0.0..=1.0).contains(&coordinate))
        {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "relative mouse coordinates must be finite values from 0 through 1",
            ));
        }
    }
    if let SocketMessage::Wait(IpcWait { condition: IpcWaitCondition::VividTrack(params) }) =
        message
        && params.condition.requires_value() != params.value.is_some()
    {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            if params.condition.requires_value() {
                "this Vivid track wait condition requires --value"
            } else {
                "this Vivid track wait condition does not accept --value"
            },
        ));
    }
    if let SocketMessage::Vivid { command: IpcVividCommand::Trace(params) } = message {
        let selectors = usize::from(params.after.is_some())
            + usize::from(params.tail)
            + usize::from(params.before.is_some())
            + usize::from(params.around.is_some());
        let around_count = u32::from(params.preceding) + u32::from(params.following);
        if selectors > 1
            || (params.follow
                && (params.tail || params.before.is_some() || params.around.is_some()))
            || (params.around.is_some()
                && !(1..=u32::from(crate::vivid::trace::MAX_QUERY_EVENTS)).contains(&around_count))
        {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "invalid Vivid trace selector, follow mode, or around count",
            ));
        }
    }
    Ok(())
}

fn write_cli_result(message: &SocketMessage, result: &Value) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    match message {
        SocketMessage::GetText(_) => stdout
            .write_all(result.get("text").and_then(Value::as_str).unwrap_or_default().as_bytes()),
        SocketMessage::Screenshot(params) if params.json => write_json_to(&mut stdout, result),
        SocketMessage::Screenshot(_) => {
            let path = result.get("path").and_then(Value::as_str).ok_or_else(|| {
                IoError::new(ErrorKind::InvalidData, "screenshot reply is missing path")
            })?;
            writeln!(stdout, "{path}")
        },
        SocketMessage::CreateWindow(_) => {
            let window_id = result.get("window_id").and_then(Value::as_u64).ok_or_else(|| {
                IoError::new(ErrorKind::InvalidData, "create-window reply is missing window_id")
            })?;
            writeln!(stdout, "{window_id}")
        },
        // The instance is shutting down; acknowledging it on stdout would be noise in a script.
        SocketMessage::Quit => Ok(()),
        SocketMessage::GetConfig(_) => {
            let config = result.get("config").unwrap_or(result);
            serde_json::to_writer(&mut stdout, config).map_err(IoError::other)?;
            stdout.write_all(b"\n")
        },
        SocketMessage::Transcript(params) if params.raw => {
            let encoded = result.get("data").and_then(Value::as_str).ok_or_else(|| {
                IoError::new(ErrorKind::InvalidData, "transcript reply is missing data")
            })?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|err| IoError::new(ErrorKind::InvalidData, err))?;
            stdout.write_all(&bytes)
        },
        SocketMessage::Capabilities
        | SocketMessage::RunPlan(_)
        | SocketMessage::Capture(_)
        | SocketMessage::Ping
        | SocketMessage::ResetTerminal(_)
        | SocketMessage::RestartTerminal(_)
        | SocketMessage::CloseWindow(_)
        | SocketMessage::ListWindows
        | SocketMessage::Act { .. }
        | SocketMessage::GrantControl { .. }
        | SocketMessage::RevokeControl { .. }
        | SocketMessage::ScopedControl { .. }
        | SocketMessage::SemanticRegions(_)
        | SocketMessage::PublishRegions { .. }
        | SocketMessage::Inspect(_)
        | SocketMessage::Diagnose(_)
        | SocketMessage::Vivid { .. }
        | SocketMessage::GetGrid(_)
        | SocketMessage::Wait(_)
        | SocketMessage::Transcript(_)
        | SocketMessage::DropFile(_)
        | SocketMessage::FindText(_)
        | SocketMessage::Exec(_)
        | SocketMessage::Subscribe(_) => write_json_to(&mut stdout, result),
        SocketMessage::Typing(params) if params.report => write_json_to(&mut stdout, result),
        SocketMessage::Key(params) if params.report => write_json_to(&mut stdout, result),
        SocketMessage::Paste(params) if params.report => write_json_to(&mut stdout, result),
        SocketMessage::Config(_)
        | SocketMessage::Typing(_)
        | SocketMessage::Key(_)
        | SocketMessage::Paste(_)
        | SocketMessage::Mouse(_)
        | SocketMessage::Resize(_)
        | SocketMessage::SetGeometry(_)
        | SocketMessage::SetVisible(_)
        | SocketMessage::SetLevel(_)
        | SocketMessage::Focus(_)
        | SocketMessage::Signal(_) => Ok(()),
    }
}

fn write_json(value: &Value) -> io::Result<()> {
    write_json_to(&mut io::stdout().lock(), value)
}

fn write_json_to<W: Write>(output: &mut W, value: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *output, value).map_err(IoError::other)?;
    output.write_all(b"\n")
}

#[cfg(unix)]
fn effective_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Default endpoint for a windowed instance.
#[cfg(unix)]
pub fn default_endpoint() -> PathBuf {
    let parent = env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    crate::session::unix_runtime_path(parent.as_deref()).join(default_endpoint_name())
}

#[cfg(unix)]
pub(super) fn default_endpoint_name() -> String {
    format!("{}-{}.sock", socket_prefix(), std::process::id())
}

/// Default endpoint for a windowed Windows instance.
#[cfg(windows)]
pub fn default_endpoint() -> PathBuf {
    PathBuf::from(format!(r"\\.\pipe\Vivido-{}", std::process::id()))
}

/// Connect, refusing a socket that belongs to another user.
///
/// The transport authenticates the peer's uid from both ends once a connection exists, so this is
/// the check that runs before one does. Explicit overrides and discovery both verify ownership
/// before sending a protocol frame.
fn connect_checked(path: &Path) -> io::Result<LocalStream> {
    #[cfg(unix)]
    require_socket_owner(path)?;
    LocalStream::connect(path)
}

#[cfg(unix)]
pub(crate) fn require_socket_owner(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let metadata = fs::symlink_metadata(path)?;
    let owner = effective_uid();
    if metadata.file_type().is_symlink() || metadata.uid() != owner {
        return Err(IoError::new(
            ErrorKind::PermissionDenied,
            format!("IPC socket {} is not owned by uid {owner}", path.display()),
        ));
    }
    if !metadata.file_type().is_socket() {
        return Err(IoError::new(ErrorKind::InvalidInput, "IPC endpoint is not a socket"));
    }
    Ok(())
}

/// Find a socket using an override, inherited endpoint, or current display discovery.
fn find_socket(socket_path: Option<PathBuf>, target: Option<&str>) -> io::Result<LocalStream> {
    if let Some(socket_path) = socket_path {
        return connect_checked(&socket_path).map_err(|err| {
            IoError::new(err.kind(), format!("invalid socket path {socket_path:?}"))
        });
    }

    // An explicitly named session must never silently fall through to a different instance.
    if let Some(target) = target
        .map(str::to_owned)
        .or_else(|| env::var(VIVIDO_SESSION_ENV).ok())
        .or_else(|| env::var(VIVIDA_TARGET_ENV).ok())
    {
        let registry = crate::session::registered_instance(&target)?;
        return connect_checked(&registry.socket).map_err(|err| {
            IoError::new(err.kind(), format!("no running Vivido instance named {target:?}"))
        });
    }

    if let Ok(path) = env::var(VIVIDO_SOCKET_ENV)
        && let Ok(socket) = connect_checked(Path::new(&path))
    {
        return Ok(socket);
    }

    let sessions = crate::session::list_registries().unwrap_or_default();
    // A single live session is unambiguous, so an unqualified `msg` should reach it.
    if let [session] = sessions.as_slice()
        && let Ok(socket) = connect_checked(&session.socket)
    {
        return Ok(socket);
    }

    #[cfg(unix)]
    let mut candidates = Vec::new();
    #[cfg(unix)]
    for entry in fs::read_dir(crate::session::runtime_root()?)?.filter_map(Result::ok) {
        let path = entry.path();
        let prefix = socket_prefix();
        if path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|file| file.starts_with(&prefix) && file.ends_with(".sock"))
        {
            candidates.push(path);
        }
    }
    #[cfg(unix)]
    candidates.sort();
    #[cfg(unix)]
    candidates.reverse();
    #[cfg(unix)]
    for path in candidates {
        match connect_checked(&path) {
            Ok(socket) => return Ok(socket),
            Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                let _ = fs::remove_file(path);
            },
            Err(_) => (),
        }
    }

    if sessions.len() > 1 {
        return Err(ambiguous_sessions_error(&sessions));
    }
    Err(IoError::new(ErrorKind::NotFound, "no socket found"))
}

/// Comparable process start for one registry entry.
///
/// Every live instance on a machine reports the same platform variant, so comparing the raw
/// start value orders sessions oldest-first even though the units differ per platform.
fn session_birth_rank(session: &crate::session::SessionRegistry) -> u64 {
    match session.process_birth {
        crate::session::ProcessBirth::Linux { start_ticks } => start_ticks,
        crate::session::ProcessBirth::Macos { start_micros } => start_micros,
        crate::session::ProcessBirth::Windows { creation_time } => creation_time,
    }
}

/// Actionable error when an unqualified `msg` matches more than one live session.
///
/// The candidates are listed newest-first so the session a tester just started — the usual
/// intended target — is named first, but no session is picked silently: routing a mutating
/// command at the wrong instance is worse than refusing.
fn ambiguous_sessions_error(sessions: &[crate::session::SessionRegistry]) -> IoError {
    let mut sessions = sessions.to_vec();
    sessions.sort_by(|left, right| {
        session_birth_rank(right)
            .cmp(&session_birth_rank(left))
            .then_with(|| left.name.cmp(&right.name))
    });
    let candidates = sessions
        .iter()
        .map(|session| {
            format!("{:?} (pid {}, {})", session.name, session.pid, session.socket.display())
        })
        .collect::<Vec<_>>()
        .join(", ");
    IoError::new(
        ErrorKind::NotFound,
        format!(
            "multiple Vivido sessions found, newest first: {candidates}; \
             specify --target NAME or --socket PATH, \
             or set {VIVIDO_SESSION_ENV} or {VIVIDA_TARGET_ENV}"
        ),
    )
}

/// File prefix matching sockets on the current display server.
#[cfg(all(unix, not(target_os = "macos")))]
pub fn socket_prefix() -> String {
    let display = env::var("WAYLAND_DISPLAY").or_else(|_| env::var("DISPLAY")).unwrap_or_default();
    format!("Vivido-{}", display.replace('/', "-"))
}

/// File prefix matching sockets on macOS.
#[cfg(target_os = "macos")]
pub fn socket_prefix() -> String {
    String::from("Vivido")
}

/// A connection whose frames land in the returned channel, for tests in this and other modules.
#[cfg(test)]
pub(crate) fn test_connection() -> (IpcConnection, mpsc::Receiver<OutputFrame>) {
    let (output, receiver) = mpsc::sync_channel(OUTPUT_QUEUE_FRAMES);
    let connection = IpcConnection {
        inner: Arc::new(ConnectionInner {
            id: 1,
            output,
            in_flight: Mutex::new(HashSet::new()),
            alive: AtomicBool::new(true),
            authority: Default::default(),
            shutdown: Mutex::new(None),
        }),
    };
    (connection, receiver)
}

#[cfg(test)]
mod tests {
    #[test]
    fn stalled_ipc_writer_retires_its_partial_frame_and_preserves_peer() {
        let (writer, mut stalled) = LocalStream::pair().unwrap();
        stalled.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let (peer_writer, mut reader) = LocalStream::pair().unwrap();
        let (output, queue) = mpsc::channel();
        let (peer, peer_queue) = mpsc::channel();
        // Larger than the native Unix or Windows pipe send buffer. Only the last
        // byte can make this a complete line; the peer does not drain until retirement.
        let mut frame = vec![b'x'; 8 * 1024 * 1024];
        frame.push(b'\n');
        output.send(OutputFrame { bytes: frame, _event_slot: None }).unwrap();
        output.send(OutputFrame { bytes: b"next\n".to_vec(), _event_slot: None }).unwrap();
        drop(output);
        let (done, retired) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            drain_ipc_output(writer, queue, Duration::from_millis(50));
            done.send(()).unwrap();
        });
        let healthy = std::thread::spawn(move || {
            drain_ipc_output(peer_writer, peer_queue, Duration::from_secs(2));
        });
        for marker in [b"one\n", b"two\n"] {
            peer.send(OutputFrame { bytes: marker.to_vec(), _event_slot: None }).unwrap();
            let mut received = [0; 4];
            reader.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            reader.read_exact(&mut received).unwrap();
            assert_eq!(&received, marker);
            if marker == b"one\n" {
                retired.recv_timeout(Duration::from_secs(3)).unwrap();
            }
        }
        drop(peer);
        worker.join().unwrap();
        healthy.join().unwrap();
        let mut prefix = Vec::new();
        stalled.read_to_end(&mut prefix).unwrap();
        assert!(prefix.len() < 8 * 1024 * 1024 + 1 && !prefix.contains(&b'\n'));
    }

    #[test]
    fn normal_reader_retirement_preserves_its_queued_protocol_error() {
        let (mut client, server) = LocalStream::pair().unwrap();
        let (connection, frames) = test_connection();
        *connection.inner.shutdown.lock().unwrap() = Some(server.try_clone().unwrap());
        let (sink, _events) = EventSink::headless();
        client
            .write_all(b"{\"version\":999,\"id\":1,\"method\":\"hello\",\"params\":{}}\n")
            .unwrap();
        let mut writer = server.try_clone().unwrap();
        supervise_ipc_worker(
            "IPC reader worker panicked",
            &Arc::downgrade(&connection.inner),
            false,
            || {
                run_connection(server, connection.clone(), &sink);
            },
        );
        assert!(!connection.is_alive());
        let frame = frames.try_recv().expect("final error was queued");
        writer.write_all(frame.bytes()).unwrap();
        let mut response = String::new();
        BufReader::new(client).read_line(&mut response).unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["error"]["code"], "unsupported_version");
    }

    #[test]
    fn reader_and_writer_faults_close_only_their_partially_mutated_connection() {
        for diagnostic in ["IPC reader worker panicked", "IPC writer worker panicked"] {
            let (failed, failed_output) = test_connection();
            let (surviving, surviving_output) = test_connection();
            assert_eq!(failed.id(), surviving.id());
            failed.inner.in_flight.lock().unwrap().insert(9);
            surviving.inner.in_flight.lock().unwrap().insert(9);
            supervise_ipc_worker(diagnostic, &Arc::downgrade(&failed.inner), false, || {
                let mut requests = failed.inner.in_flight.lock().unwrap();
                requests.insert(10);
                panic!("partial request mutation");
            });
            assert!(!failed.is_alive());
            // A retained public handle may be used after cleanup without touching poisoned state.
            failed.reply(9, json!({"ignored": true}));
            assert!(failed_output.try_recv().is_err());
            assert!(surviving.is_alive());
            surviving.reply(9, json!({"survived": true}));
            assert!(surviving_output.try_recv().is_ok());
        }
    }

    #[test]
    fn drop_file_is_an_advertised_input_method_that_sends_an_absolute_path() {
        assert!(METHODS.contains(&"drop_file"));
        assert_eq!(method_class("drop_file"), (MethodClass::Input, true));

        // The Vivido process opens the file, and its working directory is not the client's.
        let message = SocketMessage::DropFile(crate::cli::IpcDropFile {
            path: "relative/firmware.bin".into(),
            at: None,
            type_path: false,
            timeout: 1_000,
            target: crate::cli::IpcTarget { window_id: Some(3) },
        });
        let (method, params) = message_request(&message).unwrap();
        assert_eq!(method, "drop_file");
        let sent = std::path::PathBuf::from(params["path"].as_str().unwrap());
        assert!(sent.is_absolute());
        assert_eq!(sent, std::env::current_dir().unwrap().join("relative/firmware.bin"));
        assert!(params.get("at").is_none());
        assert_eq!(params["target"]["window_id"], 3, "nested, exactly as `paste` sends it");
    }

    #[test]
    fn close_window_is_an_advertised_lifecycle_method() {
        assert!(METHODS.contains(&"close_window"));
        assert_eq!(method_class("close_window"), (MethodClass::Lifecycle, true));

        let message = SocketMessage::CloseWindow(crate::cli::IpcCloseWindow {
            window_id: Some(2),
            force: true,
        });
        let (method, params) = message_request(&message).unwrap();
        assert_eq!(method, "close_window");
        assert_eq!(params["window_id"], 2);
        assert_eq!(params["force"], true);

        // The force flag is server-bound: omitting it must still decode, defaulting to graceful.
        let decoded: crate::cli::IpcCloseWindow =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(decoded.window_id, None);
        assert!(!decoded.force);
    }

    #[test]
    fn semantic_waits_are_advertised_observe_methods() {
        for method in ["wait_prompt", "wait_command_finish"] {
            assert!(METHODS.contains(&method), "{method} is not advertised");
            assert_eq!(method_class(method), (MethodClass::Observe, false));
        }

        let prompt = SocketMessage::Wait(crate::cli::IpcWait {
            condition: crate::cli::IpcWaitCondition::Prompt(crate::cli::IpcWaitCommon {
                timeout: 5_000,
                target: crate::cli::IpcTarget::default(),
            }),
        });
        let (method, params) = message_request(&prompt).unwrap();
        assert_eq!(method, "wait_prompt");
        assert_eq!(params["timeout"], 5_000);

        let finish = SocketMessage::Wait(crate::cli::IpcWait {
            condition: crate::cli::IpcWaitCondition::CommandFinish(crate::cli::IpcWaitCommon {
                timeout: 30_000,
                target: crate::cli::IpcTarget { window_id: Some(3) },
            }),
        });
        let (method, params) = message_request(&finish).unwrap();
        assert_eq!(method, "wait_command_finish");
        assert_eq!(params["target"]["window_id"], 3);

        // Scopes travel with the text wait they restrict.
        let scoped = SocketMessage::Wait(crate::cli::IpcWait {
            condition: crate::cli::IpcWaitCondition::Text(crate::cli::IpcWaitText {
                text: String::from("PS>"),
                regex: false,
                after_screen: None,
                line: Some(-1),
                rect: None,
                common: crate::cli::IpcWaitCommon {
                    timeout: 5_000,
                    target: crate::cli::IpcTarget::default(),
                },
            }),
        });
        let (method, params) = message_request(&scoped).unwrap();
        assert_eq!(method, "wait_text");
        assert_eq!(params["line"], -1);
        assert_eq!(params["rect"], Value::Null);

        // Hand-written wire JSON omits what it does not need: optional wait fields and an
        // empty target decode to focused-window defaults rather than `invalid_params`.
        let minimal: crate::cli::IpcWaitText = serde_json::from_value(json!({
            "text": "ready",
            "common": {"timeout": 1000, "target": {}},
        }))
        .unwrap();
        assert!(!minimal.regex);
        assert_eq!(minimal.after_screen, None);
        assert_eq!(minimal.line, None);
        assert_eq!(minimal.rect, None);
        assert_eq!(minimal.common.target.window_id, None);
    }

    #[test]
    fn plan_version_two_accepts_named_assertion_plans() {
        let plan: IpcAutomationPlan = serde_json::from_value(json!({
            "version": 2,
            "name": "git-commit-verification",
            "steps": [
                {
                    "id": "await_prompt",
                    "method": "wait_prompt",
                    "params": {"common": {"timeout": 5000, "target": {}}},
                },
                {
                    "id": "assert_output",
                    "method": "wait_text",
                    "params": {"text": "On branch main"},
                    "assert": {
                        "text_contains": "On branch main",
                        "window_id": 1,
                        "lines_from_bottom": 10,
                        "timeout_ms": 3000,
                    },
                },
                {
                    "id": "assert_shape",
                    "method": "list_windows",
                    "assert": {"result_pointer": "", "result_equals": {"windows": []}},
                },
            ]
        }))
        .unwrap();
        assert_eq!(plan.name.as_deref(), Some("git-commit-verification"));
        let methods =
            ["wait_prompt", "wait_text", "list_windows"].into_iter().map(str::to_owned).collect();
        validate_plan(&plan, &methods).unwrap();

        // Version 1 plans without assertions keep validating unchanged.
        let legacy: IpcAutomationPlan = serde_json::from_value(json!({
            "version": 1,
            "steps": [{"id": "windows", "method": "list_windows"}]
        }))
        .unwrap();
        validate_plan(&legacy, &methods).unwrap();

        assert!(
            validate_plan(
                &IpcAutomationPlan {
                    version: 3,
                    name: None,
                    vars: BTreeMap::new(),
                    secrets: Vec::new(),
                    include: Vec::new(),
                    steps: vec![]
                },
                &methods,
            )
            .is_err()
        );
    }

    #[test]
    fn plan_assertions_reject_empty_and_mismatched_checks() {
        use crate::cli::IpcPlanAssertion;
        let valid = IpcPlanAssertion {
            text_contains: Some(String::from("done")),
            window_id: Some(json!(1)),
            timeout_ms: 5_000,
            lines_from_bottom: Some(10),
            result_pointer: None,
            result_equals: None,
        };
        assert!(validate_assertion("ok", &valid).is_ok());

        let missing_window = IpcPlanAssertion { window_id: None, ..valid.clone() };
        assert!(validate_assertion("no-window", &missing_window).is_err());

        let empty_text = IpcPlanAssertion { text_contains: Some(String::new()), ..valid.clone() };
        assert!(validate_assertion("empty", &empty_text).is_err());

        let nothing = IpcPlanAssertion {
            text_contains: None,
            window_id: None,
            timeout_ms: 5_000,
            lines_from_bottom: None,
            result_pointer: None,
            result_equals: None,
        };
        assert!(validate_assertion("nothing", &nothing).is_err());

        let half_result = IpcPlanAssertion {
            text_contains: None,
            result_pointer: Some(String::from("/window_id")),
            ..nothing.clone()
        };
        assert!(validate_assertion("half", &half_result).is_err());

        let bad_pointer = IpcPlanAssertion {
            result_pointer: Some(String::from("window_id")),
            result_equals: Some(json!(1)),
            ..nothing.clone()
        };
        assert!(validate_assertion("pointer", &bad_pointer).is_err());

        let bad_rows = IpcPlanAssertion { lines_from_bottom: Some(0), ..valid.clone() };
        assert!(validate_assertion("rows", &bad_rows).is_err());
    }

    #[test]
    fn report_destinations_are_validated_before_any_session_exists() {
        use crate::cli::IpcPlanReport::{Junit, Ndjson, Sarif};
        assert!(report_destination(Junit, &None, false).is_err());
        assert!(report_destination(Junit, &Some(PathBuf::from("x.xml")), true).is_err());
        assert!(report_destination(Ndjson, &Some(PathBuf::from("x.xml")), false).is_err());
        assert!(report_destination(Sarif, &None, false).is_err());
        assert!(report_destination(Sarif, &Some(PathBuf::from("x.sarif")), true).is_err());
        assert_eq!(
            report_destination(Junit, &Some(PathBuf::from("x.xml")), false).unwrap(),
            Some(PathBuf::from("x.xml"))
        );
        assert_eq!(
            report_destination(Sarif, &Some(PathBuf::from("x.sarif")), false).unwrap(),
            Some(PathBuf::from("x.sarif"))
        );
        assert_eq!(report_destination(Ndjson, &None, false).unwrap(), None);

        // A generated session name is process-scoped and does not claim anything.
        let name = test_session_name(None).unwrap();
        assert!(name.starts_with("vivido-test-"), "{name}");
    }

    #[test]
    fn junit_report_escapes_and_counts_steps() {
        assert_eq!(junit_escape("a&b<c>d\"e'f"), "a&amp;b&lt;c&gt;d&quot;e&apos;f");
        assert_eq!(truncate_excerpt("short"), "short");
        assert!(truncate_excerpt(&"x".repeat(3_000)).ends_with("[truncated]"));

        let step = |id: &str| IpcAutomationPlanStep {
            id: id.to_owned(),
            method: String::from("typing"),
            params: json!({}),
            bind: BTreeMap::new(),
            when: None,
            on_error: IpcPlanErrorPolicy::Abort,
            verify: None,
            assert: None,
        };
        let started = std::time::Instant::now();
        let records = [
            PlanStepRecord::ok(&step("type<&>"), &started),
            PlanStepRecord::error(&step("check"), "expected \"x\"", Some(1), &started),
            PlanStepRecord::skipped(&step("later"), "condition_false", &started),
        ];
        let path =
            std::env::temp_dir().join(format!("vivido-junit-test-{}.xml", std::process::id()));
        write_junit_report(&Some(path.clone()), "suite&<test>", &records, 1).unwrap();
        let xml = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(xml.contains(r#"name="suite&amp;&lt;test&gt;""#), "{xml}");
        assert!(xml.contains(r#"tests="3" failures="1" skipped="1""#), "{xml}");
        assert!(xml.contains(r#"name="type&lt;&amp;&gt;""#), "{xml}");
        assert!(xml.contains("<failure message=\"expected &quot;x&quot;\">"), "{xml}");
        assert!(xml.contains("<skipped message=\"condition_false\"/>"), "{xml}");
    }

    #[test]
    fn sarif_report_marks_failures_passes_and_skips() {
        let step = |id: &str, method: &str| IpcAutomationPlanStep {
            id: id.to_owned(),
            method: method.to_owned(),
            params: json!({}),
            bind: BTreeMap::new(),
            when: None,
            on_error: IpcPlanErrorPolicy::Abort,
            verify: None,
            assert: None,
        };
        let started = std::time::Instant::now();
        let records = [
            PlanStepRecord::ok(&step("type", "typing"), &started),
            PlanStepRecord::error(&step("check", "get-text"), "expected \"x\"", Some(1), &started),
            PlanStepRecord::skipped(&step("later", "typing"), "condition_false", &started),
        ];
        let path =
            std::env::temp_dir().join(format!("vivido-sarif-test-{}.sarif", std::process::id()));
        write_sarif_report(&Some(path.clone()), "suite", &records, 1).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let log: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(log["version"], "2.1.0");
        let run = &log["runs"][0];
        assert_eq!(run["tool"]["driver"]["name"], "vivido");
        // One rule per distinct step method.
        let rules = run["tool"]["driver"]["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 2);
        assert!(rules.iter().any(|rule| rule["id"] == "typing"));
        assert!(rules.iter().any(|rule| rule["id"] == "get-text"));
        let results = run["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        let failed =
            results.iter().find(|result| result["properties"]["stepId"] == "check").unwrap();
        assert_eq!(failed["level"], "error");
        assert_eq!(failed["kind"], "fail");
        assert_eq!(failed["ruleId"], "get-text");
        assert_eq!(failed["message"]["text"], "expected \"x\"");
        let passed =
            results.iter().find(|result| result["properties"]["stepId"] == "type").unwrap();
        assert_eq!(passed["level"], "none");
        assert_eq!(passed["kind"], "pass");
        let skipped =
            results.iter().find(|result| result["properties"]["stepId"] == "later").unwrap();
        assert_eq!(skipped["level"], "none");
        assert_eq!(skipped["kind"], "notApplicable");
        assert_eq!(run["invocations"][0]["executionSuccessful"], false);
        assert_eq!(run["properties"]["suite"], "suite");
    }

    #[test]
    fn plan_vars_substitute_leaving_refs_alone() {
        use crate::cli::IpcAutomationPlan;

        let mut plan: IpcAutomationPlan = serde_json::from_value(json!({
            "version": 2,
            "vars": {"user": "bot", "token": "s3cret"},
            "secrets": ["token"],
            "steps": [
                {"id": "login", "method": "typing",
                 "params": {"text": "user=${user} pass=${token}"}},
                {"id": "use", "method": "inspect",
                 "params": {"window_id": {"$ref": "win"}, "tag": "by-${user}"},
                 "bind": {"win": "/window_id"}},
            ],
        }))
        .unwrap();
        let sets = parse_plan_set(&[String::from("user=root")]).unwrap();
        let secrets = apply_plan_bindings(&mut plan, &sets).unwrap();

        assert_eq!(secrets, [String::from("s3cret")]);
        assert_eq!(plan.vars["user"], "root");
        assert_eq!(plan.steps[0].params["text"], "user=root pass=s3cret");
        // `$ref` aliases name step bindings, not variables, so they survive substitution.
        assert_eq!(plan.steps[1].params["window_id"], json!({"$ref": "win"}));
        assert_eq!(plan.steps[1].params["tag"], "by-root");
    }

    #[test]
    fn plan_bindings_fail_closed() {
        use crate::cli::IpcAutomationPlan;

        let mut plan: IpcAutomationPlan = serde_json::from_value(json!({
            "version": 1,
            "steps": [{"id": "s", "method": "ping", "params": {"text": "hi ${missing}"}}],
        }))
        .unwrap();
        assert!(apply_plan_bindings(&mut plan, &BTreeMap::new()).is_err());

        let mut plan: IpcAutomationPlan = serde_json::from_value(json!({
            "version": 1,
            "vars": {"present": "yes"},
            "secrets": ["absent"],
            "steps": [{"id": "s", "method": "ping"}],
        }))
        .unwrap();
        // A secret without a value would silently disable masking: reject it instead.
        assert!(apply_plan_bindings(&mut plan, &BTreeMap::new()).is_err());

        assert!(parse_plan_set(&[String::from("NO_EQUALS")]).is_err());
        assert!(parse_plan_set(&[String::from("9bad=value")]).is_err());
        assert!(parse_plan_set(&[String::from("good=value")]).is_ok());
    }

    #[test]
    fn plan_secrets_are_masked_in_reports() {
        // Longest first, so an overlapping value masks completely.
        let mut ordered = [String::from("s3cret"), String::from("s3cret-long")].to_vec();
        ordered.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        assert_eq!(ordered, ["s3cret-long", "s3cret"]);

        assert_eq!(redact_secret_text("pass=s3cret-long!", &ordered), "pass=***!");
        assert_eq!(redact_secret_text("nothing to hide", &ordered), "nothing to hide");
        // Empty values never mask: masking "" would wedge *** between every character.
        assert_eq!(redact_secret_text("abc", &[String::new()]), "abc");
        // With no secrets the text keeps its exact previous code path.
        assert_eq!(redact_secret_text("abc", &[]), "abc");
    }

    #[test]
    fn plan_includes_flatten_in_order_with_cycle_detection() {
        struct TestDir(PathBuf);
        impl Drop for TestDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir =
            std::env::temp_dir().join(format!("vivido-plan-include-{}.d", std::process::id()));
        let _guard = TestDir(dir.clone());
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str| std::fs::write(dir.join(name), body).unwrap();

        write(
            "a.json",
            r#"{"version":2,"vars":{"a":"1","shared":"a"},
            "steps":[{"id":"a","method":"ping"}]}"#,
        );
        write(
            "b.json",
            r#"{"version":2,"vars":{"b":"2","shared":"b"},
            "steps":[{"id":"b","method":"ping"}]}"#,
        );
        write(
            "base.json",
            r#"{"version":2,"include":["a.json","b.json"],
            "vars":{"shared":"base"},"steps":[{"id":"base","method":"ping"}]}"#,
        );

        let plan = load_plan_file(&dir.join("base.json"), 0, &mut Vec::new()).unwrap();
        let ids: Vec<_> = plan.steps.iter().map(|step| step.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "base"]);
        // Later includes override earlier ones; the including file overrides everything.
        assert_eq!(plan.vars["a"], "1");
        assert_eq!(plan.vars["b"], "2");
        assert_eq!(plan.vars["shared"], "base");

        // A plan that includes itself, directly or mutually, is rejected.
        write(
            "self.json",
            r#"{"version":2,"include":["self.json"],
            "steps":[{"id":"s","method":"ping"}]}"#,
        );
        assert!(load_plan_file(&dir.join("self.json"), 0, &mut Vec::new()).is_err());
        write(
            "c.json",
            r#"{"version":2,"include":["d.json"],
            "steps":[{"id":"c","method":"ping"}]}"#,
        );
        write(
            "d.json",
            r#"{"version":2,"include":["c.json"],
            "steps":[{"id":"d","method":"ping"}]}"#,
        );
        assert!(load_plan_file(&dir.join("c.json"), 0, &mut Vec::new()).is_err());

        // Includes resolve relative to the including file, not the working directory.
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        write("sub/inner.json", r#"{"version":2,"steps":[{"id":"i","method":"ping"}]}"#);
        write(
            "outer.json",
            r#"{"version":2,"include":["sub/inner.json"],
            "steps":[{"id":"o","method":"ping"}]}"#,
        );
        let plan = load_plan_file(&dir.join("outer.json"), 0, &mut Vec::new()).unwrap();
        let ids: Vec<_> = plan.steps.iter().map(|step| step.id.as_str()).collect();
        assert_eq!(ids, ["i", "o"]);
    }

    #[test]
    fn ambiguous_sessions_name_every_candidate_newest_first() {
        let registry = |name: &str, pid: u32, start: u64| crate::session::SessionRegistry {
            schema: 1,
            name: name.to_owned(),
            pid,
            instance_nonce: String::from("nonce"),
            vivido_version: String::from("test"),
            protocol_version: 2,
            endpoint_id: String::from("endpoint"),
            process_birth: crate::session::ProcessBirth::Linux { start_ticks: start },
            socket: std::path::PathBuf::from(format!("/tmp/{name}.sock")),
            headless: true,
            columns: 80,
            lines: 24,
        };
        let sessions = [registry("hl-old", 100, 10), registry("hl-new", 200, 20)];
        let error = ambiguous_sessions_error(&sessions);
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        let message = error.to_string();
        assert!(message.contains("\"hl-old\""), "every candidate is named: {message}");
        assert!(message.contains("\"hl-new\""), "every candidate is named: {message}");
        assert!(message.contains("--target"), "the fix is actionable: {message}");
        assert!(
            message.find("\"hl-new\"").unwrap() < message.find("\"hl-old\"").unwrap(),
            "newest session is listed first: {message}"
        );
    }

    #[test]
    fn every_emitted_event_kind_is_advertised() {
        // `EVENT_KINDS` is both the handshake advertisement and the `subscribe` allowlist, so a
        // kind missing from it is delivered to unfiltered subscriptions and rejected when asked for
        // by name. `directory_changed` was in exactly that state: emitted on OSC 7, documented in
        // `docs/ipc.md`, and unreachable. `AutomationHub::emit_payload` now debug-asserts against
        // this list; this pins the kind that was missing and the list's shape.
        assert!(
            EVENT_KINDS.contains(&"directory_changed"),
            "OSC 7 emits directory_changed, so a client must be able to subscribe to it"
        );

        let mut sorted = EVENT_KINDS.to_vec();
        sorted.sort_unstable();
        let unique = sorted.len();
        sorted.dedup();
        assert_eq!(sorted.len(), unique, "an advertised kind is listed twice");
    }

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::os::unix::io::AsRawFd;

    use serde_json::json;

    use super::*;

    #[test]
    fn bounded_plan_accepts_backward_only_alias_references() {
        let plan: IpcAutomationPlan = serde_json::from_value(json!({
            "version": 1,
            "steps": [
                {
                    "id": "resolve",
                    "method": "inspect",
                    "params": {"window_id": 42},
                    "bind": {"target": "/window/window_id"}
                },
                {
                    "id": "capture",
                    "method": "screenshot",
                    "params": {"window_id": {"$ref": "target"}},
                    "when": {"reference": "target", "equals": 42}
                }
            ]
        }))
        .unwrap();
        let methods = ["inspect".to_owned(), "screenshot".to_owned()].into_iter().collect();
        validate_plan(&plan, &methods).unwrap();

        let aliases = BTreeMap::from([(String::from("target"), json!(42))]);
        assert_eq!(
            resolve_plan_references(&plan.steps[1].params, &aliases).unwrap(),
            json!({"window_id": 42})
        );

        let no_params: IpcAutomationPlan = serde_json::from_value(json!({
            "version": 1,
            "steps": [{"id": "windows", "method": "list_windows"}]
        }))
        .unwrap();
        let methods = ["list_windows".to_owned()].into_iter().collect();
        validate_plan(&no_params, &methods).unwrap();
        assert_eq!(no_params.steps[0].params, json!({}));
    }

    #[test]
    fn plan_rejects_forward_alias_references_and_unbounded_steps() {
        let forward: IpcAutomationPlan = serde_json::from_value(json!({
            "version": 1,
            "steps": [{
                "id": "capture",
                "method": "screenshot",
                "params": {"window_id": {"$ref": "later"}},
                "bind": {"later": "/window_id"}
            }]
        }))
        .unwrap();
        let methods = ["screenshot".to_owned()].into_iter().collect();
        assert!(validate_plan(&forward, &methods).is_err());

        let step = forward.steps[0].clone();
        let oversized = IpcAutomationPlan {
            version: 1,
            name: None,
            vars: BTreeMap::new(),
            secrets: Vec::new(),
            include: Vec::new(),
            steps: vec![step; MAX_AUTOMATION_PLAN_STEPS + 1],
        };
        assert!(validate_plan(&oversized, &methods).is_err());
    }

    #[test]
    fn handshake_classifies_standard_and_host_methods() {
        let descriptors = [MethodCapability::host("vivida_layout", MethodClass::Observe, false)];
        let claimed = [String::from("vivida_layout")].into_iter().collect();
        let capabilities = advertised_method_capabilities(&claimed, &descriptors);
        assert!(capabilities.iter().any(|capability| {
            capability.name == "mouse"
                && capability.class == MethodClass::Input
                && capability.mutating
                && !capability.host_claimed
        }));
        assert!(capabilities.iter().any(|capability| capability == &descriptors[0]));
    }

    #[test]
    fn protocol_envelopes_round_trip() {
        let request = RequestEnvelope {
            version: 1,
            id: 17,
            method: String::from("inspect"),
            params: json!({"window_id": 42}),
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        let decoded: RequestEnvelope = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded.version, 1);
        assert_eq!(decoded.id, 17);
        assert_eq!(decoded.method, "inspect");
    }

    #[test]
    fn synchronous_response_reader_skips_interleaved_events() {
        let frames = concat!(
            "{\"version\":2,\"subscription_id\":3,\"event_sequence\":8,\"event\":{}}\n",
            "{\"version\":2,\"id\":17,\"ok\":true,\"result\":{\"pong\":true}}\n"
        );
        let mut reader = BufReader::new(frames.as_bytes());
        assert_eq!(read_client_response(&mut reader, 17).unwrap(), json!({"pong": true}));
    }

    #[test]
    fn vivid_trace_around_is_structured_and_bounded() {
        let params = crate::cli::IpcVividTrace {
            target: crate::cli::IpcTarget::default(),
            after: None,
            tail: false,
            before: None,
            around: Some(420),
            preceding: 64,
            following: 16,
            limit: 128,
            timeout: 30_000,
            follow: false,
            session_id: None,
            context_id: None,
            surface_id: None,
            track_id: None,
            category: None,
            recovery_only: false,
        };
        let value = vivid_trace_params(&params).unwrap();
        assert_eq!(value["around"], json!({"sequence": 420, "preceding": 64, "following": 16}));
        assert!(value.get("preceding").is_none());
        assert!(value.get("following").is_none());

        let mut invalid = params.clone();
        invalid.preceding = 0;
        invalid.following = 0;
        assert!(
            validate_message(&SocketMessage::Vivid { command: IpcVividCommand::Trace(invalid) })
                .is_err()
        );
    }

    #[test]
    fn legacy_raw_enum_is_not_a_request_envelope() {
        let legacy = br#"{"GetText":{"rows":1}}"#;
        assert_eq!(decode_request(legacy).unwrap_err().code, "invalid_request");
    }

    #[test]
    fn duplicate_request_id_keeps_original_request_active() {
        let (connection, output) = test_connection();
        assert!(insert_request_id(&connection, 17));
        assert!(!insert_request_id(&connection, 17));
        assert!(connection.inner.in_flight.lock().unwrap().contains(&17));

        let frame = output.recv().unwrap();
        let response: ResponseEnvelope = serde_json::from_slice(&frame.bytes).unwrap();
        assert_eq!(response.id, 17);
        assert_eq!(response.error.unwrap().code, "duplicate_request_id");

        connection.reply(17, json!({"done": true}));
        assert!(!connection.inner.in_flight.lock().unwrap().contains(&17));
    }

    #[test]
    fn in_flight_request_limit_is_enforced() {
        let (connection, output) = test_connection();
        for id in 0..MAX_IN_FLIGHT_REQUESTS as u64 {
            assert!(insert_request_id(&connection, id));
        }
        assert!(!insert_request_id(&connection, 1_000));
        let frame = output.recv().unwrap();
        let response: ResponseEnvelope = serde_json::from_slice(&frame.bytes).unwrap();
        assert_eq!(response.error.unwrap().code, "limit_exceeded");
        assert_eq!(connection.inner.in_flight.lock().unwrap().len(), MAX_IN_FLIGHT_REQUESTS);
    }

    #[test]
    fn thousand_event_burst_keeps_every_sequence() {
        use crate::automation::{AutomationHub, SubscriptionRequest};
        use std::collections::HashSet;
        use std::time::Duration;

        let (connection, output) = test_connection();
        let mut hub = AutomationHub::default();
        hub.subscribe(
            connection,
            1,
            SubscriptionRequest {
                target: None,
                all_windows: true,
                kinds: HashSet::new(),
                since_event: None,
                current_sequences: json!({}),
            },
        )
        .unwrap();
        // The subscribe acknowledgement is not part of the burst.
        let _ = output.recv().unwrap();

        const BURST: u64 = 1500;
        for n in 1..=BURST {
            hub.emit(Some(1), "bell", json!({"n": n}));
        }
        let mut sequences = Vec::with_capacity(BURST as usize);
        for _ in 0..BURST {
            // `recv_timeout`, never `recv`: a regression must fail, not hang the suite.
            let frame =
                output.recv_timeout(Duration::from_secs(5)).expect("burst frame was dropped");
            let envelope: SubscriptionEventEnvelope = serde_json::from_slice(&frame.bytes).unwrap();
            assert_ne!(
                envelope.event.get("type").and_then(Value::as_str),
                Some("overflow"),
                "lost events inside a {BURST}-event burst",
            );
            sequences.push(envelope.event_sequence);
        }
        assert_eq!(sequences, (1..=BURST).collect::<Vec<_>>());
    }

    #[test]
    fn saturated_subscriber_reports_dropped_range_in_overflow_envelope() {
        use crate::automation::{AutomationHub, SubscriptionRequest};
        use std::collections::HashSet;
        use std::time::Duration;

        let (connection, output) = test_connection();
        let mut hub = AutomationHub::default();
        hub.subscribe(
            connection,
            1,
            SubscriptionRequest {
                target: None,
                all_windows: true,
                kinds: HashSet::new(),
                since_event: None,
                current_sequences: json!({}),
            },
        )
        .unwrap();
        // The subscribe acknowledgement is not part of the burst.
        output.recv_timeout(Duration::from_secs(5)).expect("subscribe acknowledgement");

        // Fill every slot without draining: the subscriber is behind by design.
        for _ in 0..MAX_SUBSCRIBER_EVENTS {
            hub.emit(Some(1), "bell", json!({}));
        }
        // Beyond the bound events are dropped, never queued.
        const DROPPED: u64 = 10;
        for _ in 0..DROPPED {
            hub.emit(Some(1), "bell", json!({}));
        }
        // Draining frees each frame's slot; the pending dropped range survives.
        for _ in 0..MAX_SUBSCRIBER_EVENTS {
            output.recv_timeout(Duration::from_secs(5)).expect("queued frame");
        }
        // The next emit flushes the pending overflow envelope ahead of its own event.
        hub.emit(Some(1), "bell", json!({}));
        let frame = output.recv_timeout(Duration::from_secs(5)).expect("overflow envelope");
        let envelope: SubscriptionEventEnvelope = serde_json::from_slice(&frame.bytes).unwrap();
        assert_eq!(envelope.event.get("type").and_then(Value::as_str), Some("overflow"));
        let first_dropped = MAX_SUBSCRIBER_EVENTS as u64 + 1;
        assert_eq!(envelope.event["data"]["first_dropped_sequence"].as_u64(), Some(first_dropped));
        assert_eq!(
            envelope.event["data"]["last_dropped_sequence"].as_u64(),
            Some(first_dropped + DROPPED - 1)
        );
        // The triggering event itself still arrives, in sequence, right after.
        let frame = output.recv_timeout(Duration::from_secs(5)).expect("event after overflow");
        let envelope: SubscriptionEventEnvelope = serde_json::from_slice(&frame.bytes).unwrap();
        assert_eq!(envelope.event.get("type").and_then(Value::as_str), Some("bell"));
        assert_eq!(envelope.event_sequence, first_dropped + DROPPED);
    }

    #[test]
    fn subscription_queue_is_bounded_per_subscriber() {
        let (connection, output) = test_connection();
        let queued = Arc::new(AtomicUsize::new(0));
        for sequence in 1..=MAX_SUBSCRIBER_EVENTS as u64 {
            connection
                .event(
                    SubscriptionEventEnvelope {
                        version: 1,
                        subscription_id: 7,
                        event_sequence: sequence,
                        window_id: Some(42),
                        event: json!({"type": "bell", "data": {}}),
                    },
                    &queued,
                )
                .unwrap();
        }
        assert_eq!(queued.load(Ordering::Acquire), MAX_SUBSCRIBER_EVENTS);
        let error = connection
            .event(
                SubscriptionEventEnvelope {
                    version: 1,
                    subscription_id: 7,
                    event_sequence: 999,
                    window_id: Some(42),
                    event: json!({"type": "bell", "data": {}}),
                },
                &queued,
            )
            .unwrap_err();
        assert_eq!(error.code, "subscription_overflow");

        drop(output.recv().unwrap());
        assert_eq!(queued.load(Ordering::Acquire), MAX_SUBSCRIBER_EVENTS - 1);
    }

    #[test]
    fn exec_is_an_advertised_process_method() {
        assert!(METHODS.contains(&"exec"));
        assert_eq!(method_class("exec"), (MethodClass::Process, true));

        let (method, params) = message_request(&SocketMessage::Exec(crate::cli::IpcExec {
            command: String::from("cargo check"),
            window_id: Some(1),
            timeout: 60_000,
        }))
        .unwrap();
        assert_eq!(method, "exec");
        assert_eq!(params["command"], "cargo check");
        assert_eq!(params["timeout"], 60_000);

        assert!(
            validate_message(&SocketMessage::Exec(crate::cli::IpcExec {
                command: String::from("ok"),
                window_id: None,
                timeout: 0,
            }))
            .is_err()
        );
        assert!(
            validate_message(&SocketMessage::Exec(crate::cli::IpcExec {
                command: "x".repeat(crate::exec::MAX_EXEC_COMMAND_BYTES + 1),
                window_id: None,
                timeout: 1_000,
            }))
            .is_err()
        );
    }

    #[test]
    fn find_text_is_an_advertised_observe_method() {
        assert!(METHODS.contains(&"find_text"));
        assert_eq!(method_class("find_text"), (MethodClass::Observe, false));

        let (method, params) = message_request(&SocketMessage::FindText(crate::cli::IpcFindText {
            pattern: String::from("Submit"),
            regex: false,
            window_id: None,
            max_matches: 50,
        }))
        .unwrap();
        assert_eq!(method, "find_text");
        assert_eq!(params["pattern"], "Submit");
        assert_eq!(params["max_matches"], 50);
    }

    #[test]
    fn partial_frame_is_read_until_newline() {
        let (mut client, server) = LocalStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            client.write_all(br#"{"version":1,"id":1,"method":"hello","params":{}"#).unwrap();
            client.write_all(b"}\n").unwrap();
        });
        let (tx, _rx) = mpsc::sync_channel(4);
        let connection = IpcConnection {
            inner: Arc::new(ConnectionInner {
                id: 1,
                output: tx,
                in_flight: Mutex::new(HashSet::new()),
                alive: AtomicBool::new(true),
                authority: Default::default(),
                shutdown: Mutex::new(None),
            }),
        };
        let frame = read_request_frame(&mut BufReader::new(server), &connection).unwrap();
        assert_eq!(decode_request(&frame).unwrap().method, "hello");
        writer.join().unwrap();
    }

    #[test]
    fn rejects_oversized_frame() {
        let (mut client, server) = LocalStream::pair().unwrap();
        let writer = std::thread::spawn(move || {
            client.write_all(&vec![b'x'; MAX_REQUEST_FRAME_BYTES + 1]).unwrap();
        });
        let (tx, _rx) = mpsc::sync_channel(4);
        let connection = IpcConnection {
            inner: Arc::new(ConnectionInner {
                id: 1,
                output: tx,
                in_flight: Mutex::new(HashSet::new()),
                alive: AtomicBool::new(true),
                authority: Default::default(),
                shutdown: Mutex::new(None),
            }),
        };
        assert!(read_request_frame(&mut BufReader::new(server), &connection).is_none());
        writer.join().unwrap();
    }

    /// The IPC surface injects input and reads screen content, so its socket is owner-only —
    /// stated outright rather than inherited from whatever umask the shell happened to have.
    #[test]
    #[cfg(unix)]
    fn socket_is_owner_only_regardless_of_umask() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("vivido.sock");

        // SAFETY: umask has no preconditions. It is process-wide, so it is restored immediately
        // and held for no longer than the bind.
        let previous = unsafe { libc::umask(0) };
        let bound = bind_socket(&path);
        // SAFETY: restore this process-wide scalar mask; the test holds its umask guard.
        unsafe { libc::umask(previous) };

        let Some(_socket) = bound_socket_or_skip(bound) else {
            return;
        };
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// A socket belonging to somebody else is declined before a byte is written to it.
    ///
    /// Explicit endpoint overrides also undergo ownership verification.
    #[test]
    #[cfg(unix)]
    fn a_socket_owned_by_another_user_is_refused_before_connecting() {
        use std::os::unix::fs::MetadataExt;

        let directory = tempfile::tempdir().unwrap();
        let ours = directory.path().join("ours.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&ours).unwrap();
        require_socket_owner(&ours).expect("a path this user owns is accepted");

        // Faking a peer uid needs privileges this runner may not have; an existing path owned by
        // another user proves the same predicate without them.
        let Some(theirs) =
            ["/etc/hosts", "/bin/sh", "/usr/bin/env"].into_iter().map(Path::new).find(|path| {
                fs::symlink_metadata(path).is_ok_and(|metadata| metadata.uid() != effective_uid())
            })
        else {
            eprintln!("skipping foreign-owner test: this runner owns every candidate path");
            return;
        };
        let error =
            require_socket_owner(theirs).expect_err("a socket owned by another user is refused");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    }

    #[test]
    #[cfg(unix)]
    fn accepted_connections_are_restored_to_blocking_mode() {
        let (_client, server) = LocalStream::pair().unwrap();
        server.set_nonblocking(true).unwrap();
        configure_connection(&server).unwrap();

        // SAFETY: server owns this live descriptor; F_GETFL has no pointer arguments.
        let flags = unsafe { libc::fcntl(server.as_raw_fd(), libc::F_GETFL) };
        assert_ne!(flags, -1);
        assert_eq!(flags & libc::O_NONBLOCK, 0);
    }

    #[test]
    fn hello_advertises_required_limits() {
        let hello = hello_result(&Options::default(), &Default::default(), &[]);
        assert_eq!(hello["protocol_version"], 2);
        assert_eq!(hello["limits"]["connections"], 32);
        #[cfg(windows)]
        assert_eq!(hello["limits"]["max_conpty_windows"], 64);
        #[cfg(not(windows))]
        assert!(hello["limits"]["max_conpty_windows"].is_null());
        assert!(hello["methods"].as_array().unwrap().iter().any(|value| value == "get_grid"));
        for method in [
            "vivid_sessions",
            "vivid_surfaces",
            "vivid_surface_status",
            "vivid_tracks",
            "vivid_track_status",
            "vivid_scene_status",
            "wait_vivid_track",
            "set_geometry",
            "set_visible",
            "set_level",
        ] {
            assert!(hello["methods"].as_array().unwrap().iter().any(|value| value == method));
        }
        assert!(hello["event_kinds"].as_array().unwrap().iter().any(|value| value == "moved"));
        for retired in
            ["vivid_sources", "vivid_source_status", "vivid_milestones", "wait_vivid_source"]
        {
            assert!(!hello["methods"].as_array().unwrap().iter().any(|value| value == retired));
        }
    }

    #[test]
    fn hello_advertises_host_claimed_methods_beside_vivido_own() {
        let claimed =
            [String::from("vvbox_list_tabs"), String::from("create_window")].into_iter().collect();

        let methods = advertised_methods(&claimed);
        // A host name is added once, and re-claiming a built-in never duplicates it.
        assert_eq!(methods.iter().filter(|method| *method == "vvbox_list_tabs").count(), 1);
        assert_eq!(methods.iter().filter(|method| *method == "create_window").count(), 1);
        // Claiming does not withdraw anything Vivido still answers itself.
        assert!(methods.iter().any(|method| method == "get_grid"));

        assert!(
            !advertised_methods(&Default::default())
                .iter()
                .any(|method| method == "vvbox_list_tabs")
        );
    }

    /// A connection from this very process is by definition the owner, so it must be accepted.
    #[test]
    #[cfg(unix)]
    fn the_owner_is_accepted_on_both_ends_of_a_socket() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("owner.sock");
        let Some(listener) = bound_socket_or_skip(LocalListener::bind(&path)) else {
            return;
        };
        let client = std::thread::spawn({
            let path = path.clone();
            move || LocalStream::connect(&path).expect("client accepts server owner")
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        let _server = loop {
            match listener.accept() {
                Ok(server) => break server,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "owner connection was not accepted"
                    );
                    std::thread::yield_now();
                },
                Err(error) => panic!("server accepts client owner: {error}"),
            }
        };
        let _client = client.join().unwrap();
    }

    #[cfg(unix)]
    fn bound_socket_or_skip<T>(result: io::Result<T>) -> Option<T> {
        match result {
            Ok(socket) => Some(socket),
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!("skipping socket test: this runner forbids local socket binds");
                None
            },
            Err(error) => panic!("could not bind test socket: {error}"),
        }
    }

    /// Owner authentication runs on both pipe ends, and a blocked reader must not stall writes.
    #[test]
    #[cfg(windows)]
    fn the_owner_is_accepted_by_a_full_duplex_named_pipe() {
        let path = PathBuf::from(format!(r"\\.\pipe\vivido-owner-test-{}", std::process::id()));
        let listener = LocalListener::bind(&path).expect("bind");
        let client = std::thread::spawn({
            let path = path.clone();
            move || LocalStream::connect(&path).expect("client accepts server owner")
        });
        let mut server = listener.accept().expect("server accepts client owner");
        let mut client = client.join().unwrap();

        let mut server_reader = server.try_clone().unwrap();
        let mut client_reader = client.try_clone().unwrap();
        let server_read = std::thread::spawn(move || {
            let mut bytes = [0; 6];
            server_reader.read_exact(&mut bytes).unwrap();
            bytes
        });
        let client_read = std::thread::spawn(move || {
            let mut bytes = [0; 6];
            client_reader.read_exact(&mut bytes).unwrap();
            bytes
        });
        std::thread::sleep(Duration::from_millis(10));
        server.write_all(b"server").unwrap();
        client.write_all(b"client").unwrap();
        assert_eq!(&server_read.join().unwrap(), b"client");
        assert_eq!(&client_read.join().unwrap(), b"server");
    }

    /// The capability document tells a client whether it reached a windowless instance.
    #[test]
    fn hello_reports_whether_this_instance_is_headless() {
        let hello = hello_result(&Options::default(), &Default::default(), &[]);

        // A default processor describes a windowed instance without a named session.
        assert_eq!(hello["headless"], serde_json::json!(false));
        assert_eq!(hello["session"], Value::Null);
        assert!(hello["methods"].as_array().unwrap().iter().any(|value| value == "quit"));
    }

    #[test]
    fn extension_method_names_are_validated_before_endpoint_discovery() {
        let error = request_method(None, None, "invalid-method", json!({})).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
