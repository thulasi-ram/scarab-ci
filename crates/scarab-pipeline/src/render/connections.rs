//! Deciding, at Run creation, each plugin gate connection written as
//! `${{ inputs.<name> }}` (ADR 0097 §9).

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::{bind, Mode};
use crate::step::{is_connection_name, ConnectionChoice};

/// Decide each plugin gate's connection written as exactly
/// `${{ inputs.<name> }}` ([`ConnectionChoice::Input`]): the input's value in
/// the gate's caller scope, the scope of the invoke Step that wrote
/// `connections:` (a library's inputs, or the Run's launch parameters
/// `params`), bound as [`decide_registry_auth`](super::decide_registry_auth)
/// binds it. A value that is a connection name becomes
/// [`ConnectionChoice::Name`], which the Run stores. Any other choice is left
/// as written, and Run creation refuses it: a value not known when the Run is
/// created (a template that reads `event`, `outputs`, `secrets` or `env`, a
/// launch parameter with no value), or a value that is not a connection name.
/// Unlike `registry_auth` there is no value to fall back on. Returns whether
/// any choice was decided.
pub fn decide_plugin_connections(
    ir: &mut crate::PipelineIr,
    params: &BTreeMap<String, Value>,
) -> bool {
    let mut decided = false;
    for step in &mut ir.steps {
        let Some(gate) = step.plugin_gate.as_mut() else {
            continue;
        };
        if !gate.connections.values().any(|c| c.input_name().is_some()) {
            continue;
        }
        // The gate node's own scope binds the plugin's `with:`; what
        // `connections:` reads is in the scope of the invoke Step that wrote
        // it, the node's caller.
        let Some(caller) = step.scope.as_ref().and_then(|s| s.caller.as_deref()) else {
            continue;
        };
        let Ok(bound) = bind(
            Some(caller),
            &BTreeMap::new(),
            params,
            &Map::new(),
            None,
            Mode::Decide,
        ) else {
            continue;
        };
        for choice in gate.connections.values_mut() {
            let Some(name) = choice.input_name() else {
                continue;
            };
            // A value that is not a name would read back as something else
            // when the Run's Pipeline is stored and read again.
            if let Some(value) = bound
                .inputs
                .get(&name)
                .and_then(Value::as_str)
                .filter(|v| is_connection_name(v))
            {
                *choice = ConnectionChoice::Name(value.to_string());
                decided = true;
            }
        }
    }
    decided
}
