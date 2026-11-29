//! Serialized keyboard admission for a directly owned macOS PTY.

// Rust guideline compliant 2026-10-07

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::SyncSender;
use std::time::{Duration, Instant};

use vivid_protocol::revision::GrantGeneration;
use vivid_protocol::terminal_input::{
    Binding, Drain, EndReason, Event, Grant, HostRoute, Key, KeyPhase, Lane, MAX_EVENT_RATE,
    MAX_HELD, MAX_PASTE, MAX_TEXT, Operation, ReceiptWindow, Record, TextSource,
};

use super::PendingInput;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::input_relay::Frame;
use crate::terminal::tty::{EventedPty, InputDrainStatus};
use crate::vivid::terminal_input::Transport;

const CUTOVER_TIMEOUT: Duration = Duration::from_secs(2);
const REVOCATION_TIMEOUT: Duration = Duration::from_secs(1);
const RENEW_PERIOD: Duration = Duration::from_millis(250);
const OBSERVATION_PERIOD: Duration = Duration::from_millis(15);
const MAX_GESTURES: usize = 16;

/// One keyboard gesture with its original legacy encoding.
pub struct TerminalGesture {
    kind: Gesture,
    legacy: Vec<u8>,
}

enum Gesture {
    Key(Key, Option<String>),
    Text(TextSource, String),
    Paste(String),
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Oversized,
}

impl TerminalGesture {
    /// Creates a key transition and its independent native text commit.
    pub(crate) const fn key(key: Key, text: Option<String>, legacy: Vec<u8>) -> Self {
        Self { kind: Gesture::Key(key, text), legacy }
    }

    /// Creates one IME commit with its legacy representation.
    pub(crate) const fn text(text: String, legacy: Vec<u8>) -> Self {
        Self { kind: Gesture::Text(TextSource::InputMethod, text), legacy }
    }

    /// Creates one paste gesture with its legacy representation.
    pub(crate) const fn paste(text: String, legacy: Vec<u8>) -> Self {
        Self { kind: Gesture::Paste(text), legacy }
    }

    fn bytes(&self) -> usize {
        let text = match &self.kind {
            Gesture::Text(_, text) | Gesture::Paste(text) => text.len(),
            Gesture::Key(key, text) => key.logical.len() + text.as_ref().map_or(0, String::len),
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Gesture::Oversized => MAX_PASTE + 1,
        };
        text.max(self.legacy.len())
    }

    pub(crate) fn into_legacy(self) -> Vec<u8> {
        self.legacy
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn into_relay(self) -> Frame {
        if self.bytes() > MAX_PASTE + 12 {
            return Frame::OversizedGesture;
        }
        let Self { kind, legacy } = self;
        match kind {
            Gesture::Key(key, text) => Frame::Key {
                usage: key.usage,
                logical: key.logical,
                location: key.location as u8,
                modifiers: key.modifiers,
                phase: key.phase as u8,
                text,
                legacy,
            },
            Gesture::Text(_, text) => Frame::Text { text, legacy },
            Gesture::Paste(text) => Frame::Paste { text, legacy },
            Gesture::Oversized => Frame::OversizedGesture,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn from_relay(frame: Frame) -> std::io::Result<Self> {
        fn invalid() -> std::io::Error {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid terminal gesture")
        }

        let gesture = match frame {
            Frame::Key { usage, logical, location, modifiers, phase, text, legacy } => {
                let location = match location {
                    0 => vivid_protocol::terminal_input::KeyLocation::Standard,
                    1 => vivid_protocol::terminal_input::KeyLocation::Left,
                    2 => vivid_protocol::terminal_input::KeyLocation::Right,
                    3 => vivid_protocol::terminal_input::KeyLocation::Numpad,
                    _ => return Err(invalid()),
                };
                let phase = match phase {
                    0 => KeyPhase::Press,
                    1 => KeyPhase::Repeat,
                    2 => KeyPhase::Release,
                    _ => return Err(invalid()),
                };
                Self::key(Key { usage, logical, location, modifiers, phase }, text, legacy)
            },
            Frame::Text { text, legacy } => Self::text(text, legacy),
            Frame::Layout { text, legacy } => {
                Self { kind: Gesture::Text(TextSource::Layout, text), legacy }
            },
            Frame::Paste { text, legacy } => Self::paste(text, legacy),
            Frame::OversizedGesture => Self { kind: Gesture::Oversized, legacy: Vec::new() },
            _ => return Err(invalid()),
        };
        // A maximum-size paste can carry the extra bytes of a bracketed-paste wrapper.
        if gesture.bytes() > MAX_PASTE + 12 {
            return Err(invalid());
        }
        Ok(gesture)
    }

    fn into_events(self, held: &mut [bool; 0xe8]) -> Option<Vec<Event>> {
        match self.kind {
            Gesture::Key(key, commit) => {
                let mut events = Vec::with_capacity(2);
                if key.usage != 0 {
                    let index = usize::from(key.usage);
                    let current = *held.get(index)?;
                    let allowed = match key.phase {
                        KeyPhase::Press => !current,
                        KeyPhase::Repeat | KeyPhase::Release => current,
                    };
                    if !allowed {
                        return Some(events);
                    }
                    if key.phase == KeyPhase::Press
                        && held.iter().filter(|value| **value).count() >= MAX_HELD
                    {
                        return None;
                    }
                    held[index] = key.phase != KeyPhase::Release;
                }
                events.push(Event::Key(key));
                if let Some(text) = commit {
                    if text.len() > MAX_TEXT {
                        return None;
                    }
                    if !text.is_empty() {
                        events.push(Event::Text { source: TextSource::Layout, text });
                    }
                }
                Some(events)
            },
            Gesture::Text(source, text) if text.len() <= MAX_TEXT => {
                Some(if text.is_empty() { vec![] } else { vec![Event::Text { source, text }] })
            },
            Gesture::Paste(text) if text.len() <= MAX_PASTE => {
                if text.is_empty() {
                    return Some(vec![]);
                }
                let mut events = vec![Event::PasteBegin(text.len() as u64)];
                let mut remaining = text.as_str();
                while !remaining.is_empty() {
                    let end = remaining.floor_char_boundary(remaining.len().min(MAX_TEXT));
                    let (chunk, rest) = remaining.split_at(end);
                    events.push(Event::PasteChunk(chunk.to_owned()));
                    remaining = rest;
                }
                events.push(Event::PasteEnd);
                Some(events)
            },
            Gesture::Text(..) | Gesture::Paste(_) => None,
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Gesture::Oversized => None,
        }
    }
}

impl std::fmt::Debug for TerminalGesture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalGesture").finish_non_exhaustive()
    }
}

/// An authenticated terminal input command scoped to one transport.
#[derive(Debug)]
pub struct TerminalCommand {
    lane: Arc<Transport>,
    record: Option<Record>,
    reply: Option<SyncSender<()>>,
}

impl TerminalCommand {
    pub(crate) const fn record(
        lane: Arc<Transport>,
        record: Record,
        reply: SyncSender<()>,
    ) -> Self {
        Self { lane, record: Some(record), reply: Some(reply) }
    }

    pub(crate) const fn lost(lane: Arc<Transport>) -> Self {
        Self { lane, record: None, reply: None }
    }
}

struct Pending {
    lane: Arc<Transport>,
    binding: Binding,
    focus_epoch: u64,
    deadline: Instant,
    gestures: VecDeque<TerminalGesture>,
    bytes: usize,
}

impl Pending {
    fn end(self, reason: EndReason, fallback: bool, writes: &mut VecDeque<PendingInput>) {
        if !self.lane.send(&Record {
            grant: Grant { binding: self.binding, generation: GrantGeneration::ZERO },
            operation: Operation::End(reason),
        }) {
            self.lane.stop();
        }
        if fallback {
            self.fallback(writes);
        }
    }

    fn fallback(self, writes: &mut VecDeque<PendingInput>) {
        for gesture in self.gestures {
            write_legacy(writes, gesture.into_legacy());
        }
    }
}

struct Active {
    lane: Arc<Transport>,
    scope: Lane,
    grant: Grant,
    focus_epoch: u64,
    window: ReceiptWindow,
    sequence: u64,
    renew: Instant,
    ending: Option<Instant>,
    held: [bool; 0xe8],
}

impl Active {
    fn send(&self, operation: Operation) -> bool {
        self.lane.send(&Record { grant: self.grant, operation })
    }

    fn end(&mut self, reason: EndReason, now: Instant) -> bool {
        if self.ending.is_some() {
            return true;
        }
        if self.window.begin_end(reason).is_ok_and(|record| self.lane.send(&record)) {
            self.ending = Some(now + REVOCATION_TIMEOUT);
            true
        } else {
            self.lane.stop();
            false
        }
    }

    fn dispatch(&mut self, gesture: TerminalGesture, pty: &impl EventedPty, now: Instant) -> bool {
        let Some(events) = gesture.into_events(&mut self.held) else {
            return self.end(EndReason::InvalidInput, now);
        };
        let clock = crate::vivid::clock::now();
        if events.len() as u64 > self.window.available(clock) {
            return self.end(EndReason::InvalidInput, now);
        }
        for event in events {
            if !valid_active(self, pty) {
                return self.end(EndReason::Ownership, now);
            }
            let Some(sequence) = self.sequence.checked_add(1) else {
                return self.end(EndReason::InvalidInput, now);
            };
            let record =
                Record { grant: self.grant, operation: Operation::Input { sequence, event } };
            if self.window.attempt(&record, clock).is_err() {
                return self.end(EndReason::InvalidInput, now);
            }
            if !self.lane.send(&record) {
                self.lane.stop();
                return false;
            }
            self.sequence = sequence;
        }
        true
    }
}

enum Phase {
    Pending(Pending),
    Active(Box<Active>),
}

#[derive(Default)]
pub(super) struct Arbiter {
    phase: Option<Phase>,
    generation: GrantGeneration,
}

impl Arbiter {
    pub(super) const fn busy(&self) -> bool {
        self.phase.is_some()
    }

    pub(super) fn poll_delay(&self) -> Option<Duration> {
        self.busy().then_some(OBSERVATION_PERIOD)
    }

    pub(super) fn stop(&mut self) {
        match self.phase.take() {
            Some(Phase::Pending(pending)) => pending.lane.stop(),
            Some(Phase::Active(active)) => active.lane.stop(),
            None => {},
        }
    }

    pub(super) fn command(
        &mut self,
        command: TerminalCommand,
        pty: &impl EventedPty,
        writes: &mut VecDeque<PendingInput>,
    ) {
        let TerminalCommand { lane, record, reply } = command;
        if let Some(record) = record {
            self.apply(lane, record, pty, writes);
        } else if self.owns(&lane)
            && let Some(Phase::Pending(pending)) = self.phase.take()
            && same_target(&lane, pending.binding, pending.focus_epoch, pty)
        {
            pending.fallback(writes);
        }
        if let Some(reply) = reply {
            let _ = reply.try_send(());
        }
    }

    fn owns(&self, lane: &Arc<Transport>) -> bool {
        self.phase.as_ref().is_some_and(|phase| match phase {
            Phase::Pending(pending) => Arc::ptr_eq(&pending.lane, lane),
            Phase::Active(active) => Arc::ptr_eq(&active.lane, lane),
        })
    }

    fn apply(
        &mut self,
        lane: Arc<Transport>,
        record: Record,
        pty: &impl EventedPty,
        writes: &mut VecDeque<PendingInput>,
    ) {
        let binding = record.grant.binding;
        if record.operation == Operation::Bind {
            if !lane.accept_epoch(binding.epoch.get()) {
                lane.stop();
                return;
            }
            let focus_epoch = lane
                .focus_epoch()
                .filter(|epoch| !self.busy() && eligible(&lane, binding, *epoch, pty));
            let Some(focus_epoch) = focus_epoch else {
                if !lane.send(&Record {
                    grant: record.grant,
                    operation: Operation::End(EndReason::Ownership),
                }) {
                    lane.stop();
                }
                return;
            };
            self.phase = Some(Phase::Pending(Pending {
                lane,
                binding,
                focus_epoch,
                deadline: Instant::now() + CUTOVER_TIMEOUT,
                gestures: VecDeque::new(),
                bytes: 0,
            }));
            return;
        }
        if !self.owns(&lane) {
            return;
        }
        match self.phase.as_mut() {
            Some(Phase::Pending(pending))
                if pending.binding == binding
                    && record.grant.generation == GrantGeneration::ZERO
                    && matches!(record.operation, Operation::End(_)) =>
            {
                let fallback = eligible(&lane, binding, pending.focus_epoch, pty);
                if let Some(Phase::Pending(pending)) = self.phase.take()
                    && fallback
                {
                    pending.fallback(writes);
                }
            },
            Some(Phase::Active(active)) => match record.operation {
                Operation::Ack(_) if record.grant == active.grant => {
                    if active.window.acknowledge(active.scope, &record).is_ok() {
                        return;
                    }
                    if !active.end(EndReason::InvalidInput, Instant::now()) {
                        self.phase = None;
                    }
                },
                Operation::End(_) if active.window.confirm_end(active.scope, &record).is_ok() => {
                    self.phase = None;
                },
                _ => {},
            },
            _ => {},
        }
    }

    pub(super) fn gesture(
        &mut self,
        gesture: TerminalGesture,
        pty: &impl EventedPty,
        writes: &mut VecDeque<PendingInput>,
    ) {
        self.phase = match self.phase.take() {
            None => {
                write_legacy(writes, gesture.into_legacy());
                None
            },
            Some(Phase::Pending(mut pending)) => {
                if !pending.lane.live() {
                    if same_target(&pending.lane, pending.binding, pending.focus_epoch, pty) {
                        pending.fallback(writes);
                        write_legacy(writes, gesture.into_legacy());
                    }
                    return;
                }
                if !eligible(&pending.lane, pending.binding, pending.focus_epoch, pty) {
                    pending.end(EndReason::Ownership, false, writes);
                    return;
                }
                let bytes = pending.bytes.saturating_add(gesture.bytes());
                if pending.gestures.len() >= MAX_GESTURES || bytes > MAX_PASTE {
                    pending.end(EndReason::Cutover, true, writes);
                    None
                } else {
                    pending.gestures.push_back(gesture);
                    pending.bytes = bytes;
                    Some(Phase::Pending(pending))
                }
            },
            Some(Phase::Active(mut active)) => {
                let now = Instant::now();
                if !active.lane.live() {
                    if same_target(&active.lane, active.grant.binding, active.focus_epoch, pty) {
                        write_legacy(writes, gesture.into_legacy());
                    }
                    None
                } else if !valid_active(&active, pty) {
                    active.end(EndReason::Ownership, now).then_some(Phase::Active(active))
                } else if active.ending.is_some() || active.dispatch(gesture, pty, now) {
                    Some(Phase::Active(active))
                } else {
                    None
                }
            },
        };
    }

    pub(super) fn tick(
        &mut self,
        pty: &impl EventedPty,
        host_pending: bool,
        writes: &mut VecDeque<PendingInput>,
    ) {
        self.phase = match self.phase.take() {
            Some(Phase::Pending(pending)) => self.try_activate(pending, pty, host_pending, writes),
            Some(Phase::Active(mut active)) => {
                let now = Instant::now();
                let keep = if !active.lane.live() {
                    false
                } else if let Some(deadline) = active.ending {
                    if now >= deadline {
                        active.lane.stop();
                        false
                    } else {
                        true
                    }
                } else if !valid_active(&active, pty) {
                    active.end(EndReason::Ownership, now)
                } else if now >= active.renew {
                    active.renew = now + RENEW_PERIOD;
                    if active.send(Operation::Renew) {
                        true
                    } else {
                        active.lane.stop();
                        false
                    }
                } else {
                    true
                };
                keep.then_some(Phase::Active(active))
            },
            None => None,
        };
    }

    fn try_activate(
        &mut self,
        pending: Pending,
        pty: &impl EventedPty,
        host_pending: bool,
        writes: &mut VecDeque<PendingInput>,
    ) -> Option<Phase> {
        if !pending.lane.live() {
            if same_target(&pending.lane, pending.binding, pending.focus_epoch, pty) {
                pending.fallback(writes);
            }
            return None;
        }
        if !eligible(&pending.lane, pending.binding, pending.focus_epoch, pty) {
            pending.end(EndReason::Ownership, false, writes);
            return None;
        }
        let now = Instant::now();
        if now >= pending.deadline {
            pending.end(EndReason::Cutover, true, writes);
            return None;
        }
        match pty.observe_input_drain(pending.lane.peer, host_pending) {
            Ok(InputDrainStatus::Pending) => return Some(Phase::Pending(pending)),
            Ok(InputDrainStatus::Empty) => {},
            Err(_) => {
                let fallback = eligible(&pending.lane, pending.binding, pending.focus_epoch, pty);
                pending.end(EndReason::Cutover, fallback, writes);
                return None;
            },
        }
        let Some(generation) = self.generation.advance().ok() else {
            pending.end(EndReason::InvalidInput, true, writes);
            return None;
        };
        let grant = Grant { binding: pending.binding, generation };
        let Ok(scope) = pending.lane.scope(pending.binding) else {
            pending.end(EndReason::Ownership, false, writes);
            return None;
        };
        let Ok(window) =
            ReceiptWindow::new(scope, grant, crate::vivid::clock::now(), MAX_EVENT_RATE)
        else {
            pending.end(EndReason::Ownership, true, writes);
            return None;
        };
        let Ok(activation) = HostRoute::HostOwnedUnix.activate(grant, Drain::Empty) else {
            pending.end(EndReason::Cutover, true, writes);
            return None;
        };
        if !eligible(&pending.lane, pending.binding, pending.focus_epoch, pty) {
            pending.end(EndReason::Ownership, false, writes);
            return None;
        }
        if !pending.lane.send(&activation) {
            // No gesture has been offered. Its original bytes can still go to the same owner.
            let fallback = same_target(&pending.lane, pending.binding, pending.focus_epoch, pty);
            pending.end(EndReason::LaneLost, fallback, writes);
            return None;
        }

        self.generation = generation;
        let mut active = Box::new(Active {
            lane: pending.lane,
            scope,
            grant,
            focus_epoch: pending.focus_epoch,
            window,
            sequence: 0,
            renew: now + RENEW_PERIOD,
            ending: None,
            held: [false; 0xe8],
        });
        for gesture in pending.gestures {
            if !valid_active(&active, pty) {
                return active.end(EndReason::Ownership, now).then_some(Phase::Active(active));
            }
            if !active.dispatch(gesture, pty, now) {
                return None;
            }
            if active.ending.is_some() {
                break;
            }
        }
        Some(Phase::Active(active))
    }
}

fn eligible(lane: &Transport, binding: Binding, focus_epoch: u64, pty: &impl EventedPty) -> bool {
    lane.live() && same_target(lane, binding, focus_epoch, pty)
}

fn same_target(
    lane: &Transport,
    binding: Binding,
    focus_epoch: u64,
    pty: &impl EventedPty,
) -> bool {
    lane.target_current(binding, focus_epoch) && pty.check_input_peer(lane.peer).is_ok()
}

fn valid_active(active: &Active, pty: &impl EventedPty) -> bool {
    active.lane.live()
        && active.lane.target_current(active.grant.binding, active.focus_epoch)
        && pty.observe_input_drain(active.lane.peer, false).is_ok()
}

fn write_legacy(writes: &mut VecDeque<PendingInput>, bytes: Vec<u8>) {
    if !bytes.is_empty() {
        writes.push_back(PendingInput { bytes: Cow::Owned(bytes), completion: None });
    }
}
