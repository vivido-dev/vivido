//! Revocable, per-incarnation grants for voluntarily delegated IPC connections.
//! The owner socket retains its existing same-user administrative authority.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{IpcError, IpcRequest, Processor};

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Observe,
    Input,
    Lifecycle,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantSpec {
    window_id: u64,
    incarnation: String,
    source: String,
    scopes: Vec<Scope>,
    ttl_ms: u64,
    #[serde(default)]
    sensitive: bool,
    verifier: [u8; 32],
}

struct Grant {
    source: String,
    scopes: Vec<Scope>,
    expires: Arc<Instant>,
    sensitive: bool,
    verifier: [u8; 32],
}

#[derive(Default)]
pub(super) struct Grants {
    next_id: u64,
    active: BTreeMap<u64, Grant>,
}

/// A connection holds only public IDs. Every request rechecks the live grant.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    window_id: u64,
    incarnation: String,
    pub(super) id: u64,
    #[serde(skip)]
    expires: Weak<Instant>,
}

impl Binding {
    /// A renderer worker can recheck the grant after encoding without borrowing the event loop.
    pub(crate) fn active(&self) -> bool {
        self.expires.upgrade().is_some_and(|expires| *expires > Instant::now())
    }

    pub(super) fn public(&self) -> Value {
        json!({"id":self.id,"window_id":self.window_id,"incarnation":self.incarnation})
    }
}

fn denied() -> IpcError {
    IpcError::new("control_denied", "invalid, expired, revoked or insufficient control grant")
}

impl Processor {
    pub(super) fn grant_control(&mut self, request: &IpcRequest) -> Result<Value, IpcError> {
        let spec: GrantSpec = serde_json::from_value(request.params.clone())
            .map_err(|_| IpcError::new("invalid_params", "invalid control grant"))?;
        if !(1..=3_600_000).contains(&spec.ttl_ms)
            || spec.scopes.is_empty()
            || spec.scopes.len() > 3
            || spec.source.is_empty()
            || spec.source.len() > 64
            || !spec.source.bytes().all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
        {
            return Err(IpcError::new("invalid_params", "invalid grant scope, source or duration"));
        }
        let target = self.resolve_ipc_target(Some(spec.window_id))?;
        let state = &mut self.windows.get_mut(&target).unwrap().automation.act;
        if state.incarnation() != Some(spec.incarnation.as_str()) {
            return Err(IpcError::new("stale_target", "terminal incarnation changed"));
        }
        let grants = &mut state.grants;
        let now = Instant::now();
        grants.active.retain(|_, grant| *grant.expires > now);
        if grants.active.len() >= 16 {
            return Err(IpcError::new("limit_exceeded", "terminal has 16 live control grants"));
        }
        let id = grants.next_id.checked_add(1).ok_or_else(denied)?;
        grants.next_id = id;
        let receipt = json!({"id":id,"window_id":spec.window_id,"incarnation":spec.incarnation,
            "source":spec.source,"scopes":spec.scopes,"ttl_ms":spec.ttl_ms,"sensitive":spec.sensitive});
        grants.active.insert(
            id,
            Grant {
                source: spec.source,
                scopes: spec.scopes,
                expires: Arc::new(now + Duration::from_millis(spec.ttl_ms)),
                sensitive: spec.sensitive,
                verifier: spec.verifier,
            },
        );
        Ok(receipt)
    }

    pub(super) fn revoke_control(&mut self, request: &IpcRequest) -> Result<Value, IpcError> {
        let binding: Binding = serde_json::from_value(request.params.clone())
            .map_err(|_| IpcError::new("invalid_params", "invalid control revocation"))?;
        let target = self.resolve_ipc_target(Some(binding.window_id))?;
        let state = &mut self.windows.get_mut(&target).unwrap().automation.act;
        if state.incarnation() != Some(binding.incarnation.as_str()) {
            return Err(IpcError::new("stale_target", "terminal incarnation changed"));
        }
        state.grants.active.remove(&binding.id).ok_or_else(denied)?;
        state.revoke_control_wait(binding.id);
        Ok(binding.public())
    }

    fn live_grant(&self, binding: &Binding) -> Result<&Grant, IpcError> {
        let target = self.resolve_ipc_target(Some(binding.window_id)).map_err(|_| denied())?;
        let state = &self.windows[&target].automation.act;
        if state.incarnation() != Some(binding.incarnation.as_str()) {
            return Err(denied());
        }
        state
            .grants
            .active
            .get(&binding.id)
            .filter(|grant| *grant.expires > Instant::now())
            .ok_or_else(denied)
    }

    pub(super) fn bind_control(&self, credential: &Value) -> Result<Binding, IpcError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Credential {
            window_id: u64,
            incarnation: String,
            id: u64,
            secret: [u8; 32],
        }
        let credential: Credential =
            serde_json::from_value(credential.clone()).map_err(|_| denied())?;
        let secret = Zeroizing::new(credential.secret);
        let mut binding = Binding {
            window_id: credential.window_id,
            incarnation: credential.incarnation,
            id: credential.id,
            expires: Weak::new(),
        };
        let grant = self.live_grant(&binding)?;
        if !vivid_protocol::auth::verify_proof(
            &grant.verifier,
            &Sha256::digest(secret.as_ref() as &[u8]),
        ) {
            return Err(denied());
        }
        binding.expires = Arc::downgrade(&grant.expires);
        Ok(binding)
    }

    pub(super) fn control_source(&self, request: &IpcRequest) -> Option<String> {
        let binding = request.connection.bound_control()??;
        Some(self.live_grant(binding).ok()?.source.clone())
    }

    /// Admit only built-in methods whose entire target is known. Host rebinding, global
    /// methods, subscriptions, UI key bindings, and subsequent delegation require the owner.
    pub(super) fn check_control(&self, request: &IpcRequest) -> Result<(), IpcError> {
        let Some(binding) = request.connection.bound_control() else {
            return Ok(());
        };
        let binding = binding.ok_or_else(denied)?;
        let grant = self.live_grant(binding)?;
        if self.host_methods.contains(&request.method) {
            return Err(denied());
        }
        let (scope, pointer) = match request.method.as_str() {
            "control_status" => (Scope::Observe, "/window_id"),
            "semantic_regions" | "get_text" | "screenshot" if !grant.sensitive => {
                (Scope::Observe, "/window_id")
            },
            "get_grid" | "transcript" if !grant.sensitive => (Scope::Observe, "/target/window_id"),
            "act" if !grant.sensitive => {
                let wait = &request.params["wait"];
                if wait != "written" && !grant.scopes.contains(&Scope::Observe) {
                    return Err(denied());
                }
                if !request.params["timeout"].as_u64().is_some_and(|ms| {
                    Duration::from_millis(ms)
                        <= grant.expires.saturating_duration_since(Instant::now())
                }) {
                    return Err(denied());
                }
                (Scope::Input, "/window_id")
            },
            "reset_terminal" | "restart_terminal" | "close_window" => {
                (Scope::Lifecycle, "/window_id")
            },
            _ => return Err(denied()),
        };
        if !grant.scopes.contains(&scope)
            || request.params.pointer(pointer).and_then(Value::as_u64) != Some(binding.window_id)
        {
            return Err(denied());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_capture_checks_the_live_grant_at_delivery() {
        let expires = Arc::new(Instant::now() + Duration::from_secs(60));
        let (connection, _) = crate::polling::ipc::test_connection();
        assert!(connection.may_deliver_capture());
        connection.bind_control(Some(Binding {
            window_id: 1,
            incarnation: String::from("first"),
            id: 1,
            expires: Arc::downgrade(&expires),
        }));
        assert!(connection.may_deliver_capture());
        drop(expires);
        assert!(!connection.may_deliver_capture());
        let expired = Arc::new(Instant::now());
        let (connection, _) = crate::polling::ipc::test_connection();
        connection.bind_control(Some(Binding {
            window_id: 1,
            incarnation: String::from("first"),
            id: 2,
            expires: Arc::downgrade(&expired),
        }));
        assert!(!connection.may_deliver_capture());
    }
}
