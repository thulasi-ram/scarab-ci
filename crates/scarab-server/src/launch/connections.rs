//! Each plugin gate's chosen connections (ADR 0097 §3, §5, §9): decided from
//! the Run's launch parameters, then checked against what the installation's
//! slots hold, before any Policy is consulted.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use scarab_pipeline::{ConnectionChoice, GuardedOff, PipelineIr};
use scarab_plugin::{PluginInstallation, PluginStore, DEFAULT_CONNECTION};

/// Each plugin gate's chosen connection in every slot its installation's
/// manifest declares, by gate Step id, then by slot: the name the Step
/// named, or `default`. Every slot is a name read from the manifest, never
/// from the Pipeline.
pub(crate) type GateConnections = BTreeMap<String, BTreeMap<String, String>>;

// The run.create input's cap on a gate's slots is the manifest's cap.
const _: () =
    assert!(scarab_policy::run_create::MAX_CONNECTION_SLOTS == scarab_plugin::MAX_CONNECTION_SLOTS);

/// `ir` with each plugin gate connection written as `${{ inputs.<name> }}`
/// decided from the Run's launch parameters `params`
/// ([`scarab_pipeline::decide_plugin_connections`]); `ir` itself when no
/// gate takes one from an input. A choice that cannot be decided is left as
/// written, and [`gate_connections`] refuses it. Run creation and the policy
/// test both call it, after `registry_auth_ir`.
pub(crate) fn connections_ir<'a>(
    ir: Cow<'a, PipelineIr>,
    params: Option<&BTreeMap<String, serde_json::Value>>,
) -> Cow<'a, PipelineIr> {
    let reads_an_input = ir.steps.iter().any(|s| {
        s.plugin_gate
            .as_ref()
            .is_some_and(|g| g.connections.values().any(|c| c.input_name().is_some()))
    });
    if !reads_an_input {
        return ir;
    }
    let mut ir = ir.into_owned();
    scarab_pipeline::decide_plugin_connections(&mut ir, params.unwrap_or(&BTreeMap::new()));
    Cow::Owned(ir)
}

/// One installation as Run creation reads it: its manifest, and the names
/// each of its slots holds.
struct Installed {
    installation: PluginInstallation,
    bound: BTreeMap<String, BTreeSet<String>>,
}

/// The chosen connections of `ir`'s plugin gates in `org`, or the refusal
/// messages, each naming its Step:
///
/// - a slot the Step names holds that name;
/// - a slot the Step names none for holds `default`, or holds nothing (the
///   Run is created as before; the plugin's call is refused at the broker);
/// - a choice still written as `${{ inputs.<name> }}` was not decided
///   ([`connections_ir`]).
///
/// A guarded-off gate (ADR 0093) never opens a wait: its problems do not
/// refuse the Run, and it has no entry when it has any. A store failure is
/// an `Err`.
pub(crate) async fn gate_connections(
    plugins: Option<&dyn PluginStore>,
    org: &str,
    ir: &PipelineIr,
    guarded_off: &GuardedOff,
) -> Result<Result<GateConnections, Vec<String>>, String> {
    let gates: Vec<_> = ir
        .steps
        .iter()
        .filter_map(|s| s.plugin_gate.as_ref().map(|g| (s, g)))
        .collect();
    let mut chosen = GateConnections::new();
    let mut refusals = Vec::new();
    let Some(store) = plugins else {
        for (step, gate) in gates {
            if !gate.connections.is_empty() && !guarded_off.contains(&step.id) {
                refusals.push(format!(
                    "step `{}`: this server has no plugin store, so its plugin connections \
                     cannot be checked",
                    step.id
                ));
            }
        }
        return Ok(if refusals.is_empty() {
            Ok(chosen)
        } else {
            Err(refusals)
        });
    };
    let mut installed: BTreeMap<&str, Option<Installed>> = BTreeMap::new();
    for (step, gate) in gates {
        let name = gate.installation.as_str();
        if !installed.contains_key(name) {
            let read = read_installed(store, org, name).await?;
            installed.insert(name, read);
        }
        let decided = match installed.get(name).and_then(Option::as_ref) {
            Some(i) => choose(&step.id, i, &gate.connections),
            None => Err(vec![format!(
                "step `{}`: plugin `{name}` is not installed in org `{org}`",
                step.id
            )]),
        };
        match decided {
            Ok(map) => {
                chosen.insert(step.id.clone(), map);
            }
            Err(_) if guarded_off.contains(&step.id) => {}
            Err(messages) => refusals.extend(messages),
        }
    }
    Ok(if refusals.is_empty() {
        Ok(chosen)
    } else {
        Err(refusals)
    })
}

async fn read_installed(
    store: &dyn PluginStore,
    org: &str,
    name: &str,
) -> Result<Option<Installed>, String> {
    let Some(installation) = store
        .installation(org, name)
        .await
        .map_err(|e| format!("plugin store: {e}"))?
    else {
        return Ok(None);
    };
    let mut bound: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for c in store
        .connections(&installation.id)
        .await
        .map_err(|e| format!("plugin store: {e}"))?
    {
        bound.entry(c.slot).or_default().insert(c.name);
    }
    Ok(Some(Installed {
        installation,
        bound,
    }))
}

/// One gate's chosen connection in each slot of `installed`'s manifest, or
/// why it has none. The Step's slot names are compared with the manifest's
/// and used for nothing else.
fn choose(
    step: &str,
    installed: &Installed,
    named: &BTreeMap<String, ConnectionChoice>,
) -> Result<BTreeMap<String, String>, Vec<String>> {
    let installation = &installed.installation.name;
    let slots = &installed.installation.manifest.connections;
    let mut messages = Vec::new();
    for key in named.keys() {
        if !slots.iter().any(|s| &s.name == key) {
            messages.push(format!(
                "step `{step}`: plugin `{installation}` declares no connection slot `{key}`; it \
                 declares {}",
                listed(slots.iter().map(|s| s.name.as_str()))
            ));
        }
    }
    let mut chosen = BTreeMap::new();
    for slot in slots {
        let holds = installed.bound.get(&slot.name);
        let holds_name = |n: &str| holds.is_some_and(|h| h.contains(n));
        let names = || listed(holds.into_iter().flatten().map(String::as_str));
        let name = match named.get(&slot.name) {
            Some(c @ ConnectionChoice::Input(_)) => {
                let input = c.input_name().unwrap_or_default();
                messages.push(format!(
                    "step `{step}`: `connections.{}` reads `inputs.{input}`, which holds no \
                     connection name when the Run is created: the launch parameter it comes \
                     from needs a value, or a default, that is a connection name",
                    slot.name
                ));
                continue;
            }
            Some(ConnectionChoice::Name(n)) => {
                if scarab_plugin::validate_connection_name(n).is_err() || !holds_name(n) {
                    messages.push(format!(
                        "step `{step}`: plugin `{installation}` has no connection `{n}` in slot \
                         `{}`; the slot holds {}",
                        slot.name,
                        names()
                    ));
                    continue;
                }
                n.clone()
            }
            None if holds.is_none_or(BTreeSet::is_empty) || holds_name(DEFAULT_CONNECTION) => {
                DEFAULT_CONNECTION.to_string()
            }
            None => {
                messages.push(format!(
                    "step `{step}`: plugin `{installation}` has no connection `default` in slot \
                     `{}`, which the Step uses because it names none; the slot holds {}: name \
                     one in `connections:`, or bind `default`",
                    slot.name,
                    names()
                ));
                continue;
            }
        };
        chosen.insert(slot.name.clone(), name);
    }
    if messages.is_empty() {
        Ok(chosen)
    } else {
        Err(messages)
    }
}

/// "`a`, `b`", or "none".
fn listed<'a>(names: impl Iterator<Item = &'a str>) -> String {
    let names: Vec<String> = names.map(|n| format!("`{n}`")).collect();
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

/// Why plugin gate `gate` may not open a new wait: a connection it chose
/// is no longer bound in its slot. The choice is the one Run creation
/// stored, `default` in a slot it holds none for
/// ([`scarab_plugin::chosen_connections`]). A Rerun or a Retry reaches the
/// gate again with the same names, and a gate behind other Steps is reached
/// after an admin may have removed one; no plugin can answer such a wait,
/// so the scheduler fails the gate with this reason (git-bug 5a5a191). As
/// at Run creation ([`choose`]), `default` in a slot that holds nothing is
/// not refused: the plugin may not use that slot.
///
/// `Ok(None)` too for a gate whose installation is no longer installed: the
/// wait opens and expires, as before. An `Err` is a store failure.
pub(crate) async fn unbound_choice(
    db: &dyn scarab_engine::Db,
    plugins: &dyn PluginStore,
    gate: &scarab_engine::StepRun,
) -> Result<Option<String>, String> {
    let store = |e: scarab_engine::DbError| format!("run store: {e}");
    let Some((org, _)) = db.run_tenant(&gate.run).await.map_err(store)? else {
        return Ok(None);
    };
    let ir = db.run_ir(&gate.run).await.map_err(store)?;
    let name = ir
        .as_ref()
        .and_then(|ir| ir.get("steps"))
        .and_then(|s| s.as_array())
        .and_then(|steps| {
            steps
                .iter()
                .find(|s| s.get("id").and_then(|i| i.as_str()) == Some(gate.step.0.as_str()))
        })
        .and_then(|s| s.pointer("/plugin_gate/installation"))
        .and_then(|n| n.as_str());
    let Some(name) = name else {
        return Ok(None);
    };
    let Some(installed) = read_installed(plugins, &org, name).await? else {
        return Ok(None);
    };
    let stored = db
        .gate_connections(&gate.run, &gate.step)
        .await
        .map_err(store)?;
    let chosen =
        scarab_plugin::chosen_connections(&installed.installation.manifest, stored.as_ref());
    for (slot, connection) in &chosen {
        let holds = installed.bound.get(slot);
        if holds.is_some_and(|h| h.contains(connection))
            || (connection == DEFAULT_CONNECTION && holds.is_none_or(BTreeSet::is_empty))
        {
            continue;
        }
        return Ok(Some(format!(
            "connection `{connection}` of slot `{slot}`, which this gate chose, is no longer \
             bound in plugin `{name}`; bind `{connection}` again, then rerun the gate"
        )));
    }
    Ok(None)
}
