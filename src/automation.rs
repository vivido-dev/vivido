//! Event-loop-owned state for agent automation.

use std::collections::{HashSet, VecDeque};
use std::process::ExitStatus;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};

use crate::polling::ipc::{IpcConnection, IpcError, MAX_SUBSCRIPTIONS, SubscriptionEventEnvelope};

pub const TRANSCRIPT_CAPACITY: usize = 1024 * 1024;
pub const EVENT_REPLAY_BYTES: usize = 4 * 1024 * 1024;
pub const EVENT_REPLAY_COUNT: usize = 4096;
pub const SCREEN_HISTORY_COUNT: usize = 1024;
pub const OUTPUT_EVENT_CHUNK: usize = 64 * 1024;

pub struct SubscriptionRequest {
    pub target: Option<u64>,
    pub all_windows: bool,
    pub kinds: HashSet<String>,
    pub since_event: Option<u64>,
    pub current_sequences: Value,
}

/// A sanitized, byte-exact rolling PTY transcript with monotonic offsets.
#[derive(Debug)]
pub struct Transcript {
    bytes: VecDeque<u8>,
    oldest_offset: u64,
    end_offset: u64,
}

impl Default for Transcript {
    fn default() -> Self {
        Self {
            bytes: VecDeque::with_capacity(TRANSCRIPT_CAPACITY),
            oldest_offset: 0,
            end_offset: 0,
        }
    }
}

impl Transcript {
    /// Append bytes after the authenticated Vivid marker scanner has removed marker envelopes.
    pub fn append(&mut self, bytes: &[u8]) -> (u64, u64) {
        let start = self.end_offset;
        self.end_offset = self.end_offset.saturating_add(bytes.len() as u64);
        if bytes.len() >= TRANSCRIPT_CAPACITY {
            self.bytes.clear();
            self.bytes.extend(&bytes[bytes.len() - TRANSCRIPT_CAPACITY..]);
        } else {
            let overflow =
                self.bytes.len().saturating_add(bytes.len()).saturating_sub(TRANSCRIPT_CAPACITY);
            self.bytes.drain(..overflow);
            self.bytes.extend(bytes);
        }
        self.oldest_offset = self.end_offset.saturating_sub(self.bytes.len() as u64);
        (start, self.end_offset)
    }

    pub fn oldest_offset(&self) -> u64 {
        self.oldest_offset
    }

    pub fn end_offset(&self) -> u64 {
        self.end_offset
    }

    /// Read retained bytes starting at an absolute offset.
    pub fn range(&self, start: u64, max_bytes: usize) -> Result<Vec<u8>, IpcError> {
        if start < self.oldest_offset {
            return Err(IpcError::new(
                "sequence_gap",
                format!(
                    "transcript offset {start} was evicted; oldest retained offset is {}",
                    self.oldest_offset
                ),
            )
            .with_data(json!({
                "requested_offset": start,
                "oldest_offset": self.oldest_offset,
                "end_offset": self.end_offset,
            })));
        }
        Ok(self.retained_bytes(start, max_bytes))
    }

    fn retained_bytes(&self, start: u64, max_bytes: usize) -> Vec<u8> {
        let relative = usize::try_from(start.saturating_sub(self.oldest_offset))
            .unwrap_or(usize::MAX)
            .min(self.bytes.len());
        let end = relative.saturating_add(max_bytes).min(self.bytes.len());

        // Copy by run rather than by byte: this reads back every byte of PTY output, so an
        // iterator over the ring shows up directly in the cost of ordinary terminal traffic.
        let (front, back) = self.bytes.as_slices();
        let mut data = Vec::with_capacity(end - relative);
        if relative < front.len() {
            data.extend_from_slice(&front[relative..end.min(front.len())]);
        }
        if end > front.len() {
            data.extend_from_slice(&back[relative.saturating_sub(front.len())..end - front.len()]);
        }
        data
    }

    /// Read the newest bytes, or bytes after an explicit absolute offset.
    pub fn snapshot(
        &self,
        after_offset: Option<u64>,
        max_bytes: usize,
    ) -> Result<TranscriptSnapshot, IpcError> {
        let start = match after_offset {
            Some(offset) => offset,
            None => self.end_offset.saturating_sub(max_bytes as u64).max(self.oldest_offset),
        };
        let data = self.range(start, max_bytes)?;
        let returned_end = start.saturating_add(data.len() as u64);
        Ok(TranscriptSnapshot {
            oldest_offset: self.oldest_offset,
            start_offset: start,
            end_offset: self.end_offset,
            returned_end_offset: returned_end,
            truncated: start > self.oldest_offset || returned_end < self.end_offset,
            data,
        })
    }
}

#[derive(Debug)]
pub struct TranscriptSnapshot {
    pub oldest_offset: u64,
    pub start_offset: u64,
    pub end_offset: u64,
    pub returned_end_offset: u64,
    pub truncated: bool,
    pub data: Vec<u8>,
}

impl TranscriptSnapshot {
    pub fn json(&self) -> Value {
        json!({
            "oldest_offset": self.oldest_offset,
            "start_offset": self.start_offset,
            "returned_end_offset": self.returned_end_offset,
            "end_offset": self.end_offset,
            "truncated": self.truncated,
            "data": base64::engine::general_purpose::STANDARD.encode(&self.data),
        })
    }
}

#[derive(Clone, Debug)]
pub struct ScreenChange {
    pub sequence: u64,
    /// `None` means the entire viewport was invalidated.
    pub rows: Option<Vec<u16>>,
}

#[derive(Debug)]
pub struct AutomationWindowState {
    pub(crate) act: crate::event::guarded_act::ActState,
    pub creation_index: u64,
    pub screen_sequence: u64,
    pub frame_sequence: u64,
    pub focus_confirmation: u64,
    pub resize_confirmation: u64,
    pub pending_focus_confirmations: u64,
    pub pending_resize_confirmations: u64,
    pub last_screen_change: Instant,
    pub screen_history: VecDeque<ScreenChange>,
    pub row_hashes: Vec<u64>,
    pub screen_metadata_hash: u64,
    pub transcript: Arc<Mutex<Transcript>>,
    pub exit_status: Option<ExitStatus>,
    /// Shell prompt/command tracking folded from OSC 133 markers. Unknown — no marker ever
    /// observed — until the shell emits integration sequences.
    pub shell: CommandExecutionState,
    pub waiters: Vec<Waiter>,
    pub pending_writes: Vec<PendingWrite>,
}

/// Semantic shell state tracked from OSC 133 (FinalTerm/FTCS) integration markers.
///
/// A state update costs one event-loop turn per marker — shells emit a handful per command —
/// and nothing at all when the shell emits no markers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandExecutionState {
    /// The shell is drawing a prompt or taking input (`A`/`P` through `B` until `C`).
    pub in_prompt: bool,
    /// A submitted command is running (between `C` and `D`).
    pub command_running: bool,
    /// Command line of the running command, when an emitter reports it inline.
    pub last_command_line: Option<String>,
    /// Exit code of the most recently finished command.
    pub last_exit_code: Option<i32>,
    /// Runtime of the most recently finished command, when its start was observed.
    pub last_duration: Option<Duration>,
    /// Count of commands started; distinguishes one command from the next.
    pub command_generation: u64,
    /// Count of commands finished; a `command-finish` wait resolves on the next increment.
    pub finished_count: u64,
    /// When the running command started; `None` when no command is running or its start was
    /// never observed.
    command_started_at: Option<Instant>,
}

/// One finished command, reported when its `D` marker folds into the tracked state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandFinished {
    /// Exit code the shell reported, when it reported one.
    pub exit_code: Option<i32>,
    /// Time between the observed start (`C`) and this finish; `None` when the shell emitted `D`
    /// without a start, as integrations do for an empty command line.
    pub duration: Option<Duration>,
}

impl CommandExecutionState {
    /// Fold one shell-lifecycle marker into the tracked state.
    ///
    /// Returns the finished command when the marker is `D`, so the caller can signal a slow one
    /// without re-reading the state.
    pub fn apply(
        &mut self,
        marker: crate::osc_notification::ShellIntegrationMarker,
        now: Instant,
    ) -> Option<CommandFinished> {
        use crate::osc_notification::ShellIntegrationMarker as Marker;
        match marker {
            // `B` ends the prompt, not the command line: the user has yet to type, so the shell
            // stays at its prompt until `C`. A prompt marker arriving mid-command (a nested
            // shell's prompt) also means the terminal now shows a prompt.
            Marker::PromptStart | Marker::InputStart => {
                self.in_prompt = true;
                self.command_running = false;
                self.command_started_at = None;
                None
            },
            Marker::CommandOutputStart => {
                self.in_prompt = false;
                self.command_running = true;
                self.last_command_line = None;
                self.command_started_at = Some(now);
                self.command_generation = self.command_generation.saturating_add(1);
                None
            },
            Marker::CommandFinished { exit_code } => {
                self.command_running = false;
                self.last_exit_code = exit_code;
                let duration =
                    self.command_started_at.map(|started| now.saturating_duration_since(started));
                self.last_duration = duration;
                self.command_started_at = None;
                self.finished_count = self.finished_count.saturating_add(1);
                Some(CommandFinished { exit_code, duration })
            },
        }
    }

    /// Whether the shell is sitting at a prompt ready to accept input.
    pub fn at_prompt(&self) -> bool {
        self.in_prompt && !self.command_running
    }
}

/// Viewport scope restricting a `wait text` match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextScope {
    /// The whole visible viewport (the historical behavior).
    Full,
    /// One viewport row: `0` is the top row, `-1` the bottom row.
    Line(i32),
    /// A viewport rectangle: column, row, width, height, all zero-based from the top-left.
    Rect { col: u16, row: u16, width: u16, height: u16 },
}

impl AutomationWindowState {
    pub fn new(creation_index: u64, transcript: Arc<Mutex<Transcript>>) -> Self {
        Self {
            act: Default::default(),
            creation_index,
            screen_sequence: 0,
            frame_sequence: 0,
            focus_confirmation: 0,
            resize_confirmation: 0,
            pending_focus_confirmations: 0,
            pending_resize_confirmations: 0,
            last_screen_change: Instant::now(),
            screen_history: VecDeque::with_capacity(SCREEN_HISTORY_COUNT),
            row_hashes: Vec::new(),
            screen_metadata_hash: 0,
            transcript,
            exit_status: None,
            shell: CommandExecutionState::default(),
            waiters: Vec::new(),
            pending_writes: Vec::new(),
        }
    }

    pub fn record_screen_change(&mut self, rows: Option<Vec<u16>>) -> u64 {
        self.screen_sequence = self.screen_sequence.saturating_add(1);
        self.last_screen_change = Instant::now();
        self.screen_history.push_back(ScreenChange { sequence: self.screen_sequence, rows });
        while self.screen_history.len() > SCREEN_HISTORY_COUNT {
            self.screen_history.pop_front();
        }
        self.screen_sequence
    }

    pub fn record_frame(&mut self) -> u64 {
        self.frame_sequence = self.frame_sequence.saturating_add(1);
        self.frame_sequence
    }
}

#[derive(Debug)]
pub struct PendingWrite {
    pub token: u64,
    pub bytes: usize,
    pub connection: IpcConnection,
    pub request_id: u64,
    pub deadline: Instant,
}

#[derive(Debug)]
pub struct Waiter {
    pub connection: IpcConnection,
    pub request_id: u64,
    pub deadline: Instant,
    pub kind: WaitKind,
}

#[derive(Debug)]
pub enum WaitKind {
    Text {
        pattern: String,
        regex: bool,
        after_screen: Option<u64>,
        scope: TextScope,
    },
    /// Resolve when the shell sits at a prompt (`OSC 133;A` with no command running).
    Prompt,
    /// Resolve on the next command finish after registration, reporting its exit code.
    CommandFinish {
        after_count: u64,
        started: Instant,
    },
    Output {
        pattern: Vec<u8>,
        regex: bool,
        start_offset: u64,
    },
    ScreenChange {
        after: u64,
    },
    ScreenStable {
        quiet: Duration,
        after_screen: Option<u64>,
    },
    Frame {
        after: u64,
    },
    VividTrack {
        session_id: u64,
        context_id: u64,
        surface_id: u64,
        track_id: u64,
        channel_generation: u64,
        condition: u64,
        value: Option<u64>,
    },
    VividTrace {
        after_sequence: u64,
        limit: u16,
        filter: crate::vivid::trace::TraceFilter,
    },
    Exit,
    Resize {
        columns: Option<u16>,
        rows: Option<u16>,
        width: u32,
        height: u32,
        after_resize: u64,
        pty_token: Option<u64>,
        pty_complete: bool,
    },
    Gesture {
        after_frame: Option<u64>,
        pty_token: Option<u64>,
        pty_complete: bool,
        written_bytes: usize,
        points: usize,
        duration_ms: u64,
    },
    Focus {
        after_focus: u64,
    },
    /// A file drop this request started, answered with the receiver's result.
    FileDrop {
        handle: crate::vivid::file_drop::DropHandle,
    },
}

#[derive(Clone, Debug)]
struct StoredEvent {
    sequence: u64,
    window_id: Option<u64>,
    kind: String,
    payload: StoredPayload,
    encoded_size: usize,
}

/// The body of a retained event.
///
/// Output keeps its raw bytes and is encoded only for a subscriber that actually receives it.
/// Nearly all retained output is never read by anyone, and base64 both costs a pass over every
/// byte and stores a third more than the bytes it describes.
#[derive(Clone, Debug)]
enum StoredPayload {
    Json(Value),
    Output { start_offset: u64, end_offset: u64, bytes: Vec<u8> },
}

impl StoredPayload {
    fn to_value(&self) -> Value {
        match self {
            Self::Json(value) => value.clone(),
            Self::Output { start_offset, end_offset, bytes } => json!({
                "start_offset": start_offset,
                "end_offset": end_offset,
                "data": base64::engine::general_purpose::STANDARD.encode(bytes),
            }),
        }
    }

    /// Contribution to the replay ring's byte budget, which bounds retained memory.
    ///
    /// Both arms are an upper bound on the bytes the ring actually holds, never on the bytes a
    /// subscriber would read off the wire. Those two differ by an order of magnitude for JSON, so
    /// measuring the wrong one silently multiplies the budget.
    fn encoded_size(&self) -> usize {
        match self {
            Self::Json(value) => json_footprint(value),
            // Charge what a subscriber would receive: base64 emits four bytes per three. That
            // over-charges the retained `Vec<u8>` by a third, which keeps the bound conservative.
            Self::Output { bytes, .. } => bytes.len().div_ceil(3) * 4,
        }
    }
}

/// Approximate heap bytes retained by a `Value` tree.
///
/// This charged `serde_json::to_vec(value).len()` — the *serialized* length — against a budget
/// documented as bounding retained memory. The ring holds the parsed tree instead, and the two are
/// nowhere near each other: `serde_json::Map` is a `BTreeMap`, whose nodes are a fixed block of
/// roughly 640 bytes holding up to eleven entries, so a three-key object retains ~640 bytes and
/// serializes to about forty. Measured on a live window, a 4 MiB budget was holding ~48 MiB of
/// `BTreeMap` nodes. Serializing the whole tree to measure it also threw the result away.
fn json_footprint(value: &Value) -> usize {
    /// `LeafNode<String, Value>`: two `u16`, a parent pointer, and eleven slots of each, which
    /// lands in the 640-byte allocation class.
    const BTREE_NODE_BYTES: usize = 640;
    /// `BTreeMap`'s per-node entry capacity (`2 * B - 1`, with `B == 6`).
    const BTREE_NODE_ENTRIES: usize = 11;

    let inline = size_of::<Value>();
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => inline,
        Value::String(text) => inline + text.capacity(),
        Value::Array(items) => {
            inline
                + items.capacity() * size_of::<Value>()
                + items.iter().map(json_footprint).sum::<usize>()
        },
        Value::Object(entries) => {
            // An empty object still owns a root node.
            let nodes = entries.len().div_ceil(BTREE_NODE_ENTRIES).max(1);
            inline
                + nodes * BTREE_NODE_BYTES
                + entries
                    .iter()
                    .map(|(key, value)| key.capacity() + json_footprint(value))
                    .sum::<usize>()
        },
    }
}

#[derive(Debug)]
struct Subscriber {
    id: u64,
    connection: IpcConnection,
    /// `None` means all windows. A targeted subscription always contains a concrete ID.
    window_id: Option<u64>,
    all_windows: bool,
    kinds: HashSet<String>,
    overflow: Option<(u64, u64)>,
    queued_events: Arc<AtomicUsize>,
}

impl Subscriber {
    fn matches(&self, event: &StoredEvent) -> bool {
        let output_gap = event.kind == "overflow" && self.kinds.contains("output");
        if !self.kinds.is_empty() && !self.kinds.contains(&event.kind) && !output_gap {
            return false;
        }
        if self.all_windows {
            return true;
        }
        event.window_id == self.window_id
    }

    fn send(&mut self, event: &StoredEvent) {
        if let Some((start, end)) = self.overflow {
            let overflow = SubscriptionEventEnvelope::new(
                self.id,
                end,
                self.window_id,
                json!({
                    "type": "overflow",
                    "data": {"first_dropped_sequence": start, "last_dropped_sequence": end},
                }),
            );
            if self.connection.event(overflow, &self.queued_events).is_err() {
                self.overflow = Some((start, event.sequence));
                return;
            }
            self.overflow = None;
        }

        let envelope = SubscriptionEventEnvelope::new(
            self.id,
            event.sequence,
            event.window_id,
            json!({"type": event.kind, "data": event.payload.to_value()}),
        );
        if self.connection.event(envelope, &self.queued_events).is_err() {
            self.overflow = Some(match self.overflow {
                Some((start, _)) => (start, event.sequence),
                None => (event.sequence, event.sequence),
            });
        }
    }
}

/// Process-global sequence, replay, and subscription state.
#[derive(Debug, Default)]
pub struct AutomationHub {
    event_sequence: u64,
    replay: VecDeque<StoredEvent>,
    replay_bytes: usize,
    subscribers: Vec<Subscriber>,
    next_subscription_id: u64,
    next_creation_index: u64,
    next_write_token: u64,
}

impl AutomationHub {
    pub fn next_creation_index(&mut self) -> u64 {
        self.next_creation_index = self.next_creation_index.saturating_add(1);
        self.next_creation_index
    }

    pub fn next_write_token(&mut self) -> u64 {
        self.next_write_token = self.next_write_token.saturating_add(1);
        self.next_write_token
    }

    pub fn event_sequence(&self) -> u64 {
        self.event_sequence
    }

    pub fn emit(&mut self, window_id: Option<u64>, kind: &str, data: Value) -> u64 {
        self.emit_payload(window_id, kind, StoredPayload::Json(data))
    }

    /// A coalesced PTY notification can fall behind the transcript. Preserve the retained
    /// prefix/suffix boundary explicitly so live and replaying consumers can recover.
    pub fn publish_pty_range(
        &mut self,
        window_id: u64,
        transcript: &Mutex<Transcript>,
        start: u64,
        end: u64,
    ) {
        let (oldest, retained, bytes) = {
            let transcript = transcript.lock().unwrap();
            let oldest = transcript.oldest_offset();
            let retained = start.max(oldest);
            let length = usize::try_from(end.saturating_sub(retained)).unwrap_or(usize::MAX);
            (oldest, retained, transcript.retained_bytes(retained, length))
        };
        let lost_end = end.min(oldest);
        if start < lost_end {
            self.emit(Some(window_id), "overflow", json!({
                "first_dropped_offset":start, "end_dropped_offset":lost_end, "oldest_offset":oldest,
            }));
        }
        self.emit_output(window_id, retained, &bytes);
    }

    pub fn emit_output(&mut self, window_id: u64, start: u64, bytes: &[u8]) {
        for (chunk_index, chunk) in bytes.chunks(OUTPUT_EVENT_CHUNK).enumerate() {
            let chunk_start = start.saturating_add((chunk_index * OUTPUT_EVENT_CHUNK) as u64);
            self.emit_payload(
                Some(window_id),
                "output",
                StoredPayload::Output {
                    start_offset: chunk_start,
                    end_offset: chunk_start.saturating_add(chunk.len() as u64),
                    bytes: chunk.to_vec(),
                },
            );
        }
    }

    fn emit_payload(&mut self, window_id: Option<u64>, kind: &str, payload: StoredPayload) -> u64 {
        // An unadvertised kind is delivered to unfiltered subscriptions but cannot be named by
        // `subscribe`, which validates against the same list. `directory_changed` sat in that state:
        // emitted, documented, and impossible to ask for.
        debug_assert!(
            crate::polling::ipc::EVENT_KINDS.contains(&kind),
            "event kind {kind:?} is emitted but not advertised in EVENT_KINDS"
        );
        self.event_sequence = self.event_sequence.saturating_add(1);
        let encoded_size = payload.encoded_size() + kind.len() + 128;
        let event = StoredEvent {
            sequence: self.event_sequence,
            window_id,
            kind: kind.to_owned(),
            payload,
            encoded_size,
        };

        for subscriber in &mut self.subscribers {
            if subscriber.matches(&event) {
                subscriber.send(&event);
            }
        }
        self.subscribers.retain(|subscriber| subscriber.connection.is_alive());

        // Retain after delivery so the event moves into the ring rather than being cloned into it.
        self.replay_bytes = self.replay_bytes.saturating_add(encoded_size);
        self.replay.push_back(event);
        while self.replay.len() > EVENT_REPLAY_COUNT || self.replay_bytes > EVENT_REPLAY_BYTES {
            if let Some(oldest) = self.replay.pop_front() {
                self.replay_bytes = self.replay_bytes.saturating_sub(oldest.encoded_size);
            }
        }

        self.event_sequence
    }

    pub fn subscribe(
        &mut self,
        connection: IpcConnection,
        request_id: u64,
        request: SubscriptionRequest,
    ) -> Result<u64, IpcError> {
        if self.subscribers.len() >= MAX_SUBSCRIPTIONS {
            return Err(IpcError::new("limit_exceeded", "Vivido allows at most 32 subscriptions"));
        }
        for kind in &request.kinds {
            if !crate::polling::ipc::EVENT_KINDS.contains(&kind.as_str()) {
                return Err(IpcError::new(
                    "invalid_params",
                    format!("unknown event kind {kind:?}"),
                ));
            }
        }
        if request.since_event.is_some_and(|since| since > self.event_sequence) {
            return Err(IpcError::new(
                "invalid_params",
                "since_event is newer than the current event sequence",
            ));
        }

        self.next_subscription_id = self.next_subscription_id.saturating_add(1);
        let mut subscriber = Subscriber {
            id: self.next_subscription_id,
            connection,
            window_id: request.target,
            all_windows: request.all_windows,
            kinds: request.kinds,
            overflow: None,
            queued_events: Arc::new(AtomicUsize::new(0)),
        };

        // Queue the correlated acknowledgement before replay events so CLI clients can establish
        // the subscription without attempting to decode an event as a response.
        subscriber.connection.reply(
            request_id,
            json!({
                "subscription_id": subscriber.id,
                "event_sequence": self.event_sequence,
            }),
        );

        if let Some(since) = request.since_event {
            let oldest =
                self.replay.front().map_or(self.event_sequence.saturating_add(1), |e| e.sequence);
            if since.saturating_add(1) < oldest {
                let gap = StoredEvent {
                    sequence: self.event_sequence,
                    window_id: request.target,
                    kind: String::from("overflow"),
                    payload: StoredPayload::Json(json!({
                        "requested_sequence": since,
                        "oldest_sequence": oldest,
                        "current_event_sequence": self.event_sequence,
                        "current_sequences": request.current_sequences,
                    })),
                    encoded_size: 0,
                };
                subscriber.send(&gap);
            } else {
                for event in self.replay.iter().filter(|event| event.sequence > since) {
                    if subscriber.matches(event) {
                        subscriber.send(event);
                    }
                }
            }
        }

        let id = subscriber.id;
        self.subscribers.push(subscriber);
        Ok(id)
    }

    pub fn unsubscribe(&mut self, connection_id: u64, subscription_id: u64) -> bool {
        let old_len = self.subscribers.len();
        self.subscribers.retain(|subscriber| {
            subscriber.connection.id() != connection_id || subscriber.id != subscription_id
        });
        old_len != self.subscribers.len()
    }

    pub fn disconnect(&mut self, connection_id: u64) {
        self.subscribers.retain(|subscriber| subscriber.connection.id() != connection_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_frame_carries_the_protocol_version() {
        // It carried a literal `1`, written when the protocol was version 1 and left behind when
        // the protocol moved to 2, so an event disagreed with every other frame on its connection.
        let envelope = SubscriptionEventEnvelope::new(
            1,
            1,
            Some(1),
            serde_json::json!({"type": "bell", "data": {}}),
        );

        assert_eq!(
            envelope.version,
            crate::polling::ipc::PROTOCOL_VERSION,
            "an event frame and a response frame must agree on the protocol version"
        );
        assert_ne!(envelope.version, 1, "the leftover value from protocol version 1");
    }

    #[test]
    #[should_panic(expected = "not advertised in EVENT_KINDS")]
    fn emitting_an_unadvertised_kind_is_caught_in_development() {
        // The guard that would have caught `directory_changed`: emitting a kind `subscribe` will
        // not accept means unfiltered subscribers see an event nobody can ask for by name.
        AutomationHub::default().emit(Some(1), "not_a_real_kind", serde_json::json!({}));
    }

    #[test]
    fn shell_markers_fold_into_prompt_and_command_state() {
        use crate::osc_notification::ShellIntegrationMarker as Marker;
        let mut shell = CommandExecutionState::default();
        let now = Instant::now();
        assert!(!shell.at_prompt(), "unknown state is not a prompt");

        assert_eq!(shell.apply(Marker::PromptStart, now), None);
        assert!(shell.at_prompt());
        assert_eq!(shell.command_generation, 0);

        // `B` closes the prompt and opens the input area: the shell is still idle.
        assert_eq!(shell.apply(Marker::InputStart, now), None);
        assert!(shell.at_prompt());
        assert!(!shell.command_running);
        assert_eq!(shell.command_generation, 0);

        assert_eq!(shell.apply(Marker::CommandOutputStart, now), None);
        assert!(!shell.at_prompt());
        assert!(shell.command_running);
        assert_eq!(shell.command_generation, 1);

        let finished = shell.apply(Marker::CommandFinished { exit_code: Some(2) }, now);
        assert!(!shell.command_running);
        assert!(!shell.at_prompt(), "a finish is not a prompt until the next prompt marker");
        assert_eq!(shell.last_exit_code, Some(2));
        assert_eq!(shell.finished_count, 1);
        assert_eq!(
            finished,
            Some(super::CommandFinished { exit_code: Some(2), duration: Some(Duration::ZERO) })
        );

        // A second command advances the generation so waits can tell commands apart; prompts
        // alone do not.
        assert_eq!(shell.apply(Marker::PromptStart, now), None);
        assert_eq!(shell.apply(Marker::InputStart, now), None);
        assert_eq!(shell.command_generation, 1);
        assert_eq!(shell.apply(Marker::CommandOutputStart, now), None);
        let second = shell.apply(Marker::CommandFinished { exit_code: None }, now);
        assert_eq!(
            second,
            Some(super::CommandFinished { exit_code: None, duration: Some(Duration::ZERO) })
        );
        assert_eq!(shell.command_generation, 2);
        assert_eq!(shell.finished_count, 2);
        assert_eq!(shell.last_exit_code, None);
    }

    #[test]
    fn shell_sitting_after_input_start_is_at_its_prompt() {
        use crate::osc_notification::ShellIntegrationMarker as Marker;
        // Standard integrations end every prompt with `B` and then wait for the user, so a
        // `wait prompt` registered at an idle shell sees exactly this state. It must be ready,
        // and Windows close confirmation must not see a running command.
        for markers in [
            [Marker::PromptStart, Marker::InputStart].as_slice(),
            &[Marker::PromptStart, Marker::PromptStart, Marker::InputStart],
            &[Marker::InputStart],
        ] {
            let mut shell = CommandExecutionState::default();
            for marker in markers {
                shell.apply(*marker, Instant::now());
            }
            assert!(shell.at_prompt(), "{markers:?}");
            assert!(!shell.command_running, "{markers:?}");
            assert_eq!(shell.command_generation, 0, "{markers:?}");
        }
    }

    #[test]
    fn shell_finish_reports_runtime_since_the_observed_start() {
        use crate::osc_notification::ShellIntegrationMarker as Marker;
        let mut shell = CommandExecutionState::default();
        let prompt = Instant::now();

        // Time spent typing after `B` is not command runtime; the clock starts at `C`.
        assert_eq!(shell.apply(Marker::InputStart, prompt), None);
        let start = prompt + Duration::from_secs(30);
        assert_eq!(shell.apply(Marker::CommandOutputStart, start), None);
        let later = start + Duration::from_secs(7);
        let finished = shell.apply(Marker::CommandFinished { exit_code: Some(0) }, later);
        assert_eq!(
            finished,
            Some(super::CommandFinished {
                exit_code: Some(0),
                duration: Some(Duration::from_secs(7)),
            })
        );
        assert_eq!(shell.last_duration, Some(Duration::from_secs(7)));
    }

    #[test]
    fn shell_finish_without_a_start_reports_no_runtime() {
        use crate::osc_notification::ShellIntegrationMarker as Marker;
        let mut shell = CommandExecutionState::default();
        let now = Instant::now();

        let finished = shell.apply(Marker::CommandFinished { exit_code: Some(1) }, now);
        assert_eq!(finished, Some(super::CommandFinished { exit_code: Some(1), duration: None }));
        assert_eq!(shell.last_duration, None);
        assert_eq!(shell.finished_count, 1);
    }

    #[test]
    fn shell_prompt_discards_a_start_without_a_finish() {
        use crate::osc_notification::ShellIntegrationMarker as Marker;
        let mut shell = CommandExecutionState::default();
        let start = Instant::now();

        assert_eq!(shell.apply(Marker::CommandOutputStart, start), None);
        assert_eq!(shell.apply(Marker::PromptStart, start + Duration::from_secs(60)), None);
        // The orphaned start must not leak into the next command's finish.
        let finished = shell
            .apply(Marker::CommandFinished { exit_code: Some(0) }, start + Duration::from_secs(61));
        assert_eq!(finished.and_then(|finished| finished.duration), None);
    }

    #[test]
    fn transcript_has_monotonic_offsets_and_eviction_gaps() {
        let mut transcript = Transcript::default();
        assert_eq!(transcript.append(b"abc"), (0, 3));
        assert_eq!(transcript.range(1, 8).unwrap(), b"bc");

        transcript.append(&vec![b'x'; TRANSCRIPT_CAPACITY + 5]);
        assert_eq!(transcript.end_offset(), TRANSCRIPT_CAPACITY as u64 + 8);
        assert_eq!(transcript.oldest_offset(), 8);
        assert_eq!(transcript.range(7, 1).unwrap_err().code, "sequence_gap");
    }

    #[test]
    fn transcript_snapshot_reports_exact_range() {
        let mut transcript = Transcript::default();
        transcript.append(b"abcdef");
        let snapshot = transcript.snapshot(None, 3).unwrap();
        assert_eq!(snapshot.start_offset, 3);
        assert_eq!(snapshot.returned_end_offset, 6);
        assert_eq!(snapshot.data, b"def");
        assert!(snapshot.truncated);
    }

    #[test]
    fn transcript_preserves_data_across_append_boundaries() {
        let mut transcript = Transcript::default();
        transcript.append(b"rea");
        transcript.append(b"dy> ");
        assert_eq!(transcript.range(0, 64).unwrap(), b"ready> ");
    }

    #[test]
    fn transcript_reads_back_every_byte_once_the_ring_wraps() {
        let mut transcript = Transcript::default();
        let byte_at = |offset: u64| (offset % 251) as u8;

        // Append past capacity in uneven chunks so the ring wraps and its storage is two runs.
        let mut written = 0u64;
        while written < TRANSCRIPT_CAPACITY as u64 * 2 {
            let length = 7000 + (written % 13) as usize;
            let chunk =
                (0..length).map(|index| byte_at(written + index as u64)).collect::<Vec<_>>();
            transcript.append(&chunk);
            written += length as u64;
        }
        assert!(!transcript.bytes.as_slices().1.is_empty(), "expected a wrapped ring");

        let oldest = transcript.oldest_offset();
        let end = transcript.end_offset();
        for start in [oldest, oldest + 1, oldest + 12345, end - 4096] {
            let data = transcript.range(start, 5000).unwrap();
            assert!(!data.is_empty());
            for (index, &byte) in data.iter().enumerate() {
                let offset = start + index as u64;
                assert_eq!(byte, byte_at(offset), "wrong byte at offset {offset}");
            }
        }

        // A read running past the end returns exactly the retained remainder.
        assert_eq!(transcript.range(end - 3, 1000).unwrap().len(), 3);
        assert!(transcript.range(end, 1000).unwrap().is_empty());
    }

    #[test]
    fn coalesced_pty_output_keeps_retained_suffix_and_replays_the_missing_offsets() {
        let mut transcript = Transcript::default();
        transcript.append(&vec![b'x'; TRANSCRIPT_CAPACITY + 4]);
        let transcript = std::sync::Mutex::new(transcript);
        let mut hub = AutomationHub::default();
        hub.publish_pty_range(7, &transcript, 1, 8);
        assert_eq!(hub.replay.len(), 2);
        let gap = &hub.replay[0];
        assert_eq!(gap.kind, "overflow");
        assert_eq!(gap.window_id, Some(7));
        assert_eq!(
            gap.payload.to_value(),
            json!({"first_dropped_offset":1,"end_dropped_offset":4,"oldest_offset":4})
        );
        assert!(
            matches!(&hub.replay[1].payload,StoredPayload::Output {start_offset:4,end_offset:8,bytes} if bytes == b"xxxx")
        );
        hub.publish_pty_range(7, &transcript, 0, 2);
        assert_eq!(hub.replay.len(), 3);
        assert_eq!(hub.replay[2].payload.to_value()["end_dropped_offset"], 2);
        let (connection, _receiver) = crate::polling::ipc::test_connection();
        let sub = super::Subscriber {
            id: 1,
            connection,
            window_id: Some(7),
            all_windows: false,
            kinds: ["output".to_owned()].into_iter().collect(),
            overflow: None,
            queued_events: Default::default(),
        };
        assert!(sub.matches(&hub.replay[0]));
        assert!(!(super::Subscriber { window_id: Some(8), ..sub }).matches(&hub.replay[0]));
    }

    #[test]
    fn the_replay_budget_charges_retained_bytes_not_serialized_bytes() {
        // The budget is documented as bounding retained memory, but it measured
        // `serde_json::to_vec(..).len()`. `serde_json::Map` is a `BTreeMap`, so even a three-key
        // object owns a ~640-byte node: a live window was holding ~48 MiB against a 4 MiB budget.
        let value = json!({"c": "x", "fg": 1, "bg": 2});
        let serialized = serde_json::to_vec(&value).expect("the sample serializes").len();
        let charged = StoredPayload::Json(value).encoded_size();

        assert!(serialized < 64, "the sample is small on the wire: {serialized} bytes");
        assert!(
            charged > 10 * serialized,
            "retained bytes ({charged}) must dominate serialized bytes ({serialized})",
        );
    }

    #[test]
    fn json_footprint_counts_nested_owners() {
        // Nesting must recurse: a row of cells costs a node per cell, not one node for the array.
        let cell = json!({"c": "x"});
        let one = json_footprint(&cell);
        let row = json!([cell.clone(), cell.clone(), cell]);

        assert!(
            json_footprint(&row) >= 3 * one,
            "an array of three objects retains at least three objects",
        );
        // A string's own bytes are charged on top of the inline `Value`.
        let short = json_footprint(&json!("a"));
        let long = json_footprint(&Value::String("a".repeat(500)));
        assert!(long >= 500, "a 500-byte string charges at least its bytes: {long}");
        assert!(long > short, "a longer string costs more: {short} then {long}");
    }

    #[test]
    fn the_replay_ring_stays_inside_its_byte_budget() {
        // Object-shaped events are exactly what overran the ring in production.
        let mut hub = AutomationHub::default();
        for sequence in 0..4_000u64 {
            hub.emit(
                Some(1),
                "screen_changed",
                json!({"screen_sequence": sequence, "full": false, "rows": [1, 2, 3]}),
            );
        }

        assert!(
            hub.replay_bytes <= EVENT_REPLAY_BYTES,
            "retained {} bytes against a {EVENT_REPLAY_BYTES} budget",
            hub.replay_bytes,
        );
        assert!(hub.replay.len() <= EVENT_REPLAY_COUNT);
        assert_eq!(
            hub.replay_bytes,
            hub.replay.iter().map(|event| event.encoded_size).sum::<usize>(),
            "eviction must keep the running total consistent with the ring",
        );
    }

    #[test]
    fn output_is_retained_unencoded_but_reads_back_in_the_wire_shape() {
        let mut hub = AutomationHub::default();
        hub.emit_output(7, 100, b"hello");

        let event = hub.replay.back().expect("the event is retained for replay");
        assert_eq!(event.kind, "output");
        assert_eq!(event.window_id, Some(7));
        assert!(
            matches!(&event.payload, StoredPayload::Output { bytes, .. } if bytes == b"hello"),
            "raw bytes are retained rather than base64",
        );
        assert_eq!(
            event.payload.to_value(),
            json!({"start_offset": 100, "end_offset": 105, "data": "aGVsbG8="}),
        );
    }

    #[test]
    fn long_output_is_split_into_contiguous_chunks() {
        let mut hub = AutomationHub::default();
        hub.emit_output(1, 40, &vec![b'x'; OUTPUT_EVENT_CHUNK + 5]);

        let offsets = hub
            .replay
            .iter()
            .map(|event| match &event.payload {
                StoredPayload::Output { start_offset, end_offset, .. } => {
                    (*start_offset, *end_offset)
                },
                other => panic!("expected output, got {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            offsets,
            [
                (40, 40 + OUTPUT_EVENT_CHUNK as u64),
                (40 + OUTPUT_EVENT_CHUNK as u64, 45 + OUTPUT_EVENT_CHUNK as u64),
            ]
        );
    }

    #[test]
    fn screen_history_is_bounded_and_monotonic() {
        let transcript = Arc::new(Mutex::new(Transcript::default()));
        let mut state = AutomationWindowState::new(1, transcript);
        for row in 0..SCREEN_HISTORY_COUNT + 10 {
            state.record_screen_change(Some(vec![row as u16]));
        }
        assert_eq!(state.screen_sequence, (SCREEN_HISTORY_COUNT + 10) as u64);
        assert_eq!(state.screen_history.len(), SCREEN_HISTORY_COUNT);
        assert_eq!(state.screen_history.front().unwrap().sequence, 11);
    }
}
