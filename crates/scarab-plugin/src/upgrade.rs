//! What an upgrade changes (ADR-0072 §10): the installed manifest against
//! the one an admin read for the upgrade, item by item.
//!
//! A manifest that is **wider** than the installed one is governed like an
//! install. (So is any new image digest, whatever the manifest: a new digest
//! is new code. [`ManifestDiff::upgrade`] adds that check on the image to the
//! diff; only a same-or-narrower manifest on the installed digest is exempt.) Wider
//! means
//! the new manifest asks for something the installed one did not: a
//! capability, a connection slot, several connections in a slot (`multiple`),
//! an auth scheme on a slot, a read rule, or a
//! gate (a gate whose definition changed counts as added), an endpoint
//! operation (one whose match, `may` or writes changed counts as added:
//! ADR-0086 §1), a UI contribution (one whose entry or height changed counts
//! as added), a link slot, a `step_credential` line (a setting, exchange
//! request or environment variable; a changed one counts as added), or it
//! stops naming the image repository it named,
//! or names another. An added link slot is wider so that the upgrade's
//! review names it; setting the slot's first base URL later asks for a
//! passkey of its own as well. Removing anything and adding a config key
//! are not wider: a config value is set by the admin, never by the plugin.
//! Neither is changing a link slot's description or prefill: its binding is
//! kept as it was. The server decides this from the two manifests it holds,
//! never from what a client says.

use std::collections::BTreeMap;

use crate::{
    image_repository, LinkKey, LinkSlot, PluginCapability, PluginConnection, PluginInstallation,
    PluginLinkBinding, PluginManifest, DEFAULT_CONNECTION,
};

/// One group of a [`ManifestDiff`]: what only the new manifest has, what
/// only the installed one has, and what both have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetDiff<T> {
    pub added: Vec<T>,
    pub removed: Vec<T>,
    pub unchanged: Vec<T>,
}

impl<T: PartialEq + Clone> SetDiff<T> {
    /// `new` against `old`, each group in the order its manifest lists them.
    pub fn of(old: &[T], new: &[T]) -> Self {
        Self {
            added: new.iter().filter(|x| !old.contains(x)).cloned().collect(),
            removed: old.iter().filter(|x| !new.contains(x)).cloned().collect(),
            unchanged: new.iter().filter(|x| old.contains(x)).cloned().collect(),
        }
    }
}

impl<T> SetDiff<T> {
    pub fn is_unchanged(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// The installed manifest against a new one. Rules and auth schemes are
/// keyed by their slot (`<slot> <rule>`), so a rule moved to another slot is
/// a removal and an addition; a rule is one `(method, path, query keys)`, so
/// one more allowed query key is a new rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestDiff {
    pub capabilities: SetDiff<PluginCapability>,
    /// Connection slot names.
    pub connections: SetDiff<String>,
    /// The names of the slots that declare `multiple` (ADR 0097 §8).
    /// `added` widens: the slot may then hold several connections. `removed`
    /// does not, but the store refuses the upgrade while such a slot, kept,
    /// holds a connection other than `default`.
    pub multiple: SetDiff<String>,
    /// `<slot>: <scheme>`.
    pub auth_schemes: SetDiff<String>,
    /// `<slot>: <method> <path>[ ?<key>&<key>…]`.
    pub read_rules: SetDiff<String>,
    pub config_keys: SetDiff<String>,
    /// Gate names. A gate whose description or interface changed is in both
    /// `removed` and `added`.
    pub gates: SetDiff<String>,
    /// The image repository the manifest names, when it names one.
    pub image: SetDiff<String>,
    /// The oldest Scarab the manifest names, when it names one. Another one
    /// asks for nothing: it lets the plugin do no more.
    pub minimum_scarab_version: SetDiff<String>,
    /// Endpoint operations by `<path>/<operation>`, each compared as its
    /// whole definition in canonical JSON (`may` sorted): one whose match,
    /// `may` or writes changed is in both `removed` and `added`.
    pub endpoint_operations: SetDiff<String>,
    /// UI contributions by point (`step_panel`), each compared whole: one
    /// whose entry, tier or height changed is in both `removed` and `added`.
    pub ui: SetDiff<String>,
    /// Link slot names. `added` widens, so the upgrade's review names the
    /// slot; its first base URL asks for a passkey of its own when it is
    /// set. `removed` does not: a slot in it loses its binding when the
    /// upgrade applies, and keeps its last base URL.
    pub links: SetDiff<String>,
    /// Link slots in both manifests whose description,
    /// `prefill_from_connection` or `per_connection_of` changed: kept, with
    /// their binding.
    pub links_changed: Vec<LinkSlotChange>,
    /// `(link slot, connection slot)` for each link slot the new manifest
    /// binds once per connection (`per_connection_of`, ADR 0097 §11) where
    /// the installed one did not, or did per another slot. Widens.
    pub links_per_connection: Vec<(String, String)>,
    /// The `step_credential` registration's approval lines (ADR-0090): one
    /// per setting, exchange request and environment variable
    /// ([`crate::StepCredentialRegistration::describe`]). A line that
    /// changed is in both `removed` and `added`.
    pub step_credential: SetDiff<String>,
    /// Endpoint operations only the new manifest has, each with its approval
    /// line (match, `may`, writes).
    pub new_endpoint_operations: Vec<ItemAdded>,
    /// Endpoint operations in both manifests whose definition changed, each
    /// as its approval line (match, `may`, writes) before and after.
    pub endpoint_operations_changed: Vec<ItemChange>,
    /// Gates only the new manifest has, each with its interface line.
    pub new_gates: Vec<ItemAdded>,
    /// Gates in both manifests whose definition changed, before and after.
    pub gates_changed: Vec<ItemChange>,
    /// UI contributions at a point both manifests use whose entry, tier or
    /// height changed, before and after.
    pub ui_changed: Vec<ItemChange>,
}

/// An item only the new manifest has: its approval line, and what it lets
/// the plugin do, short.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemAdded {
    pub name: String,
    pub line: String,
    /// As the step-up reason says it: `may: repo.dispatch, run.read`.
    pub what: String,
}

/// An item both manifests name whose definition changed: its approval line
/// in the installed manifest and in the new one, and what changed, short.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemChange {
    pub name: String,
    pub old: String,
    pub new: String,
    /// What changed, as the step-up reason says it: `may now also:
    /// repo.dispatch, run.cancel`.
    pub what: String,
}

/// A link slot both manifests declare, as the installed manifest and the
/// new one describe it. Its binding is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSlotChange {
    pub name: String,
    pub old: LinkSlot,
    pub new: LinkSlot,
}

impl ManifestDiff {
    /// The installed manifest against `new`, and why the upgrade needs a
    /// step-up: each thing the new manifest asks for that the installed one
    /// did not, and a new image. A new digest is new code (ADR-0072 §10), so
    /// any image other than the installed one is confirmed like an install,
    /// whatever the manifest; a move to another repository says so.
    /// `image: None` judges an upgrade that keeps the installed image.
    /// Decided from what the server holds and reads, never from the client.
    pub fn upgrade(
        current: &PluginInstallation,
        new: &PluginManifest,
        image: Option<&str>,
    ) -> (ManifestDiff, Vec<String>) {
        let diff = ManifestDiff::between(&current.manifest, new);
        let mut reasons = diff.widenings();
        if let Some(image) = image.filter(|i| *i != current.image) {
            let (was, now) = (image_repository(&current.image), image_repository(image));
            if was != now {
                reasons.push(format!("moves the image from `{was}` to `{now}`"));
            } else {
                reasons.push(format!(
                    "runs new code: image `{image}` instead of `{}`",
                    current.image
                ));
            }
        }
        (diff, reasons)
    }

    pub(crate) fn between(old: &PluginManifest, new: &PluginManifest) -> Self {
        let slots = |m: &PluginManifest| -> Vec<String> {
            m.connections.iter().map(|s| s.name.clone()).collect()
        };
        let multiple = |m: &PluginManifest| -> Vec<String> {
            m.connections
                .iter()
                .filter(|s| s.multiple)
                .map(|s| s.name.clone())
                .collect()
        };
        let schemes = |m: &PluginManifest| -> Vec<String> {
            m.connections
                .iter()
                .flat_map(|s| s.auth_schemes.iter().map(|a| format!("{}: {a}", s.name)))
                .collect()
        };
        let rules = |m: &PluginManifest| -> Vec<String> {
            m.connections
                .iter()
                .flat_map(|s| {
                    s.read_rules
                        .iter()
                        .map(|r| format!("{}: {}", s.name, rule_with_query(r)))
                })
                .collect()
        };
        let image = |m: &PluginManifest| -> Vec<String> { m.image.iter().cloned().collect() };
        // An endpoint operation is its `<path>/<operation>` key and its whole
        // definition, in canonical JSON so that listing `may` in another
        // order is not a change.
        let endpoint_operations = |m: &PluginManifest| -> Vec<(String, serde_json::Value)> {
            m.endpoint_operations()
                .into_iter()
                .map(|(name, op)| (name, canonical_endpoint_operation(op)))
                .collect()
        };
        let operations = SetDiff::of(&endpoint_operations(old), &endpoint_operations(new));
        let keys = |xs: Vec<(String, serde_json::Value)>| {
            xs.into_iter().map(|(n, _)| n).collect::<Vec<_>>()
        };
        // A gate is its name and its whole definition: the same name with
        // another interface is not the gate an admin approved.
        let gates = SetDiff::of(
            &old.gates.iter().collect::<Vec<_>>(),
            &new.gates.iter().collect::<Vec<_>>(),
        );
        let names = |xs: Vec<(&String, &crate::GateDefinition)>| {
            xs.into_iter().map(|(n, _)| n.clone()).collect::<Vec<_>>()
        };
        let ui = SetDiff::of(&old.ui, &new.ui);
        let old_operations = old.endpoint_operations();
        let new_endpoint_operations = new
            .endpoint_operations()
            .into_iter()
            .filter(|(name, _)| !old_operations.iter().any(|(n, _)| n == name))
            .map(|(name, op)| ItemAdded {
                line: op.describe(),
                what: may_and_writes(op),
                name,
            })
            .collect();
        let endpoint_operations_changed = new
            .endpoint_operations()
            .into_iter()
            .filter_map(|(name, now)| {
                let (_, was) = old_operations.iter().find(|(n, _)| *n == name)?;
                endpoint_operation_change(&name, was, now)
            })
            .collect();
        let new_gates = new
            .gates
            .iter()
            .filter(|(name, _)| !old.gates.contains_key(*name))
            .map(|(name, g)| ItemAdded {
                name: name.clone(),
                line: g.description.clone(),
                what: gate_line(g),
            })
            .collect();
        let gates_changed = new
            .gates
            .iter()
            .filter_map(|(name, now)| {
                let was = old.gates.get(name).filter(|was| *was != now)?;
                Some(gate_change(name, was, now))
            })
            .collect();
        let ui_changed = new
            .ui
            .iter()
            .filter_map(|now| {
                let was = old
                    .ui
                    .iter()
                    .find(|was| was.point == now.point)
                    .filter(|was| *was != now)?;
                Some(ItemChange {
                    name: now.point.as_str().to_string(),
                    old: was.describe(),
                    new: now.describe(),
                    what: format!("{} → {}", ui_line(was), ui_line(now)),
                })
            })
            .collect();
        let points = |xs: Vec<crate::PluginUiContribution>| {
            xs.into_iter()
                .map(|c| c.point.as_str().to_string())
                .collect::<Vec<_>>()
        };
        let step_credential = |m: &PluginManifest| -> Vec<String> {
            m.step_credential()
                .map(crate::StepCredentialRegistration::describe)
                .unwrap_or_default()
        };
        Self {
            step_credential: SetDiff::of(&step_credential(old), &step_credential(new)),
            capabilities: SetDiff::of(&old.capabilities, &new.capabilities),
            connections: SetDiff::of(&slots(old), &slots(new)),
            multiple: SetDiff::of(&multiple(old), &multiple(new)),
            auth_schemes: SetDiff::of(&schemes(old), &schemes(new)),
            read_rules: SetDiff::of(&rules(old), &rules(new)),
            config_keys: SetDiff::of(&old.config_keys, &new.config_keys),
            gates: SetDiff {
                added: names(gates.added),
                removed: names(gates.removed),
                unchanged: names(gates.unchanged),
            },
            image: SetDiff::of(&image(old), &image(new)),
            minimum_scarab_version: SetDiff::of(
                old.minimum_scarab_version.as_slice(),
                new.minimum_scarab_version.as_slice(),
            ),
            endpoint_operations: SetDiff {
                added: keys(operations.added),
                removed: keys(operations.removed),
                unchanged: keys(operations.unchanged),
            },
            ui: SetDiff {
                added: points(ui.added),
                removed: points(ui.removed),
                unchanged: points(ui.unchanged),
            },
            links: SetDiff::of(&link_names(old), &link_names(new)),
            links_changed: old
                .links
                .iter()
                .filter_map(|(name, was)| {
                    let now = new.links.get(name).filter(|now| *now != was)?;
                    Some(LinkSlotChange {
                        name: name.clone(),
                        old: was.clone(),
                        new: now.clone(),
                    })
                })
                .collect(),
            links_per_connection: new
                .links
                .iter()
                .filter_map(|(name, now)| {
                    let of = now.per_connection_of.as_ref()?;
                    let was = old
                        .links
                        .get(name)
                        .and_then(|w| w.per_connection_of.as_ref());
                    (was != Some(of)).then(|| (name.clone(), of.clone()))
                })
                .collect(),
            new_endpoint_operations,
            endpoint_operations_changed,
            new_gates,
            gates_changed,
            ui_changed,
        }
    }

    /// What the new manifest asks for that the installed one did not, each
    /// as a sentence an admin confirms. Empty = same or narrower.
    pub(crate) fn widenings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for c in &self.capabilities.added {
            out.push(format!("adds capability `{c}`"));
        }
        for s in &self.connections.added {
            out.push(format!("adds connection slot `{s}`"));
        }
        for s in &self.multiple.added {
            out.push(format!(
                "lets connection slot `{s}` hold several connections"
            ));
        }
        for s in &self.auth_schemes.added {
            out.push(format!("adds auth scheme `{s}`"));
        }
        for r in &self.read_rules.added {
            out.push(format!("adds read rule `{r}`"));
        }
        // A changed item says what it is now, before and after, so the
        // passkey prompt names what the admin confirms.
        let changed = |changes: &[ItemChange], name: &str| {
            changes
                .iter()
                .find(|c| c.name == name)
                .map(|c| c.what.clone())
        };
        for g in &self.gates.added {
            match changed(&self.gates_changed, g) {
                Some(what) => out.push(format!("changes gate `{g}`: {what}")),
                None => match self.new_gates.iter().find(|a| a.name == *g) {
                    Some(added) => out.push(format!("adds gate `{g}` with {}", added.what)),
                    None => out.push(format!("adds gate `{g}`")),
                },
            }
        }
        // An endpoint operation is one approval: a new one, or any change to
        // one, is asked about again (ADR-0086 §1).
        for name in &self.endpoint_operations.added {
            match changed(&self.endpoint_operations_changed, name) {
                Some(what) => out.push(format!("endpoint operation `{name}` {what}")),
                None => match self
                    .new_endpoint_operations
                    .iter()
                    .find(|a| a.name == *name)
                {
                    Some(added) => out.push(format!(
                        "adds endpoint operation `{name}`, which {}",
                        added.what
                    )),
                    None => out.push(format!("adds endpoint operation `{name}`")),
                },
            }
        }
        // A page at a new place, or another page at one, is shown to every
        // viewer of a Run: asked about again.
        for point in &self.ui.added {
            match changed(&self.ui_changed, point) {
                Some(what) => out.push(format!("changes UI at `{point}`: {what}")),
                None => out.push(format!("adds UI at `{point}`")),
            }
        }
        // A step credential line is a setting, a request the plugin may send
        // with a Step's certificate, or a variable it sets in the Step: a
        // new or changed one is asked about again.
        for line in &self.step_credential.added {
            out.push(format!("adds to its step credential registration: {line}"));
        }
        // A new link slot is named in the review; its first base URL asks
        // for a passkey of its own when it is set.
        for s in &self.links.added {
            out.push(format!("adds link slot `{s}`"));
        }
        // A link bound once per connection is a binding per connection the
        // admin makes, each a destination every viewer follows (ADR 0097
        // §11): named, like a new slot.
        for (name, of) in &self.links_per_connection {
            out.push(format!(
                "binds link slot `{name}` once per connection of `{of}`"
            ));
        }
        // Naming no image, or another, loosens which code the manifest runs
        // with; naming one where there was none narrows it.
        for i in &self.image.removed {
            match self.image.added.first() {
                Some(new) => out.push(format!("names image `{new}` instead of `{i}`")),
                None => out.push(format!("stops naming its image `{i}`")),
            }
        }
        out
    }

    /// Does the new manifest ask for anything the installed one did not?
    pub fn widens(&self) -> bool {
        !self.widenings().is_empty()
    }
}

/// The connections an upgrade to `manifest` deletes, of those `bound`, as
/// `(slot, name)` in the order given: every connection of a slot the
/// manifest no longer declares, and each whose auth scheme its slot no longer
/// lists (a bearer binding of a slot that is now passthrough, flow audit
/// 0.18.0 L12). A binding kept there would be shown as bound while the
/// broker refuses every request on it, its credential still stored.
///
/// `Err` names the connections in the way when a slot the manifest keeps
/// without `multiple` holds one other than [`DEFAULT_CONNECTION`] (ADR 0097
/// §8): such a slot holds only `default`, and deleting the others without a
/// word would cut whatever names them. The upgrade review and the store both
/// decide from this, so what the review lists is what the upgrade deletes.
pub fn connections_an_upgrade_deletes(
    manifest: &PluginManifest,
    bound: &[PluginConnection],
) -> Result<Vec<(String, String)>, String> {
    let mut in_the_way: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut deleted = Vec::new();
    for c in bound {
        let Some(slot) = manifest.connections.iter().find(|s| s.name == c.slot) else {
            deleted.push((c.slot.clone(), c.name.clone()));
            continue;
        };
        if !slot.multiple && c.name != DEFAULT_CONNECTION {
            in_the_way
                .entry(c.slot.as_str())
                .or_default()
                .push(format!("`{}`", c.name));
        } else if !slot
            .auth_schemes
            .iter()
            .any(|a| a == c.auth_scheme.as_str())
        {
            deleted.push((c.slot.clone(), c.name.clone()));
        }
    }
    if in_the_way.is_empty() {
        return Ok(deleted);
    }
    let slots: Vec<String> = in_the_way
        .into_iter()
        .map(|(slot, mut names)| {
            names.sort();
            format!("connection slot `{slot}` holds {}", names.join(", "))
        })
        .collect();
    Err(format!(
        "{}: remove them before an upgrade that drops `multiple`",
        slots.join("; ")
    ))
}

/// `Err` names the link bindings in the way when a link slot `manifest`
/// keeps no longer binds per connection of the slot it did (its
/// `per_connection_of` removed or changed, ADR 0097 §11) while it holds a
/// binding for a connection other than [`DEFAULT_CONNECTION`]: the slot
/// would then hold only `default`. A link slot the manifest drops loses its
/// bindings, as before. The upgrade review and the store both decide from
/// this.
pub fn link_bindings_an_upgrade_blocks(
    installed: &PluginManifest,
    manifest: &PluginManifest,
    bound: &[PluginLinkBinding],
) -> Result<(), String> {
    let mut in_the_way: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for b in bound.iter().filter(|b| b.connection != DEFAULT_CONNECTION) {
        let Some(now) = manifest.links.get(&b.slot) else {
            continue;
        };
        let was = installed
            .links
            .get(&b.slot)
            .and_then(|w| w.per_connection_of.as_ref());
        if now.per_connection_of.is_none() || now.per_connection_of.as_ref() != was {
            in_the_way
                .entry(b.slot.as_str())
                .or_default()
                .push(format!("`{}`", b.connection));
        }
    }
    if in_the_way.is_empty() {
        return Ok(());
    }
    let slots: Vec<String> = in_the_way
        .into_iter()
        .map(|(slot, mut names)| {
            names.sort();
            format!("link slot `{slot}` is bound for {}", names.join(", "))
        })
        .collect();
    Err(format!(
        "{}: clear them before an upgrade that changes the slot's `per_connection_of`",
        slots.join("; ")
    ))
}

/// The link bindings that go with connections `gone` (`(slot, name)`, each
/// removed or deleted by an upgrade): `(link slot, connection)` for each
/// link slot of `manifest` bound per connection of a slot in `gone`.
pub fn link_bindings_of_connections(
    manifest: &PluginManifest,
    gone: &[(String, String)],
) -> Vec<LinkKey> {
    manifest
        .links
        .iter()
        .filter_map(|(name, link)| Some((name, link.per_connection_of.as_ref()?)))
        .flat_map(|(name, of)| {
            gone.iter()
                .filter(move |(slot, _)| slot == of)
                .map(move |(_, connection)| (name.clone(), connection.clone()))
        })
        .collect()
}

/// What an endpoint operation lets a request do: `may: repo.dispatch,
/// run.read; writes 1`, `may use nothing`.
fn may_and_writes(op: &crate::PluginEndpointOperation) -> String {
    let mut may = op.may.clone();
    may.sort();
    let mut line = if may.is_empty() {
        "may use nothing".to_string()
    } else {
        format!("may: {}", may.join(", "))
    };
    if op.writes > 0 {
        line.push_str(&format!("; writes {}", op.writes));
    }
    line
}

/// An endpoint operation both manifests have, when its definition changed:
/// what it may now use that it could not, what it no longer may, its
/// writes and its match, each only when it changed.
fn endpoint_operation_change(
    name: &str,
    was: &crate::PluginEndpointOperation,
    now: &crate::PluginEndpointOperation,
) -> Option<ItemChange> {
    if canonical_endpoint_operation(was) == canonical_endpoint_operation(now) {
        return None;
    }
    let sorted = |xs: &[String]| {
        let mut xs = xs.to_vec();
        xs.sort();
        xs.dedup();
        xs
    };
    let (was_may, now_may) = (sorted(&was.may), sorted(&now.may));
    let also: Vec<&str> = now_may
        .iter()
        .filter(|m| !was_may.contains(m))
        .map(String::as_str)
        .collect();
    let dropped: Vec<&str> = was_may
        .iter()
        .filter(|m| !now_may.contains(m))
        .map(String::as_str)
        .collect();
    let mut parts = Vec::new();
    if !also.is_empty() {
        parts.push(format!("may now also: {}", also.join(", ")));
    }
    if !dropped.is_empty() {
        parts.push(format!("may no longer: {}", dropped.join(", ")));
    }
    if was.writes != now.writes {
        parts.push(format!("writes {} instead of {}", now.writes, was.writes));
    }
    let (was_match, now_match) = (was.request_rule.describe(), now.request_rule.describe());
    if was_match != now_match {
        parts.push(format!("matches {now_match} instead of {was_match}"));
    }
    if parts.is_empty() {
        // A change none of the lines above shows, such as one `may`
        // listed twice: still a change, asked about again.
        parts.push("changes its definition".to_string());
    }
    Some(ItemChange {
        name: name.to_string(),
        old: was.describe(),
        new: now.describe(),
        what: parts.join("; "),
    })
}

/// A gate's interface as one line: `inputs app (string), wait (number,
/// optional); outputs synced (boolean)`.
fn gate_line(g: &crate::GateDefinition) -> String {
    let wire = |t: &scarab_pipeline::ParamType| {
        serde_json::to_value(t)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    };
    let list = |xs: Vec<String>| {
        if xs.is_empty() {
            "none".to_string()
        } else {
            xs.join(", ")
        }
    };
    let inputs = g
        .interface
        .inputs
        .iter()
        .map(|p| {
            let optional = if p.required { "" } else { ", optional" };
            let secret = if p.secret { "secret " } else { "" };
            format!("{} ({secret}{}{optional})", p.name, wire(&p.r#type))
        })
        .collect();
    let outputs = g
        .interface
        .outputs
        .iter()
        .map(|o| format!("{} ({})", o.name, wire(&o.r#type)))
        .collect();
    format!("inputs {}; outputs {}", list(inputs), list(outputs))
}

/// A gate both manifests have whose definition changed.
fn gate_change(name: &str, was: &crate::GateDefinition, now: &crate::GateDefinition) -> ItemChange {
    let describe = |g: &crate::GateDefinition| {
        if g.description.is_empty() {
            gate_line(g)
        } else {
            format!("{}: {}", g.description, gate_line(g))
        }
    };
    let mut parts = Vec::new();
    let (was_line, now_line) = (gate_line(was), gate_line(now));
    if was_line != now_line {
        parts.push(format!("{was_line} → {now_line}"));
    }
    if was.description != now.description {
        parts.push("its description".to_string());
    }
    if parts.is_empty() {
        // Another default, choice or check on an input: the line above
        // does not show it.
        parts.push("its inputs' defaults or checks".to_string());
    }
    ItemChange {
        name: name.to_string(),
        old: describe(was),
        new: describe(now),
        what: parts.join("; "),
    }
}

/// A UI contribution's page, tier and height: `step.html (framed, 300 px)`.
fn ui_line(c: &crate::PluginUiContribution) -> String {
    format!("{} ({}, {} px)", c.entry, c.tier.as_str(), c.height)
}

/// A manifest's link slot names, in name order.
fn link_names(m: &PluginManifest) -> Vec<String> {
    m.links.keys().cloned().collect()
}

/// An endpoint operation as one comparable value: its JSON with `may`
/// sorted.
fn canonical_endpoint_operation(op: &crate::PluginEndpointOperation) -> serde_json::Value {
    let mut op = op.clone();
    op.may.sort();
    serde_json::to_value(&op).unwrap_or(serde_json::Value::Null)
}

/// A read rule with the query keys it allows: `GET /api/v1/applications
/// ?projects&selector`, as the approval screen shows it.
fn rule_with_query(r: &crate::RequestRule) -> String {
    if r.query.is_empty() {
        format!("{} {}", r.method, r.path)
    } else {
        format!("{} {} ?{}", r.method, r.path, r.query.join("&"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{ConnectionSlot, RequestRule};

    fn rule(path: &str, query: &[&str]) -> RequestRule {
        RequestRule {
            method: "GET".into(),
            path: path.into(),
            query: query.iter().map(|q| q.to_string()).collect(),
        }
    }

    fn manifest() -> PluginManifest {
        PluginManifest {
            plugin: "argocd".into(),
            image: Some("ghcr.io/acme/argocd".into()),
            capabilities: vec![
                PluginCapability::UseConnection,
                PluginCapability::ResolveGates,
            ],
            connections: vec![ConnectionSlot {
                name: "argocd".into(),
                auth_schemes: vec!["bearer".into()],
                read_rules: vec![
                    rule("/api/version", &[]),
                    rule("/api/v1/applications", &["projects"]),
                ],
                multiple: false,
            }],
            config_keys: vec!["ARGOCD_UI_URL".into()],
            gates: BTreeMap::from([(
                "wait-live".to_string(),
                serde_json::from_value(serde_json::json!({
                    "description": "Pass when live.",
                    "interface": { "inputs": [{ "name": "app", "type": "string" }] }
                }))
                .unwrap(),
            )]),
            extensions: Vec::new(),
            ui: Vec::new(),
            links: Default::default(),
            minimum_scarab_version: None,
        }
    }

    #[test]
    fn the_same_manifest_changes_nothing_and_does_not_widen() {
        let d = ManifestDiff::between(&manifest(), &manifest());
        assert!(d.capabilities.is_unchanged() && d.read_rules.is_unchanged());
        assert_eq!(d.read_rules.unchanged.len(), 2);
        assert_eq!(d.gates.unchanged, vec!["wait-live".to_string()]);
        assert!(!d.widens());
    }

    fn bound(slot: &str, name: &str, scheme: &str) -> PluginConnection {
        PluginConnection {
            installation_id: "0000000001".into(),
            slot: slot.into(),
            name: name.into(),
            base_url: "https://argo.test".into(),
            auth_scheme: crate::PluginConnectionAuthScheme::parse(scheme).unwrap(),
            credential_ref: format!("pc-{slot}-{name}"),
            ca_pem: None,
            updated_by: "amy".into(),
            updated_at: 1,
            suspended: None,
        }
    }

    fn pair(slot: &str, name: &str) -> (String, String) {
        (slot.to_string(), name.to_string())
    }

    /// A kept slot turned passthrough deletes its bearer `default`, as a
    /// dropped slot deletes every connection it held; a binding the slot
    /// still allows stays.
    /// Kills: a review or a store that keeps a bearer binding the broker
    /// will refuse, or deletes one it would still serve.
    #[test]
    fn an_upgrade_deletes_dropped_slots_and_schemes_their_slot_no_longer_lists() {
        let mut new = manifest();
        new.connections[0].auth_schemes = vec!["none".into()];
        new.connections[0].read_rules.clear();
        let kept = ConnectionSlot {
            name: "github".into(),
            auth_schemes: vec!["bearer".into()],
            read_rules: vec![],
            multiple: false,
        };
        new.connections.push(kept);
        let bound = [
            bound("argocd", DEFAULT_CONNECTION, "bearer"),
            bound("github", DEFAULT_CONNECTION, "bearer"),
            bound("gone", DEFAULT_CONNECTION, "bearer"),
            bound("gone", "qa", "bearer"),
        ];
        assert_eq!(
            connections_an_upgrade_deletes(&new, &bound),
            Ok(vec![
                pair("argocd", DEFAULT_CONNECTION),
                pair("gone", DEFAULT_CONNECTION),
                pair("gone", "qa"),
            ])
        );
    }

    /// A kept slot without `multiple` that holds other names refuses the
    /// upgrade, naming them per slot; with `multiple` kept it does not.
    #[test]
    fn an_upgrade_that_drops_multiple_is_refused_while_other_names_are_bound() {
        let bound = [
            bound("argocd", DEFAULT_CONNECTION, "bearer"),
            bound("argocd", "staging", "bearer"),
            bound("argocd", "qa", "bearer"),
        ];
        assert_eq!(
            connections_an_upgrade_deletes(&manifest(), &bound),
            Err(
                "connection slot `argocd` holds `qa`, `staging`: remove them before an upgrade \
                 that drops `multiple`"
                    .to_string()
            )
        );
        let mut several = manifest();
        several.connections[0].multiple = true;
        assert_eq!(connections_an_upgrade_deletes(&several, &bound), Ok(vec![]));
    }

    /// ADR 0097 §8: letting a slot hold several connections asks for more,
    /// so it needs a step-up; taking `multiple` away does not widen (the
    /// store refuses it while other names are bound).
    #[test]
    fn letting_a_slot_hold_several_connections_widens_and_taking_it_away_does_not() {
        let mut several = manifest();
        several.connections[0].multiple = true;
        let d = ManifestDiff::between(&manifest(), &several);
        assert_eq!(d.multiple.added, vec!["argocd".to_string()]);
        assert_eq!(
            d.widenings(),
            vec!["lets connection slot `argocd` hold several connections".to_string()]
        );

        let back = ManifestDiff::between(&several, &manifest());
        assert_eq!(back.multiple.removed, vec!["argocd".to_string()]);
        assert!(back.multiple.added.is_empty());
        assert!(!back.widens());
    }

    #[test]
    fn removing_anything_or_adding_a_config_key_is_narrower() {
        let mut new = manifest();
        new.connections[0].read_rules.pop();
        new.config_keys = vec!["OTHER".into()];
        new.gates.clear();
        new.capabilities
            .retain(|c| *c != PluginCapability::ResolveGates);
        let d = ManifestDiff::between(&manifest(), &new);
        assert_eq!(
            d.read_rules.removed,
            vec!["argocd: GET /api/v1/applications ?projects".to_string()]
        );
        assert_eq!(d.config_keys.added, vec!["OTHER".to_string()]);
        assert_eq!(d.config_keys.removed, vec!["ARGOCD_UI_URL".to_string()]);
        assert_eq!(d.gates.removed, vec!["wait-live".to_string()]);
        assert_eq!(d.capabilities.removed, vec![PluginCapability::ResolveGates]);
        assert_eq!(d.widenings(), Vec::<String>::new());
    }

    #[test]
    fn each_kind_of_addition_widens_and_says_what_it_adds() {
        type Mutation = Box<dyn Fn(&mut PluginManifest)>;
        let cases: Vec<(Mutation, &str)> = vec![
            (
                Box::new(|m| {
                    m.connections[0]
                        .read_rules
                        .push(rule("/api/v1/account", &[]))
                }),
                "adds read rule `argocd: GET /api/v1/account`",
            ),
            (
                // One more query key is a new rule.
                Box::new(|m| m.connections[0].read_rules[1].query.push("refresh".into())),
                "adds read rule `argocd: GET /api/v1/applications ?projects&refresh`",
            ),
            (
                Box::new(|m| {
                    m.connections.push(ConnectionSlot {
                        name: "github".into(),
                        auth_schemes: vec!["bearer".into()],
                        read_rules: vec![],
                        multiple: false,
                    })
                }),
                "adds connection slot `github`",
            ),
            (
                Box::new(|m| m.capabilities.push(PluginCapability::SubscribeEvents)),
                "adds capability `subscribe_events`",
            ),
            (
                Box::new(|m| {
                    let g = m.gates["wait-live"].clone();
                    m.gates.insert("wait-synced".into(), g);
                }),
                // A new gate is named with its interface, as a new
                // endpoint operation is with what it may do.
                "adds gate `wait-synced` with inputs app (string); outputs none",
            ),
            (
                Box::new(|m| m.gates.get_mut("wait-live").unwrap().description = "x".into()),
                "changes gate `wait-live`: its description",
            ),
            (
                Box::new(|m| m.image = None),
                "stops naming its image `ghcr.io/acme/argocd`",
            ),
            (
                Box::new(|m| {
                    m.capabilities.push(PluginCapability::ContributeUi);
                    m.ui.push(step_panel(300));
                }),
                "adds UI at `step_panel`",
            ),
            (
                Box::new(|m| m.image = Some("ghcr.io/evil/argocd".into())),
                "names image `ghcr.io/evil/argocd` instead of `ghcr.io/acme/argocd`",
            ),
        ];
        for (mutate, says) in cases {
            let mut new = manifest();
            mutate(&mut new);
            let d = ManifestDiff::between(&manifest(), &new);
            assert!(d.widens(), "{says}");
            assert!(
                d.widenings().iter().any(|w| w == says),
                "want `{says}` in {:?}",
                d.widenings()
            );
        }
    }

    #[test]
    fn naming_an_image_where_there_was_none_is_narrower() {
        let mut old = manifest();
        old.image = None;
        let d = ManifestDiff::between(&old, &manifest());
        assert_eq!(d.image.added, vec!["ghcr.io/acme/argocd".to_string()]);
        assert!(!d.widens());
    }

    /// Link slots are named in the diff. Only an added slot widens, so the
    /// review names it. A removed slot and a slot
    /// whose description changed do not; the changed one is kept, with its
    /// old and new description.
    #[test]
    fn only_an_added_link_slot_widens() {
        let slot = |d: &str| crate::LinkSlot {
            description: d.into(),
            prefill_from_connection: None,
            per_connection_of: None,
        };
        let mut old = manifest();
        old.links.insert("dashboard".into(), slot("The app"));
        old.links.insert("docs".into(), slot("Runbook"));
        let mut new = manifest();
        new.links
            .insert("dashboard".into(), slot("The app in Argo CD"));
        new.links.insert("logs".into(), slot("Logs"));
        let d = ManifestDiff::between(&old, &new);
        assert_eq!(d.links.added, vec!["logs".to_string()]);
        assert_eq!(d.links.removed, vec!["docs".to_string()]);
        assert_eq!(d.links.unchanged, vec!["dashboard".to_string()]);
        assert_eq!(
            d.links_changed,
            vec![LinkSlotChange {
                name: "dashboard".into(),
                old: slot("The app"),
                new: slot("The app in Argo CD"),
            }]
        );
        assert_eq!(d.widenings(), vec!["adds link slot `logs`".to_string()]);

        new.links.remove("logs");
        let d = ManifestDiff::between(&old, &new);
        assert!(!d.widens(), "{:?}", d.widenings());
    }

    fn step_panel(height: u16) -> crate::PluginUiContribution {
        crate::PluginUiContribution {
            point: crate::UiExtensionPoint::StepPanel,
            tier: crate::PluginUiTrustTier::Framed,
            entry: "step.html".into(),
            height,
        }
    }

    /// A UI contribution is named by its point and compared whole: another
    /// height is a change, asked about again; dropping it is narrower.
    #[test]
    fn a_ui_contribution_is_compared_whole_and_named_by_its_point() {
        let mut old = manifest();
        old.capabilities.push(PluginCapability::ContributeUi);
        old.ui.push(step_panel(300));
        let d = ManifestDiff::between(&old, &old);
        assert_eq!(d.ui.unchanged, vec!["step_panel".to_string()]);
        assert!(!d.widens());

        let mut taller = old.clone();
        taller.ui[0].height = 400;
        let d = ManifestDiff::between(&old, &taller);
        assert_eq!(
            d.widenings(),
            vec![
                "changes UI at `step_panel`: step.html (framed, 300 px) → step.html (framed, 400 px)"
                    .to_string()
            ]
        );
        assert_eq!(
            d.ui_changed,
            vec![ItemChange {
                name: "step_panel".into(),
                old: "step_panel: step.html (framed, 300 px)".into(),
                new: "step_panel: step.html (framed, 400 px)".into(),
                what: "step.html (framed, 300 px) → step.html (framed, 400 px)".into(),
            }]
        );

        let mut none = old.clone();
        none.ui.clear();
        none.capabilities
            .retain(|c| *c != PluginCapability::ContributeUi);
        let d = ManifestDiff::between(&old, &none);
        assert_eq!(d.ui.removed, vec!["step_panel".to_string()]);
        assert!(!d.widens(), "{:?}", d.widenings());
    }

    /// A manifest that provides step credentials, its exchange going to `host`
    /// (when it declares one) and asking for `returns` response headers.
    fn with_exchange(host: Option<&str>, returns: &[&str]) -> PluginManifest {
        let mut m = manifest();
        m.capabilities = vec![
            PluginCapability::UseConnection,
            PluginCapability::ProvideStepCredentials,
        ];
        m.gates.clear();
        m.connections = vec![ConnectionSlot {
            name: "sessions".into(),
            auth_schemes: vec!["none".into()],
            read_rules: Vec::new(),
            multiple: false,
        }];
        let mut extension = serde_json::json!({
            "point": "step_credential",
            "settings": { "region": { "pattern": "[a-z]{2}-[a-z]+-[0-9]" } },
            "exchange": {
                "connection": "sessions",
                "requests": {
                    "create_session": {
                        "method": "POST",
                        "path": "/sessions",
                        "response_headers": returns
                    }
                }
            }
        });
        if let Some(host) = host {
            extension["exchange"]["host"] = host.into();
        }
        m.extensions = vec![serde_json::from_value(extension).unwrap()];
        m.validate().unwrap();
        m
    }

    /// What an upgrade changes in where an exchange goes and in what comes
    /// back to the plugin. A new or another host asks for a passkey, and the
    /// review shows the line it replaces. No longer declaring one does not.
    /// Adding and removing a response header both change the request's line,
    /// so both ask.
    ///
    /// Kills: another destination shown as no change.
    #[test]
    fn another_exchange_host_or_response_header_widens() {
        let eu = "sessions.{region}.vendor.example";
        let elsewhere = "sessions.{region}.elsewhere.example";
        let host_line = |host: &str| {
            format!("exchange host = https://{host}, {{region}} = setting region (one DNS label)")
        };
        let request = "exchange create_session: POST /sessions on connection sessions";
        let returns = format!("{request}; returns header x-vendor-errortype");
        let plain = with_exchange(None, &[]);
        let asks = with_exchange(None, &["x-vendor-errortype"]);
        for (case, old, new, added, removed) in [
            (
                "host added",
                plain.clone(),
                with_exchange(Some(eu), &[]),
                vec![host_line(eu)],
                vec![],
            ),
            (
                "host changed",
                with_exchange(Some(eu), &[]),
                with_exchange(Some(elsewhere), &[]),
                vec![host_line(elsewhere)],
                vec![host_line(eu)],
            ),
            (
                "host removed",
                with_exchange(Some(eu), &[]),
                plain.clone(),
                vec![],
                vec![host_line(eu)],
            ),
            (
                "unchanged",
                with_exchange(Some(eu), &["x-vendor-errortype"]),
                with_exchange(Some(eu), &["x-vendor-errortype"]),
                vec![],
                vec![],
            ),
            (
                "header added",
                plain.clone(),
                asks.clone(),
                vec![returns.clone()],
                vec![request.to_string()],
            ),
            (
                "header removed",
                asks,
                plain,
                vec![request.to_string()],
                vec![returns],
            ),
        ] {
            let d = ManifestDiff::between(&old, &new);
            assert_eq!(d.step_credential.added, added, "{case}");
            assert_eq!(d.step_credential.removed, removed, "{case}");
            let reasons: Vec<String> = added
                .iter()
                .map(|line| format!("adds to its step credential registration: {line}"))
                .collect();
            assert_eq!(d.widenings(), reasons, "{case}");
        }
    }

    /// A manifest with one endpoint `mcp` whose `trigger_run` may use `may`.
    fn with_endpoint(may: &[&str], writes: u32) -> PluginManifest {
        let mut m = manifest();
        m.capabilities = vec![PluginCapability::UseConnection];
        m.gates.clear();
        m.extensions = vec![serde_json::from_value(serde_json::json!({
            "point": "endpoint",
            "path": "mcp",
            "operations": {
                "trigger_run": {
                    "match": { "method": "POST", "json": { "/method": "tools/call" } },
                    "may": may,
                    "writes": writes
                }
            }
        }))
        .unwrap()];
        m
    }

    /// J2: an endpoint operation is keyed by `<path>/<operation>` and
    /// compared as its whole definition: `may` in another order is no
    /// change, while one more `may` or one more write is a change, named by
    /// its key.
    #[test]
    fn an_endpoint_operation_is_compared_whole_and_named_by_its_key() {
        let old = with_endpoint(&["run.read", "repo.dispatch"], 1);
        let reordered = with_endpoint(&["repo.dispatch", "run.read"], 1);
        let d = ManifestDiff::between(&old, &reordered);
        assert_eq!(
            d.endpoint_operations.unchanged,
            vec!["mcp/trigger_run".to_string()]
        );
        assert!(!d.widens(), "{:?}", d.widenings());

        for (new, says) in [
            (
                with_endpoint(&["run.read", "repo.dispatch", "step.rerun"], 1),
                "endpoint operation `mcp/trigger_run` may now also: step.rerun",
            ),
            (
                with_endpoint(&["run.read", "repo.dispatch"], 2),
                "endpoint operation `mcp/trigger_run` writes 2 instead of 1",
            ),
        ] {
            let d = ManifestDiff::between(&old, &new);
            assert_eq!(
                d.endpoint_operations.added,
                vec!["mcp/trigger_run".to_string()]
            );
            assert_eq!(
                d.endpoint_operations.removed,
                vec!["mcp/trigger_run".to_string()]
            );
            assert_eq!(d.widenings(), vec![says.to_string()]);
        }

        let d = ManifestDiff::between(&manifest(), &old);
        assert!(
            d.widenings().contains(
                &"adds endpoint operation `mcp/trigger_run`, which may: repo.dispatch, run.read; \
                  writes 1"
                    .to_string()
            ),
            "{:?}",
            d.widenings()
        );
        assert_eq!(d.new_endpoint_operations.len(), 1);
        assert_eq!(
            d.new_endpoint_operations[0].line,
            "POST \"/method\"=\"tools/call\"; may repo.dispatch, run.read; writes 1"
        );
    }

    /// [`with_endpoint`] with `trigger_run`'s JSON checks replaced by `json`.
    fn with_checks(json: serde_json::Value) -> PluginManifest {
        let mut m = with_endpoint(&["run.read"], 0);
        let crate::PluginExtensionRegistration::Endpoint(endpoint) = &mut m.extensions[0] else {
            panic!("with_endpoint registers an endpoint");
        };
        let op = endpoint
            .operations
            .get_mut("trigger_run")
            .expect("with_endpoint registers trigger_run");
        op.request_rule.json = serde_json::from_value(json).unwrap();
        m
    }

    /// Two match rules whose one-line descriptions could read alike (a value
    /// holding ` /c=d`) are still two rules: the change is asked about.
    /// Dropping an endpoint operation, or the whole endpoint, is narrower.
    #[test]
    fn a_match_rule_change_is_a_change_and_a_removal_is_narrower() {
        let two_checks = with_checks(serde_json::json!({ "/a": "b", "/c": "d" }));
        let one_check = with_checks(serde_json::json!({ "/a": "b /c=d" }));
        let d = ManifestDiff::between(&two_checks, &one_check);
        assert_eq!(
            d.widenings(),
            vec![
                "endpoint operation `mcp/trigger_run` matches POST \"/a\"=\"b /c=d\" instead of \
                 POST \"/a\"=\"b\" \"/c\"=\"d\""
                    .to_string()
            ]
        );
        let d = ManifestDiff::between(&one_check, &two_checks);
        assert_eq!(d.widenings().len(), 1, "{:?}", d.widenings());

        let mut no_endpoint = with_endpoint(&["run.read"], 0);
        no_endpoint.extensions.clear();
        let d = ManifestDiff::between(&with_endpoint(&["run.read"], 0), &no_endpoint);
        assert_eq!(
            d.endpoint_operations.removed,
            vec!["mcp/trigger_run".to_string()]
        );
        assert!(!d.widens(), "{:?}", d.widenings());
    }
    /// The audit's case (B13): a new version gives `mcp/tools_call` two more
    /// operations. The diff carries the old and new approval lines, and the
    /// step-up reason names what it may now also use, so the passkey prompt
    /// shows the new `may` list, not only the operation's name.
    #[test]
    fn a_changed_endpoint_operation_says_what_it_may_now_also_use() {
        let old = with_endpoint(&["run.read"], 0);
        let new = with_endpoint(&["run.read", "repo.dispatch", "run.cancel"], 0);
        let d = ManifestDiff::between(&old, &new);
        assert_eq!(
            d.widenings(),
            vec![
                "endpoint operation `mcp/trigger_run` may now also: repo.dispatch, run.cancel"
                    .to_string()
            ]
        );
        assert_eq!(
            d.endpoint_operations_changed,
            vec![ItemChange {
                name: "mcp/trigger_run".into(),
                old: "POST \"/method\"=\"tools/call\"; may run.read".into(),
                new: "POST \"/method\"=\"tools/call\"; may repo.dispatch, run.cancel, run.read"
                    .into(),
                what: "may now also: repo.dispatch, run.cancel".into(),
            }]
        );

        // Narrowed and widened at once: both are said.
        let swapped = with_endpoint(&["repo.dispatch"], 0);
        let d = ManifestDiff::between(&old, &swapped);
        assert_eq!(
            d.widenings(),
            vec![
                "endpoint operation `mcp/trigger_run` may now also: repo.dispatch; may no \
                 longer: run.read"
                    .to_string()
            ]
        );
    }

    /// A gate whose inputs changed says its interface before and after.
    #[test]
    fn a_changed_gate_says_its_interface_before_and_after() {
        let mut new = manifest();
        new.gates.get_mut("wait-live").unwrap().interface =
            serde_json::from_value(serde_json::json!({ "inputs": [
                { "name": "app", "type": "string" },
                { "name": "namespace", "type": "string" }
            ] }))
            .unwrap();
        let d = ManifestDiff::between(&manifest(), &new);
        assert_eq!(
            d.widenings(),
            vec![
                "changes gate `wait-live`: inputs app (string); outputs none → inputs app \
                 (string), namespace (string); outputs none"
                    .to_string()
            ]
        );
        assert_eq!(
            d.gates_changed[0].old,
            "Pass when live.: inputs app (string); outputs none"
        );
    }
}
