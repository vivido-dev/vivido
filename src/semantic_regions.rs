//! Application-published cell semantics attached to one terminal incarnation and screen sequence.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{IpcError, IpcRequest, Processor};
use crate::terminal::grid::Dimensions;
use crate::window_context::WindowContext;

#[derive(Default)]
pub(super) struct Regions {
    sequence: Option<u64>,
    nodes: Vec<Region>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publication {
    window_id: u64,
    incarnation: String,
    expected_screen: u64,
    regions: Vec<Region>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Region {
    id: String,
    role: String,
    label: String,
    bounds: Bounds,
    #[serde(default)]
    state: Vec<String>,
    #[serde(default)]
    actions: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bounds {
    column: u16,
    row: u16,
    columns: u16,
    rows: u16,
}

fn identifier(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
}

impl Regions {
    pub(super) fn observe(&self, window: &WindowContext) -> Value {
        let screen = window.automation.screen_sequence;
        let current = self.sequence == Some(screen);
        let visible = if current { self.nodes.as_slice() } else { &[] };
        json!({"window_id":window.ipc_window_id(), "incarnation":window.automation.act.incarnation(),
            "screen_sequence":screen,"published":current,"regions":visible})
    }
}

impl Processor {
    pub(super) fn publish_regions(&mut self, request: &IpcRequest) -> Result<Value, IpcError> {
        if request.params["regions"].as_array().is_some_and(|regions| regions.len() > 128) {
            return Err(IpcError::new("limit_exceeded", "semantic region limit is 128"));
        }
        let params: Publication = serde_json::from_value(request.params.clone())
            .map_err(|_| IpcError::new("invalid_params", "invalid semantic region publication"))?;
        let target = self.resolve_ipc_target(Some(params.window_id))?;
        let window = self.windows.get_mut(&target).unwrap();
        if window.automation.act.incarnation() != Some(params.incarnation.as_str()) {
            return Err(IpcError::new("stale_target", "terminal incarnation changed"));
        }
        if window.automation.screen_sequence != params.expected_screen {
            return Err(IpcError::new("stale_state", "terminal screen changed"));
        }
        let size = window.display.size_info;
        let mut ids = HashSet::new();
        for region in &params.regions {
            let bounds = &region.bounds;
            if !identifier(&region.id)
                || !ids.insert(&region.id)
                || !identifier(&region.role)
                || region.label.len() > 256
                || region.label.chars().any(char::is_control)
                || bounds.columns == 0
                || bounds.rows == 0
                || usize::from(bounds.column) + usize::from(bounds.columns) > size.columns()
                || usize::from(bounds.row) + usize::from(bounds.rows) > size.screen_lines()
                || [&region.state, &region.actions]
                    .into_iter()
                    .any(|items| items.len() > 8 || items.iter().any(|item| !identifier(item)))
            {
                return Err(IpcError::new(
                    "invalid_params",
                    "invalid or duplicate region, bounds, label, state or action",
                ));
            }
        }
        let count = params.regions.len();
        window.automation.act.regions =
            Regions { sequence: Some(params.expected_screen), nodes: params.regions };
        Ok(
            json!({"window_id":params.window_id,"screen_sequence":params.expected_screen,"count":count}),
        )
    }
}
