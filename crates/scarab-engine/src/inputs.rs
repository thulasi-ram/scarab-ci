//! What a step consumes from its needs: its input workspaces, the signature that
//! decides whether it re-runs, its cache key, and the steps a rerun invalidates.

use std::collections::{HashMap, HashSet};

use crate::{StepId, StepRun};

/// The dependencies a step actually consumes: its explicit `inputs:` subset when
/// declared, else all of its `needs` (implicit-by-default). `workspace_inputs`
/// and `input_signature` MUST resolve consumption through this one function, so
/// the workspace a step materializes and the signature that decides whether it
/// re-runs are always computed over *exactly* the same set (ADR-0007).
fn consumed<'a>(needs: &'a [StepId], inputs: Option<&'a [StepId]>) -> &'a [StepId] {
    inputs.unwrap_or(needs)
}

/// What each allowed failure of a Run consumed (ADR-0088), by step: the
/// result of [`consumed`] over its own `needs` and `inputs:`. An allowed
/// failure is a no-op for the workspace, so a step that consumes one receives
/// these in its place. Empty for a Run with no allowed failure, which
/// consumes exactly as before.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PassThrough(HashMap<StepId, Vec<StepId>>);

impl PassThrough {
    /// Record allowed failure `step`, with its `needs` and its explicit
    /// `inputs:` subset (`None`: all its needs).
    pub(crate) fn insert(&mut self, step: StepId, needs: &[StepId], inputs: Option<&[StepId]>) {
        self.0.insert(step, consumed(needs, inputs).to_vec());
    }

    /// Whether `step` is a recorded allowed failure.
    pub(crate) fn contains(&self, step: &StepId) -> bool {
        self.0.contains_key(step)
    }
}

/// The steps whose outputs a step consumes, in declared order: [`consumed`],
/// with each allowed failure in `through` replaced, recursively, by what it
/// consumed. A producer reached twice (`test` needs `clone` and `lint`, and
/// `lint` passes `clone` through) is kept at its LAST place: the merged
/// workspace is the same as with both copies, since the last root to hold a
/// path wins (ADR-0007), and it is fetched once.
///
/// `workspace_inputs`, `workspace_input_steps` and `input_signature` all go
/// through this function, which goes through [`consumed`].
pub(crate) fn consumed_steps(
    needs: &[StepId],
    inputs: Option<&[StepId]>,
    through: &PassThrough,
) -> Vec<StepId> {
    // `needs` is a DAG, so the expansion ends.
    fn expand(list: &[StepId], through: &PassThrough, out: &mut Vec<StepId>) {
        for step in list {
            match through.0.get(step) {
                Some(own) => expand(own, through, out),
                None => out.push(step.clone()),
            }
        }
    }
    let mut all = Vec::new();
    expand(consumed(needs, inputs), through, &mut all);
    // Keep each producer at its last place.
    let mut seen = HashSet::new();
    let mut kept: Vec<StepId> = all
        .into_iter()
        .rev()
        .filter(|s| seen.insert(s.clone()))
        .collect();
    kept.reverse();
    kept
}

/// Resolve a step's **input workspace** from its dependencies.
///
/// A step consumes its explicit `inputs:` subset when declared, else all of its
/// `needs` (implicit-by-default — ADR-0007, 0029). Returns those dependencies'
/// output snapshots (CAS merkle-root hashes), in dependency order, skipping any
/// that produced no workspace. `inputs = None` is the inherit-all default;
/// `Some(subset)` restricts the workspace to just the named needs. An allowed
/// failure is passed through ([`consumed_steps`]).
///
/// (The sibling `outputs:` per-path publishing selection is deliberately
/// unimplemented — see the CAS snapshot site and `docs/followups.md`.)
pub fn workspace_inputs(
    needs: &[StepId],
    inputs: Option<&[StepId]>,
    output_of: &HashMap<StepId, String>,
    through: &PassThrough,
) -> Vec<String> {
    workspace_input_steps(needs, inputs, output_of, through)
        .iter()
        .map(|n| {
            output_of
                .get(n)
                .cloned()
                .expect("workspace_input_steps filters on output presence")
        })
        .collect()
}

/// A Run-level root one Step receives (ADR 0096 §4): the tree that holds one
/// of the Run's file inputs at `path`. The scheduler fills
/// [`StepSpec::run_file_roots`](crate::StepSpec::run_file_roots) with these
/// at launch: for a Step written in the Pipeline file, each file input at
/// the path the Pipeline declares; for a Library Step, each file its own
/// `with:` binds, at the Library's path. The executor fetches them after
/// the Step's [`workspace_inputs`], so they win over upstream snapshots and
/// leave the root indices of those inputs unchanged.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileInputRoot {
    /// Where the file lands in the workspace: the `path:` of the file input
    /// the Pipeline declares, or of the Library input bound to it.
    pub path: String,
    /// The tree root that holds the file at `path`.
    pub root: String,
}

/// The steps behind [`workspace_inputs`], same filter, same order: the
/// consumed dependencies (via [`consumed_steps`]) that produced an output, so
/// the real producers, never an allowed failure passed through. This IS
/// the index space of the fetcher's `SCARAB_SNAPSHOT_ROOTS` — a consumed need
/// with no output contributes no root, so index ≠ needs-index — and the
/// mapping from a `ProvisioningReport`'s root indices back to step ids MUST
/// go through this one function (`workspace_inputs` itself is derived from
/// it), never a parallel derivation (ADR-0007's one-function rule on
/// `consumed`).
pub fn workspace_input_steps(
    needs: &[StepId],
    inputs: Option<&[StepId]>,
    output_of: &HashMap<StepId, String>,
    through: &PassThrough,
) -> Vec<StepId> {
    consumed_steps(needs, inputs, through)
        .into_iter()
        .filter(|n| output_of.contains_key(n))
        .collect()
}

/// The workspace each step of a Run has on record, read once: its output
/// snapshot root, or that its root is gone (git-bug 12831fc).
///
/// A root is gone when the step made a workspace, so it has a content
/// identity on record, and its root is not: retention's
/// `forget_workspace_root` clears a dangling root and keeps the identity. A
/// step with neither made no workspace (a gate, a Step that wrote nothing)
/// and is not gone. A row from before content identities has no identity
/// to go by, so its forgotten root reads as "made no workspace".
///
/// Launch fails a Step that consumes a gone root, and the rerun planner
/// widens to the step that made it, both through this one reading.
pub(crate) struct RecordedOutputs {
    roots: HashMap<StepId, String>,
    gone: HashSet<StepId>,
}

/// One step's entry in [`RecordedOutputs`].
pub(crate) enum Recorded<'a> {
    /// The snapshot root it made.
    Root(&'a str),
    /// It made a workspace whose root retention forgot.
    Gone,
}

impl RecordedOutputs {
    /// Read the record of every step in `steps`.
    pub(crate) async fn read(
        db: &dyn crate::Db,
        run: &crate::RunId,
        steps: &[StepRun],
    ) -> Result<Self, crate::DbError> {
        let mut roots = HashMap::new();
        let mut gone = HashSet::new();
        for s in steps {
            match db.step_output(run, &s.step).await? {
                Some(root) => {
                    roots.insert(s.step.clone(), root);
                }
                // `step_output_identity` falls back to the root, which is
                // NULL here, so `Some` is a recorded identity.
                None => {
                    if db.step_output_identity(run, &s.step).await?.is_some() {
                        gone.insert(s.step.clone());
                    }
                }
            }
        }
        Ok(Self { roots, gone })
    }

    /// The roots a step that consumes `needs` (or its explicit `inputs`)
    /// gets, and the steps behind them in the same order: [`workspace_inputs`]
    /// and [`workspace_input_steps`] over this record.
    pub(crate) fn inputs_of(
        &self,
        needs: &[StepId],
        inputs: Option<&[StepId]>,
        through: &PassThrough,
    ) -> (Vec<String>, Vec<StepId>) {
        (
            workspace_inputs(needs, inputs, &self.roots, through),
            workspace_input_steps(needs, inputs, &self.roots, through),
        )
    }

    /// What `step` has on record: its root, that its root is gone, or
    /// nothing (it made no workspace).
    pub(crate) fn of(&self, step: &StepId) -> Option<Recorded<'_>> {
        match self.roots.get(step) {
            Some(root) => Some(Recorded::Root(root)),
            None if self.gone.contains(step) => Some(Recorded::Gone),
            None => None,
        }
    }

    /// The steps of `consumed` whose root is gone, in `consumed`'s order.
    pub(crate) fn gone_of(&self, consumed: &[StepId]) -> Vec<StepId> {
        consumed
            .iter()
            .filter(|s| self.gone.contains(*s))
            .cloned()
            .collect()
    }
}

/// Fold the **cache key** (ADR-0065 s1): sha256 over the project, the Run's
/// cache `scope` ([`CacheScope`](crate::CacheScope)) and the sorted `(key-file path, blob hash)`
/// pairs, length-prefixed so no crafted path/hash pair can collide with
/// another encoding. The blob hashes come
/// from the input snapshots' tree entries (no content reads) — resolved by
/// the caller through the merged input roots, last-overlay-wins. Deterministic
/// by construction, so launch and settle agree on the key without persisting
/// it: the same inputs always fold the same key.
pub fn cache_key(project: &str, scope: &str, resolved: &[(String, String)]) -> String {
    use sha2::{Digest, Sha256};
    let mut pairs: Vec<&(String, String)> = resolved.iter().collect();
    pairs.sort();
    let mut hasher = Sha256::new();
    hasher.update(format!("{}:{}\n", project.len(), project));
    hasher.update(format!("{}:{}\n", scope.len(), scope));
    for (path, blob) in pairs {
        hasher.update(format!(
            "{}:{}\n{}:{}\n",
            path.len(),
            path,
            blob.len(),
            blob
        ));
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

/// A deterministic signature of the workspace a step will consume: the output
/// snapshots of the dependencies it consumes (its explicit `inputs:` subset, or
/// all `needs` — resolved identically to [`workspace_inputs`]), in **declared
/// order**. Two runs of a step with the same upstream outputs *in the same
/// order* produce the same signature — the basis for restart skip-if-unchanged
/// (ADR-0027). A consumed need that has produced no output contributes an empty
/// slot, so "an upstream that gained/lost an output" also changes the signature.
/// Because the subset is resolved the same way as the materialized workspace,
/// the signature covers *exactly* the inputs the step consumes: a change in a
/// need it does not consume does not force a re-run (ADR-0007). An allowed
/// failure is passed through here too ([`consumed_steps`]), so the signature
/// names the producers the workspace comes from.
///
/// **Order-sensitive on purpose** (ticket 2e1a458; `v2:`). The value this
/// stands for — the fan-in-merged workspace — IS order-dependent: the last
/// root in declared order wins a collision (ADR-0007 amendment 2026-08-26),
/// so reordering `needs:`/`inputs:` can change the step's bytes and must
/// change what "unchanged" means. v1 sorted the parts; that was unreachable
/// as a bug only because the comparison scope was one run's pinned IR — a
/// property of the caller, not of this function, and a landmine for any
/// future cross-IR comparison. The `v2:` prefix makes the format bump
/// deliberate: on upgrade every stored v1 signature compares unequal (one
/// conservative re-run, uniformly), rather than v1-equals-v2 exactly for
/// runs whose needs happened to be alphabetical. The column is opaque TEXT
/// compared for equality, so no migration; a wrong skip is impossible in
/// either direction.
pub fn input_signature(
    needs: &[StepId],
    inputs: Option<&[StepId]>,
    output_of: &HashMap<StepId, String>,
    through: &PassThrough,
) -> String {
    let parts: Vec<String> = consumed_steps(needs, inputs, through)
        .iter()
        .map(|n| {
            format!(
                "{}={}",
                n.0,
                output_of.get(n).map(|s| s.as_str()).unwrap_or("")
            )
        })
        .collect();
    format!("v2:{}", parts.join(";"))
}

/// `signature` ([`input_signature`]) with the allowed failures upstream of
/// `step` through `needs`, at any depth, appended when there are any. A
/// Step can read their status (`run.steps.<id>.status`, ADR-0088) while its
/// workspace stays the same, so a status that changes must change what
/// "unchanged" means. With none, the signature is as before.
pub(crate) fn with_upstream_allowed_failures(
    signature: String,
    step: &StepRun,
    steps: &[StepRun],
) -> String {
    let by_id: HashMap<&StepId, &StepRun> = steps.iter().map(|s| (&s.step, s)).collect();
    let mut seen = HashSet::new();
    let mut stack: Vec<&StepId> = step.needs.iter().collect();
    let mut allowed = Vec::new();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(up) = by_id.get(id) else { continue };
        if up.is_allowed_failure() {
            allowed.push(id.0.as_str());
        }
        stack.extend(up.needs.iter());
    }
    if allowed.is_empty() {
        return signature;
    }
    allowed.sort_unstable();
    format!("{signature}|allowed-failures={}", allowed.join(","))
}

/// The set of steps invalidated by restarting `target`: `target` itself plus
/// every step that (transitively) `needs` it. Computed by reverse reachability
/// over the DAG edges — so smart restart re-runs the target and its descendants,
/// leaving siblings and ancestors intact (ADR-0027).
pub fn invalidation_set(target: &StepId, steps: &[StepRun]) -> std::collections::HashSet<StepId> {
    let mut invalid = std::collections::HashSet::new();
    invalid.insert(target.clone());
    // Fixpoint: a step joins the set once any of its needs is in the set.
    let mut changed = true;
    while changed {
        changed = false;
        for s in steps {
            if !invalid.contains(&s.step) && s.needs.iter().any(|n| invalid.contains(n)) {
                invalid.insert(s.step.clone());
                changed = true;
            }
        }
    }
    invalid
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RunId;
    use std::collections::HashMap;

    #[test]
    fn workspace_inputs_inherit_needs_outputs_in_order() {
        let outputs = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        let needs = vec![StepId("a".into()), StepId("b".into())];
        // `None` = implicit-by-default: inherit every need's output workspace.
        assert_eq!(
            workspace_inputs(&needs, None, &outputs, &PassThrough::default()),
            vec!["hash-a", "hash-b"]
        );
    }

    #[test]
    fn workspace_inputs_skip_needs_that_produced_nothing() {
        // `b` never produced a workspace → it contributes no input.
        let outputs = HashMap::from([(StepId("a".into()), "hash-a".to_string())]);
        let needs = vec![StepId("a".into()), StepId("b".into())];
        assert_eq!(
            workspace_inputs(&needs, None, &outputs, &PassThrough::default()),
            vec!["hash-a"]
        );
    }

    #[test]
    fn workspace_inputs_explicit_subset_selects_only_named_needs() {
        // D needs [a, b] but declares `inputs: [b]` — only B's output workspace
        // flows in, in declared order, and A's is excluded.
        let outputs = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        let needs = vec![StepId("a".into()), StepId("b".into())];
        let inputs = vec![StepId("b".into())];
        assert_eq!(
            workspace_inputs(&needs, Some(&inputs), &outputs, &PassThrough::default()),
            vec!["hash-b"],
            "explicit inputs: [b] excludes A's workspace"
        );
    }

    #[test]
    fn workspace_inputs_explicit_subset_preserves_order_and_skips_empty() {
        // Declared order is honored (c before a), and a selected need that
        // produced nothing is skipped — same skip-empty rule as the None path.
        let outputs = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("c".into()), "hash-c".to_string()),
        ]);
        let needs = vec![StepId("a".into()), StepId("b".into()), StepId("c".into())];
        let inputs = vec![StepId("c".into()), StepId("b".into()), StepId("a".into())];
        assert_eq!(
            workspace_inputs(&needs, Some(&inputs), &outputs, &PassThrough::default()),
            vec!["hash-c", "hash-a"],
            "c then a in declared order; b skipped (no output)"
        );
    }

    /// `workspace_input_steps` IS the index space of the fetcher's root list
    /// (ticket 2e1a458): consumed needs that produced an output, in declared
    /// order — so root index ≠ needs index whenever a need produced nothing.
    /// The collision event's index→StepId mapping goes through this one
    /// function; this pins the filter it must reproduce.
    #[test]
    fn workspace_input_steps_is_the_root_index_space() {
        // `a` produced nothing: the root list is [b, c], so index 0 is B —
        // NOT a. Mapping through the needs list instead of through this
        // function would misattribute every collision.
        let outputs = HashMap::from([
            (StepId("b".into()), "hash-b".to_string()),
            (StepId("c".into()), "hash-c".to_string()),
        ]);
        let needs = vec![StepId("a".into()), StepId("b".into()), StepId("c".into())];
        assert_eq!(
            workspace_input_steps(&needs, None, &outputs, &PassThrough::default()),
            vec![StepId("b".into()), StepId("c".into())]
        );
        // And `workspace_inputs` is DERIVED from it (one function, ADR-0007):
        // same filter, same order, hashes instead of ids.
        assert_eq!(
            workspace_inputs(&needs, None, &outputs, &PassThrough::default()),
            vec!["hash-b", "hash-c"]
        );
        // Explicit `inputs:` resolves through the same filter.
        let inputs = vec![StepId("c".into()), StepId("a".into())];
        assert_eq!(
            workspace_input_steps(&needs, Some(&inputs), &outputs, &PassThrough::default()),
            vec![StepId("c".into())]
        );
    }

    /// FLIPPED from `input_signature_is_stable_and_order_independent`
    /// (ticket 2e1a458): the signature stands for the fan-in-merged
    /// workspace, and that value is order-dependent (last declared root wins
    /// a collision, ADR-0007) — so reordering the declaration MUST change
    /// the signature. Same order stays stable (that is what skip-if-
    /// unchanged compares), and the `v2:` prefix pins the deliberate format
    /// bump (uniform invalidation on upgrade — never coincidental
    /// v1-equals-v2 for alphabetical needs).
    #[test]
    fn input_signature_is_order_sensitive_and_stable() {
        let outputs = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        let ab = input_signature(
            &[StepId("a".into()), StepId("b".into())],
            None,
            &outputs,
            &PassThrough::default(),
        );
        let ba = input_signature(
            &[StepId("b".into()), StepId("a".into())],
            None,
            &outputs,
            &PassThrough::default(),
        );
        assert_ne!(
            ab, ba,
            "order determines the merged bytes, so it is part of what \
             'unchanged' means"
        );
        // Same order ⇒ stable: the signature is a pure function of the
        // declared order and the outputs.
        assert_eq!(
            ab,
            input_signature(
                &[StepId("a".into()), StepId("b".into())],
                None,
                &outputs,
                &PassThrough::default()
            )
        );
        // The deliberate format bump: v1 (sorted, unprefixed) can never
        // equal v2 by coincidence.
        assert!(ab.starts_with("v2:"), "{ab}");

        // A changed upstream output changes the signature (→ cascade on rerun).
        let changed = HashMap::from([
            (StepId("a".into()), "hash-a2".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        assert_ne!(
            ab,
            input_signature(
                &[StepId("a".into()), StepId("b".into())],
                None,
                &changed,
                &PassThrough::default()
            )
        );

        // A need that produced no output contributes an empty slot, so gaining an
        // output also changes the signature.
        let missing = HashMap::from([(StepId("b".into()), "hash-b".to_string())]);
        assert_ne!(
            ab,
            input_signature(
                &[StepId("a".into()), StepId("b".into())],
                None,
                &missing,
                &PassThrough::default()
            )
        );
    }

    #[test]
    fn input_signature_reflects_only_selected_inputs() {
        let needs = [StepId("a".into()), StepId("b".into())];
        // A step declaring `inputs: [b]` signs over B only — its signature is
        // computed over exactly the selected subset (ADR-0007), so it is
        // independent of A's output entirely.
        let base = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        let selected = [StepId("b".into())];
        let sig = input_signature(&needs, Some(&selected), &base, &PassThrough::default());

        // Change A's output: a signature over `inputs: [b]` MUST NOT move.
        let a_changed = HashMap::from([
            (StepId("a".into()), "hash-a2".to_string()),
            (StepId("b".into()), "hash-b".to_string()),
        ]);
        assert_eq!(
            sig,
            input_signature(&needs, Some(&selected), &a_changed, &PassThrough::default()),
            "a need outside the `inputs:` subset must not affect the signature"
        );

        // Change B's output: the signature MUST move (B is consumed).
        let b_changed = HashMap::from([
            (StepId("a".into()), "hash-a".to_string()),
            (StepId("b".into()), "hash-b2".to_string()),
        ]);
        assert_ne!(
            sig,
            input_signature(&needs, Some(&selected), &b_changed, &PassThrough::default()),
            "a change in the consumed input must change the signature"
        );

        // And the subset signature differs from the inherit-all signature.
        assert_ne!(
            sig,
            input_signature(&needs, None, &base, &PassThrough::default()),
            "signing over [b] differs from signing over all needs"
        );
    }

    fn ids(v: &[&str]) -> Vec<StepId> {
        v.iter().map(|s| StepId((*s).into())).collect()
    }

    /// In `clone -> lint -> test` with `lint` an allowed failure,
    /// `test` receives `clone`'s snapshot in `lint`'s place, and a stale
    /// output recorded for `lint` (from an earlier Take) is never read.
    #[test]
    fn an_allowed_failure_passes_its_own_inputs_through() {
        let outputs = HashMap::from([
            (StepId("clone".into()), "hash-clone".to_string()),
            (StepId("lint".into()), "stale-lint".to_string()),
        ]);
        let mut through = PassThrough::default();
        through.insert(StepId("lint".into()), &ids(&["clone"]), None);
        let needs = ids(&["lint"]);
        assert_eq!(
            workspace_input_steps(&needs, None, &outputs, &through),
            ids(&["clone"]),
            "the real producer, so a collision index maps to it"
        );
        assert_eq!(
            workspace_inputs(&needs, None, &outputs, &through),
            vec!["hash-clone"]
        );
        assert_eq!(
            input_signature(&needs, None, &outputs, &through),
            "v2:clone=hash-clone"
        );
        // Without the pass-through the old rule would hand `test` lint's
        // stale output.
        assert_eq!(
            workspace_inputs(&needs, None, &outputs, &PassThrough::default()),
            vec!["stale-lint"]
        );
    }

    /// Nested allowed failures expand recursively, in declared order, and a
    /// producer reached twice keeps its last place (merge-equivalent to both
    /// copies). An allowed failure with `inputs: []` contributes nothing.
    #[test]
    fn pass_through_is_recursive_ordered_and_keeps_the_last_copy() {
        let mut through = PassThrough::default();
        // lint consumes clone; fmt (allowed) consumes lint (allowed) and gen.
        through.insert(StepId("lint".into()), &ids(&["clone"]), None);
        through.insert(StepId("fmt".into()), &ids(&["lint", "gen"]), None);
        through.insert(StepId("notify".into()), &ids(&["clone"]), Some(&[]));
        assert_eq!(
            consumed_steps(&ids(&["fmt", "other"]), None, &through),
            ids(&["clone", "gen", "other"])
        );
        // test needs clone and lint; lint passes clone through: one copy, at
        // lint's place.
        assert_eq!(
            consumed_steps(&ids(&["clone", "x", "lint"]), None, &through),
            ids(&["x", "clone"])
        );
        assert_eq!(
            consumed_steps(&ids(&["notify", "x"]), None, &through),
            ids(&["x"])
        );
        // An explicit `inputs:` subset is expanded the same way.
        assert_eq!(
            consumed_steps(&ids(&["lint", "x"]), Some(&ids(&["lint"])), &through),
            ids(&["clone"])
        );
    }

    /// Diamond: A -> {B, C} -> D. Rerunning B invalidates B and its descendant
    /// D, but not its sibling C nor its ancestor A.
    #[test]
    fn invalidation_set_is_target_plus_transitive_dependents() {
        fn step(id: &str, needs: &[&str]) -> StepRun {
            let mut s = StepRun::new(RunId("r".into()), StepId(id.into()));
            s.needs = needs.iter().map(|n| StepId((*n).into())).collect();
            s
        }
        let steps = vec![
            step("A", &[]),
            step("B", &["A"]),
            step("C", &["A"]),
            step("D", &["B", "C"]),
        ];
        let invalid = invalidation_set(&StepId("B".into()), &steps);
        assert_eq!(invalid.len(), 2);
        assert!(invalid.contains(&StepId("B".into())));
        assert!(invalid.contains(&StepId("D".into())));
        assert!(!invalid.contains(&StepId("A".into())), "ancestor untouched");
        assert!(!invalid.contains(&StepId("C".into())), "sibling untouched");
    }
}
