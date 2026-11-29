//! Sequence-guarded application input. One bounded, replayable receipt belongs to each terminal.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt;
use std::time::{Duration, Instant};

use super::{IpcError, IpcRequest, Processor, WindowId};
use crate::polling::ipc::IpcConnection;

const MAX_ACTIONS: usize = 32;
const MAX_BYTES: usize = 64 * 1024;
const MAX_LITERAL: usize = 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Act {
    window_id: u64,
    incarnation: String,
    idempotency_key: u64,
    expected_screen: Option<u64>,
    expected_frame: Option<u64>,
    actions: Vec<Input>,
    wait: Observation,
    timeout: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Typing(String),
    Paste(String),
    Key {
        key: String,
        #[serde(default)]
        mods: Vec<String>,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Observation {
    Written,
    ScreenChange,
    Frame,
    Text(String),
}

struct Pending {
    connection: IpcConnection,
    request_id: u64,
    token: u64,
    written_bytes: usize,
    acknowledged: bool,
    source: Option<String>,
    deadline: Instant,
    last_text_screen: u64,
    before_screen: u64,
    before_frame: u64,
    wait: Observation,
}

enum Outcome {
    Pending(Pending),
    Done(Result<Value, IpcError>),
}

struct Receipt {
    key: u64,
    fingerprint: [u8; 32],
    outcome: Outcome,
}

pub(crate) struct ActState {
    pub(super) incarnation: Option<String>,
    last: Option<Receipt>,
    pub(super) grants: super::control::Grants,
    pub(super) regions: super::semantic_regions::Regions,
}

// Input, observed text, and request fingerprints must never enter a diagnostic.
impl fmt::Debug for ActState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActState").field("last_key", &self.last_key()).finish_non_exhaustive()
    }
}

impl Default for ActState {
    fn default() -> Self {
        let mut bytes = [0; 16];
        let incarnation = getrandom::fill(&mut bytes)
            .ok()
            .map(|()| format!("{:032x}", u128::from_be_bytes(bytes)));
        Self { incarnation, last: None, regions: Default::default(), grants: Default::default() }
    }
}

impl ActState {
    pub(crate) fn incarnation(&self) -> Option<&str> {
        self.incarnation.as_deref()
    }

    pub(crate) fn last_key(&self) -> u64 {
        self.last.as_ref().map_or(0, |r| r.key)
    }

    fn pending(&self) -> Option<&Pending> {
        match &self.last.as_ref()?.outcome {
            Outcome::Pending(pending) => Some(pending),
            Outcome::Done(_) => None,
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending().map(|p| p.deadline)
    }

    pub(super) fn acknowledge(&mut self, token: u64) {
        if let Some(Receipt { outcome: Outcome::Pending(p), .. }) = &mut self.last
            && p.token == token
        {
            p.acknowledged = true;
        }
    }

    #[cfg(any(target_os = "macos", windows))]
    pub(super) fn refuse_input(&mut self, token: u64) {
        if self.pending().is_some_and(|pending| pending.token == token) {
            self.finish(Err(IpcError::new(
                "input_claimed",
                "terminal input has an active claimant",
            )));
        }
    }

    fn finish(&mut self, result: Result<Value, IpcError>) {
        let Some(Receipt { outcome, .. }) = &mut self.last else { return };
        if let Outcome::Pending(p) = outcome {
            match &result {
                Ok(value) => p.connection.reply(p.request_id, value.clone()),
                Err(error) => p.connection.error(p.request_id, error.clone()),
            }
            *outcome = Outcome::Done(result);
        }
    }

    pub(super) fn revoke_control_wait(&mut self, id: u64) {
        if self.pending().is_some_and(|pending| {
            pending.connection.bound_control().flatten().is_some_and(|binding| binding.id == id)
        }) {
            self.finish(Err(IpcError::new(
                "control_denied",
                "control grant revoked after input was queued",
            )));
        }
    }

    pub(crate) fn invalidate(&mut self, error: IpcError) {
        self.finish(Err(error));
        *self = Self::default();
    }
}

impl Processor {
    pub(super) fn guarded_act(&mut self, request: &IpcRequest) -> Result<(), IpcError> {
        if request.params["actions"].as_array().is_some_and(|actions| actions.len() > MAX_ACTIONS) {
            return Err(IpcError::new(
                "limit_exceeded",
                "guarded input accepts at most 32 actions",
            ));
        }
        let params: Act = serde_json::from_value(request.params.clone())
            .map_err(|_| IpcError::new("invalid_params", "invalid guarded action schema"))?;
        if params.idempotency_key == 0
            || params.actions.is_empty()
            || (params.expected_screen.is_none() && params.expected_frame.is_none())
            || !(1..=super::MAX_IPC_WAIT_TIMEOUT_MS).contains(&params.timeout)
            || matches!(&params.wait, Observation::Text(s) if s.is_empty() || s.len() > MAX_LITERAL)
        {
            return Err(IpcError::new(
                "invalid_params",
                "invalid guarded action precondition, batch, wait or timeout",
            ));
        }
        let target = self.resolve_ipc_target(Some(params.window_id))?;
        let window = &self.windows[&target];
        let state = &window.automation.act;
        if state.incarnation() != Some(params.incarnation.as_str()) {
            return Err(IpcError::new(
                "stale_target",
                "this terminal incarnation is no longer current",
            ));
        }
        let serialized = serde_json::to_vec(&params)
            .map_err(|_| IpcError::new("invalid_params", "invalid action encoding"))?;
        let fingerprint: [u8; 32] = Sha256::digest(&serialized).into();
        if let Some(last) = &state.last {
            if last.key == params.idempotency_key {
                if last.fingerprint != fingerprint {
                    return Err(IpcError::new(
                        "idempotency_conflict",
                        "key already used with different parameters",
                    ));
                }
                match &last.outcome {
                    Outcome::Done(Ok(result)) => {
                        request.connection.reply(request.id, result.clone())
                    },
                    Outcome::Done(Err(error)) => return Err(error.clone()),
                    Outcome::Pending(_) => {
                        return Err(IpcError::new(
                            "action_pending",
                            "the original guarded action is still in progress",
                        ));
                    },
                }
                return Ok(());
            }
            if params.idempotency_key < last.key {
                return Err(IpcError::new(
                    "stale_action",
                    "an action with a newer key was already accepted",
                ));
            }
            if state.pending().is_some() {
                return Err(IpcError::new(
                    "busy",
                    "a guarded action is already pending on this terminal",
                ));
            }
        }
        if state.last_key().checked_add(1) != Some(params.idempotency_key) {
            return Err(IpcError::new(
                "invalid_params",
                "expected the next consecutive action key",
            ));
        }
        let before_screen = window.automation.screen_sequence;
        let before_frame = window.automation.frame_sequence;
        if params.expected_screen.is_some_and(|s| s != before_screen)
            || params.expected_frame.is_some_and(|f| f != before_frame)
        {
            return Err(IpcError::new("stale_state", "observed terminal sequence changed")
                .with_data(
                    json!({"screen_sequence": before_screen, "frame_sequence": before_frame}),
                ));
        }
        if window.client_health() != crate::ClientHealth::Healthy
            || window.automation.exit_status.is_some()
        {
            return Err(IpcError::new(
                "invalid_state",
                "terminal client is not running and healthy",
            ));
        }
        let mut bytes = Vec::new();
        let mode = window.terminal_mode();
        for action in params.actions {
            let encoded = match action {
                Input::Typing(text) => text.into_bytes(),
                Input::Paste(text) => {
                    if text.len() > MAX_BYTES {
                        return Err(input_limit());
                    }
                    window.application_paste(&text)
                },
                Input::Key { key, mods } => {
                    if key.len() > 64 || mods.len() > 4 {
                        return Err(input_limit());
                    }
                    crate::input::keyboard::encode_ipc_key_event(&key, &mods, mode, false).map_err(
                        |_| IpcError::new("invalid_params", "invalid guarded key or modifiers"),
                    )?
                },
            };
            if encoded.len() > MAX_BYTES - bytes.len() {
                return Err(input_limit());
            }
            bytes.extend(encoded);
        }
        if bytes.is_empty() {
            return Err(IpcError::new("invalid_params", "empty guarded input"));
        }
        let written_bytes = bytes.len();
        let token = self.automation.next_write_token();
        window
            .write_to_pty_with_completion(bytes, token)
            .map_err(|_| IpcError::new("pty_closed", "could not enqueue guarded input"))?;
        let pending = Pending {
            connection: request.connection.clone(),
            request_id: request.id,
            token,
            written_bytes,
            acknowledged: false,
            source: self.control_source(request),
            deadline: Instant::now() + Duration::from_millis(params.timeout),
            last_text_screen: before_screen,
            before_screen,
            before_frame,
            wait: params.wait,
        };
        self.windows.get_mut(&target).unwrap().automation.act.last = Some(Receipt {
            key: params.idempotency_key,
            fingerprint,
            outcome: Outcome::Pending(pending),
        });
        self.schedule_automation_timer(target);
        Ok(())
    }

    pub(super) fn evaluate_guarded_act(&mut self, target: WindowId) {
        let Some(window) = self.windows.get_mut(&target) else { return };
        let Some(p) = window.automation.act.pending() else { return };
        let screen = window.automation.screen_sequence;
        let frame = window.automation.frame_sequence;
        let result = if p.deadline <= Instant::now() {
            Err(IpcError::new("timeout", "guarded input was queued; observation timed out")
                .with_data(json!({"input_sequence":p.token, "pty_write_completed":p.acknowledged})))
        } else if window.automation.exit_status.is_some() {
            Err(IpcError::new("pty_closed", "terminal exited during guarded action"))
        } else if p.acknowledged
            && match &p.wait {
                Observation::Written => true,
                Observation::ScreenChange => screen > p.before_screen,
                Observation::Frame => frame > p.before_frame,
                Observation::Text(needle) => {
                    screen > p.last_text_screen && window.text(None).contains(needle)
                },
            }
        {
            Ok(
                json!({"window_id":window.ipc_window_id(), "incarnation":window.automation.act.incarnation(),
                "idempotency_key":window.automation.act.last_key(), "input_sequence":p.token,
                "source":p.source, "written_bytes":p.written_bytes, "pty_write_completed":true, "screen_sequence":screen,
                "frame_sequence":frame, "observation_satisfied":true}),
            )
        } else {
            if p.acknowledged
                && matches!(p.wait, Observation::Text(_))
                && let Some(Receipt { outcome: Outcome::Pending(pending), .. }) =
                    &mut window.automation.act.last
            {
                pending.last_text_screen = screen;
            }
            return;
        };
        window.automation.act.finish(result);
    }
}

fn input_limit() -> IpcError {
    IpcError::new("limit_exceeded", "guarded input exceeds its per-batch limit")
}
