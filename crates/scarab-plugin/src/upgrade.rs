//! What an upgrade changes (ADR-0072 §10): the installed manifest against
//! the one an admin read for the upgrade, item by item.
//!
//! A manifest that is **wider** than the installed one is governed like an
//! install. (So is any new image digest, whatever the manifest: a new digest
//! is new code. [`ManifestDiff::upgrade`] adds that check on the image to the
//! diff; only a same-or-narrower manifest on the installed digest is exempt.) Wider
//! means
//! the new manifest asks for something the installed one did not: a
//! capability, a connection slot, an auth scheme on a slot, a read rule, or a
//! gate (a gate whose definition changed counts as added), an endpoint
//! operation (one whose match, `may` or writes changed counts as added:
//! ADR-0086 §1), a UI contribution (one whose entry or height changed counts
//! as added), a link slot, or it stops naming the image repository it named,
//! or names another. A link slot is wider because the first base URL set on
//! a slot that was never set needs no passkey: an upgrade that adds one is
//! where that slot is asked about. Removing anything and adding a config key
//! are not wider: a config value is set by the admin, never by the plugin.
//! Neither is changing a link slot's description or prefill: its binding is
//! kept as it was. The server decides this from the two manifests it holds,
//! never from what a client says.

use crate::{image_repository, LinkSlot, PluginCapability, PluginInstallation, PluginManifest};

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
    /// Endpoint operations by `<path>/<operation>`, each compared as its
    /// whole definition in canonical JSON (`may` sorted): one whose match,
    /// `may` or writes changed is in both `removed` and `added`.
    pub endpoint_operations: SetDiff<String>,
    /// UI contributions by point (`step_panel`), each compared whole: one
    /// whose entry, tier or height changed is in both `removed` and `added`.
    pub ui: SetDiff<String>,
    /// Link slot names. `added` widens: the first base URL set on a slot
    /// that was never set needs no passkey, so the upgrade that adds the
    /// slot is asked about instead. `removed` does not: a slot in it loses
    /// its binding when the upgrade applies, and keeps its last base URL.
    pub links: SetDiff<String>,
    /// Link slots in both manifests whose description or
    /// `prefill_from_connection` changed: kept, with their binding.
    pub links_changed: Vec<LinkSlotChange>,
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
        let points = |xs: Vec<crate::PluginUiContribution>| {
            xs.into_iter()
                .map(|c| c.point.as_str().to_string())
                .collect::<Vec<_>>()
        };
        Self {
            capabilities: SetDiff::of(&old.capabilities, &new.capabilities),
            connections: SetDiff::of(&slots(old), &slots(new)),
            auth_schemes: SetDiff::of(&schemes(old), &schemes(new)),
            read_rules: SetDiff::of(&rules(old), &rules(new)),
            config_keys: SetDiff::of(&old.config_keys, &new.config_keys),
            gates: SetDiff {
                added: names(gates.added),
                removed: names(gates.removed),
                unchanged: names(gates.unchanged),
            },
            image: SetDiff::of(&image(old), &image(new)),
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
        for s in &self.auth_schemes.added {
            out.push(format!("adds auth scheme `{s}`"));
        }
        for r in &self.read_rules.added {
            out.push(format!("adds read rule `{r}`"));
        }
        for g in &self.gates.added {
            if self.gates.removed.contains(g) {
                out.push(format!("changes gate `{g}`"));
            } else {
                out.push(format!("adds gate `{g}`"));
            }
        }
        // An endpoint operation is one approval: a new one, or any change to
        // one, is asked about again (ADR-0086 §1).
        for name in &self.endpoint_operations.added {
            if self.endpoint_operations.removed.contains(name) {
                out.push(format!("changes endpoint operation `{name}`"));
            } else {
                out.push(format!("adds endpoint operation `{name}`"));
            }
        }
        // A page at a new place, or another page at one, is shown to every
        // viewer of a Run: asked about again.
        for point in &self.ui.added {
            if self.ui.removed.contains(point) {
                out.push(format!("changes UI at `{point}`"));
            } else {
                out.push(format!("adds UI at `{point}`"));
            }
        }
        // A new link slot's first base URL is set with no passkey, so the
        // upgrade that adds the slot is where it is asked about.
        for s in &self.links.added {
            out.push(format!("adds link slot `{s}`"));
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
                "adds gate `wait-synced`",
            ),
            (
                Box::new(|m| m.gates.get_mut("wait-live").unwrap().description = "x".into()),
                "changes gate `wait-live`",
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

    /// Link slots are named in the diff. Only an added slot widens: its
    /// first base URL is set with no passkey. A removed slot and a slot
    /// whose description changed do not; the changed one is kept, with its
    /// old and new description.
    #[test]
    fn only_an_added_link_slot_widens() {
        let slot = |d: &str| crate::LinkSlot {
            description: d.into(),
            prefill_from_connection: None,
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
            vec!["changes UI at `step_panel`".to_string()]
        );

        let mut none = old.clone();
        none.ui.clear();
        none.capabilities
            .retain(|c| *c != PluginCapability::ContributeUi);
        let d = ManifestDiff::between(&old, &none);
        assert_eq!(d.ui.removed, vec!["step_panel".to_string()]);
        assert!(!d.widens(), "{:?}", d.widenings());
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

        for new in [
            with_endpoint(&["run.read", "repo.dispatch", "step.rerun"], 1),
            with_endpoint(&["run.read", "repo.dispatch"], 2),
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
            assert_eq!(
                d.widenings(),
                vec!["changes endpoint operation `mcp/trigger_run`".to_string()]
            );
        }

        let d = ManifestDiff::between(&manifest(), &old);
        assert!(d
            .widenings()
            .contains(&"adds endpoint operation `mcp/trigger_run`".to_string()));
    }

    /// [`with_endpoint`] with `trigger_run`'s JSON checks replaced by `json`.
    fn with_checks(json: serde_json::Value) -> PluginManifest {
        let mut m = with_endpoint(&["run.read"], 0);
        let op = m.extensions[0]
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
        for (old, new) in [(&two_checks, &one_check), (&one_check, &two_checks)] {
            let d = ManifestDiff::between(old, new);
            assert_eq!(
                d.widenings(),
                vec!["changes endpoint operation `mcp/trigger_run`".to_string()]
            );
        }

        let mut no_endpoint = with_endpoint(&["run.read"], 0);
        no_endpoint.extensions.clear();
        let d = ManifestDiff::between(&with_endpoint(&["run.read"], 0), &no_endpoint);
        assert_eq!(
            d.endpoint_operations.removed,
            vec!["mcp/trigger_run".to_string()]
        );
        assert!(!d.widens(), "{:?}", d.widenings());
    }
}
