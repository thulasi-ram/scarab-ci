//! Rerun and Retry: planning which steps a request re-arms, and committing the re-arm.

use super::gates::{
    fork_run_approval_gate_ids, open_gate_attempt, supersede_gate_attempt, NeedsGraph,
};
use super::run_status::{ensure_creation_finished, reopen};
use super::*;

/// One expired input on a rerun: the Workspace Snapshot `consumer` would have
/// materialised, the step that `produced` it, and the merkle `root` the store no
/// longer holds (ADR-0061 s5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpiredInput {
    /// The step whose input workspace is incomplete.
    pub consumer: StepId,
    /// The upstream step that produced the missing snapshot — the step the rerun
    /// is widened to include, so the data comes back.
    pub produced_by: StepId,
    /// The CAS merkle root that is gone.
    pub root: String,
}

/// WHY one step is in a [`RerunPlan`] (git-bug 4afaa3e: the affordance names
/// the whole cascade, and each member's membership must be attributable —
/// derived HERE so the preview, the executed plan and the record can never
/// disagree about semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanReason {
    /// The step the human pointed at — always re-runs.
    Target,
    /// A transitive descendant of the target (ADR-0027 smart invalidation).
    Cascade,
    /// Dragged in upstream because its output Workspace Snapshot is gone
    /// (ADR-0061 s5) — it re-runs to regenerate data, not because it changed.
    Regenerate,
    /// A descendant of a [`Regenerate`](PlanReason::Regenerate) root that the
    /// target's own cascade did not already contain.
    RegenerateCascade,
    /// A Rerun in a Run of fork code (ADR-0086 §9): the Fork Run approval
    /// gate, which waits for a release again, or a Step between it
    /// and the target's cascade, which re-arms so the cascade waits behind the
    /// gate through its `needs`. Such a Step skips when its inputs are
    /// unchanged. A Retry re-arms none of these.
    ForkRunApproval,
}

/// One member of a [`RerunPlan`], with its WHY — the per-step disclosure the
/// confirm affordance renders (git-bug 4afaa3e).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedStep {
    /// The step that re-runs (or re-arms — a gate pauses instead of running).
    pub step: StepId,
    /// Why it is in the set.
    pub reason: PlanReason,
    /// The in-set step this one is here BECAUSE OF: the cascade parent for
    /// `Cascade`/`RegenerateCascade` (multi-parent members attribute to the
    /// minimum in-set `need` by id — deterministic), the consumer whose input
    /// expired for `Regenerate`, the target for `ForkRunApproval`. `None`
    /// only for the target.
    pub because_of: Option<StepId>,
    /// This member is a gate (ADR-0008): re-arming it pauses the run for a
    /// decision — the copy must say "pauses for approval at X", never claim it
    /// will run.
    pub is_gate: bool,
}

/// What a rerun/retry of a target will actually execute — resolved *before*
/// anything is re-armed, so a widened scope can be shown to a human before they
/// confirm it (ADR-0027: smart never means mysterious).
///
/// Produced by [`plan_rerun`] (read-only dry run) and returned by
/// [`rerun_step_widened`] / [`retry_step_widened`] (what was done).
///
/// Retention expiry now actually deletes committed packs (ADR-0065/0067,
/// git-bug 6499fb1), so this is real product surface, not an edge case: a
/// rerun of a retention-expired run must re-derive its ancestors through this
/// widening or fail loudly on reads — never silently succeed against missing
/// snapshots (git-bug 4afaa3e).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerunPlan {
    /// The step the human targeted.
    pub target: StepId,
    /// Every step that will re-execute, sorted — the invalidation set
    /// (`target` + transitive descendants, ADR-0027) **after** any widening.
    pub invalidated: Vec<StepId>,
    /// The subset of `invalidated` that is there only because a Workspace
    /// Snapshot expired (ADR-0061 s5) — upstream steps dragged in to regenerate
    /// data, plus their own descendants. Empty on an ordinary rerun.
    pub widened: Vec<StepId>,
    /// The expired snapshots that caused the widening, in discovery order.
    pub expired: Vec<ExpiredInput>,
    /// The steps the widened run effectively **starts from**: members of
    /// `invalidated` with no dependency inside `invalidated`. On an ordinary
    /// rerun that is just `[target]`; when inputs expired all the way back it is
    /// the `clone` step (ADR-0045) — which is exactly the phrase the rerun
    /// affordance must say out loud.
    pub starts_from: Vec<StepId>,
    /// The same set as `invalidated`, **execution-ordered** (topological over
    /// `needs` restricted to the set, ties broken by step id) and carrying each
    /// member's WHY (git-bug 4afaa3e).
    ///
    /// This list exists only in the plan itself (the GET preview and the POST
    /// 202 body); the recorded `RunRerunRequested`/`StepRetryRequested` events
    /// deliberately carry the compact `invalidated`+`widened` form and NOT the
    /// reasons. They are *mostly* re-derivable from that form plus the DAG —
    /// but not entirely: a `Regenerate` root's `because_of` (the consumer whose
    /// expired input dragged it in) comes from the oracle probes at plan time
    /// and cannot be reconstructed from the event later. Enriching the event
    /// payload is an open owner decision, not an accident of this field.
    pub steps: Vec<PlannedStep>,
}

impl RerunPlan {
    /// Did expired Workspace Snapshots widen this rerun beyond what the human
    /// pointed at?
    pub fn is_widened(&self) -> bool {
        !self.widened.is_empty()
    }
}

/// Resolve, **without mutating anything**, what a rerun of `target` would
/// execute — the preview behind the rerun affordance (ADR-0061 s5).
///
/// Pass the [`WorkspaceSnapshots`] oracle to get the widened answer; pass `None`
/// for the plain invalidation set. `StepNotFound` for an unknown target; unlike
/// [`rerun_step`] this does **not** reject on an unsatisfied prerequisite,
/// because a preview of a blocked rerun is still a useful thing to render (the
/// UI already knows the prerequisite rule and the POST still enforces it).
///
/// It plans a Rerun: in a Run with a Fork Run approval gate the plan holds the [`PlanReason::ForkRunApproval`] members, which a Retry
/// leaves out, so a client previewing a Retry drops them.
pub async fn plan_rerun(
    db: &dyn Db,
    snapshots: Option<&dyn WorkspaceSnapshots>,
    run: &RunId,
    target: &StepId,
) -> Result<RerunPlan, RerunError> {
    let steps = db.steps_of_run(run).await?;
    if !steps.iter().any(|s| &s.step == target) {
        return Err(RerunError::StepNotFound(target.clone()));
    }
    plan_rerun_over(db, snapshots, run, target, &steps, true).await
}

/// What a Rerun re-arms besides `base` (the target's cascade, widened for
/// expired snapshots) in a Run of fork code (ADR-0086 §9): each of `gates`
/// (the Run's Fork Run approval gates) that is upstream of a member of
/// `base`, and every Step
/// that is both downstream of such a gate and upstream of a member of
/// `base`. Re-armed with the cascade, those Steps put the gate back in front
/// of it through `needs`, so nothing of the cascade starts, and the scheduler
/// holds every shared service of the new Take, until the gate is released
/// again. A release covers the Take it was given in, not the next one.
/// Empty when no gate is upstream of `base`.
fn fork_run_approval_rearm(
    gates: &[StepId],
    base: &std::collections::HashSet<StepId>,
    steps: &[StepRun],
) -> std::collections::HashSet<StepId> {
    let by_id: HashMap<&StepId, &StepRun> = steps.iter().map(|s| (&s.step, s)).collect();
    // Every Step upstream of a member of `base`, `base` left out.
    let mut upstream: std::collections::HashSet<StepId> = std::collections::HashSet::new();
    let mut stack: Vec<&StepId> = steps
        .iter()
        .filter(|s| base.contains(&s.step))
        .flat_map(|s| s.needs.iter())
        .collect();
    while let Some(id) = stack.pop() {
        if base.contains(id) || !upstream.insert(id.clone()) {
            continue;
        }
        if let Some(s) = by_id.get(id) {
            stack.extend(s.needs.iter());
        }
    }
    let mut rearm = std::collections::HashSet::new();
    for gate in gates.iter().filter(|g| upstream.contains(*g)) {
        let below = crate::invalidation_set(gate, steps);
        rearm.extend(upstream.iter().filter(|s| below.contains(*s)).cloned());
    }
    rearm
}

/// [`plan_rerun`] over an already-read step snapshot (the rerun path has one in
/// hand and must not re-read it — the plan it records has to describe the same
/// instant its prerequisite check ran against). `rearm_fork_gates`: a Rerun,
/// which re-arms a released Fork Run approval gate in front of the target's
/// cascade ([`fork_run_approval_rearm`]); a Retry stays in its Take and does
/// not.
async fn plan_rerun_over(
    db: &dyn Db,
    snapshots: Option<&dyn WorkspaceSnapshots>,
    run: &RunId,
    target: &StepId,
    steps: &[StepRun],
    rearm_fork_gates: bool,
) -> Result<RerunPlan, RerunError> {
    let base = crate::invalidation_set(target, steps);
    let mut invalid = base.clone();
    let mut expired: Vec<ExpiredInput> = Vec::new();

    if let Some(oracle) = snapshots {
        // The consumption sets and recorded output snapshots, read once. Both are
        // the *same* resolutions the launch path uses (`workspace_inputs` over the
        // explicit `inputs:` subset, else all `needs`), so what the plan reasons
        // about is exactly what a Step would try to materialise (ADR-0007).
        let mut consumed_of: HashMap<StepId, Vec<StepId>> = HashMap::new();
        let mut output_of: HashMap<StepId, String> = HashMap::new();
        for s in steps {
            let explicit = db.step_inputs(run, &s.step).await?;
            consumed_of.insert(s.step.clone(), explicit.unwrap_or_else(|| s.needs.clone()));
            if let Some(o) = db.step_output(run, &s.step).await? {
                output_of.insert(s.step.clone(), o);
            }
        }

        // Fixpoint. For the current set, look at its BOUNDARY — the producers it
        // consumes that are NOT themselves re-running, and whose recorded snapshot
        // must therefore still exist. A proven-absent snapshot makes its producer a
        // new invalidation root, and re-running a producer cascades to ALL of its
        // descendants, so widening reuses `invalidation_set` rather than poking
        // members in one at a time (ADR-0027 owns what a re-execution drags with
        // it; this only changes where it starts). Monotone over a finite DAG, so it
        // terminates — in the limit at `clone`, which consumes nothing.
        let mut present: HashMap<String, bool> = HashMap::new();
        loop {
            let mut new_roots: Vec<StepId> = Vec::new();
            let mut boundary: Vec<(StepId, StepId, String)> = Vec::new();
            for s in steps {
                if !invalid.contains(&s.step) {
                    continue;
                }
                for p in consumed_of.get(&s.step).into_iter().flatten() {
                    if invalid.contains(p) {
                        continue; // producer re-runs too — its old snapshot is moot
                    }
                    if let Some(root) = output_of.get(p) {
                        boundary.push((s.step.clone(), p.clone(), root.clone()));
                    }
                }
            }
            // Deterministic order, so the recorded plan and the reported diagnostic
            // do not depend on map iteration order.
            boundary.sort_by(|a, b| (&a.0 .0, &a.1 .0, &a.2).cmp(&(&b.0 .0, &b.1 .0, &b.2)));
            boundary.dedup();
            for (consumer, producer, root) in boundary {
                let ok = match present.get(&root) {
                    Some(ok) => *ok,
                    None => {
                        let ok = oracle.snapshot_present(&root).await;
                        present.insert(root.clone(), ok);
                        ok
                    }
                };
                if !ok && !new_roots.contains(&producer) {
                    expired.push(ExpiredInput {
                        consumer,
                        produced_by: producer.clone(),
                        root,
                    });
                    new_roots.push(producer);
                }
            }
            if new_roots.is_empty() {
                break;
            }
            for r in &new_roots {
                for s in crate::invalidation_set(r, steps) {
                    invalid.insert(s);
                }
            }
        }
    }

    // The widened set: the cascade, plus what expired snapshots dragged in.
    let mut widened: Vec<StepId> = invalid.difference(&base).cloned().collect();
    widened.sort_by(|a, b| a.0.cmp(&b.0));

    // ADR-0086 §9: then the Fork Run approval gates, against the widened set,
    // so a producer whose snapshot expired is a Regenerate root (it re-runs,
    // its signature cleared) and never a Step that skips and carries the dead
    // snapshot forward. Every Fork Run approval gate re-arms, whatever its
    // status: one left `Pending` by a Rerun that failed partway still puts the
    // path back in front of the cascade, so the target never runs while the
    // gate waits.
    let run_fork_gates = match db.run_ir(run).await? {
        Some(ir) => fork_run_approval_gate_ids(&ir),
        None => Vec::new(),
    };
    let fork_gates = if rearm_fork_gates {
        run_fork_gates.clone()
    } else {
        Vec::new()
    };
    // In a Run with a Fork Run approval gate neither a Rerun nor a Retry
    // evaluates `when:`, so each leaves alone every Step its `when:` skipped
    // at creation and every Step skipped only because it is behind one: they
    // stay Skipped, as in the first Take, whether they are in the target's
    // cascade or on the path to it, and whatever the status of their needs.
    // The target itself is re-armed (a `when:`-excluded target is refused
    // before this); behind a Step that stays Skipped, the scheduler skips it
    // again, and it re-arms no gate: the gate re-arms only in front of a Step
    // that can run. A Run without such a gate re-arms as before. Only a
    // `Skipped` Step can stay Skipped, so with none the journal is not read.
    let stays_skipped =
        if run_fork_gates.is_empty() || !steps.iter().any(|s| s.status == StepStatus::Skipped) {
            std::collections::HashSet::new()
        } else {
            skipped_by_when(steps, &when_excluded(&db.events(run).await?))
        };
    invalid.retain(|s| s == target || !stays_skipped.contains(s));
    widened.retain(|s| invalid.contains(s));
    let behind_skipped: std::collections::HashSet<StepId> = stays_skipped
        .iter()
        .flat_map(|e| crate::invalidation_set(e, steps))
        .collect();
    let can_run: std::collections::HashSet<StepId> = invalid
        .iter()
        .filter(|s| !behind_skipped.contains(*s))
        .cloned()
        .collect();
    let fork_rearm: std::collections::HashSet<StepId> =
        fork_run_approval_rearm(&fork_gates, &can_run, steps)
            .into_iter()
            .filter(|s| !stays_skipped.contains(s))
            .collect();
    invalid.extend(fork_rearm.iter().cloned());

    let mut invalidated: Vec<StepId> = invalid.iter().cloned().collect();
    invalidated.sort_by(|a, b| a.0.cmp(&b.0));

    // Where the run effectively restarts: the members with no dependency inside
    // the set. `needs` (not the consumption subset) is the right edge here — a
    // step waits on all of its `needs` whether or not it inherits their
    // workspaces, so a dependency inside the set means this member is not the
    // starting point.
    let mut starts_from: Vec<StepId> = steps
        .iter()
        .filter(|s| invalid.contains(&s.step) && !s.needs.iter().any(|n| invalid.contains(n)))
        .map(|s| s.step.clone())
        .collect();
    starts_from.sort_by(|a, b| a.0.cmp(&b.0));

    let planned = planned_steps(target, steps, &invalid, &base, &expired, &fork_rearm);

    Ok(RerunPlan {
        target: target.clone(),
        invalidated,
        widened,
        expired,
        starts_from,
        steps: planned,
    })
}

/// Derive the per-step disclosure list (git-bug 4afaa3e): the invalidation set
/// in execution order, each member tagged with WHY it re-runs.
///
/// Partition (mutually exclusive, exhaustive over `invalid`):
/// - `Target` — the step the human pointed at;
/// - `Regenerate` — a producer of an expired snapshot (`expired[].produced_by`);
/// - `ForkRunApproval` — in `fork_rearm`: a released Fork Run approval gate
///   or a Step between it and the base cascade ([`fork_run_approval_rearm`]);
/// - `RegenerateCascade` — in the widened set (`invalid − base`) but not a
///   producer: a descendant of a Regenerate root the base cascade missed;
/// - `Cascade` — the rest: an ordinary descendant of the target.
///
/// `because_of` attribution: `Cascade`/`RegenerateCascade` members point at
/// their minimum in-set `need` (by id — a deterministic tie-break for
/// multi-parent members); a `Regenerate` root points at the consumer whose
/// expired input dragged it in; a `ForkRunApproval` member at the target.
/// The order is topological over `needs` restricted to the set, ties broken
/// by step id — so two identical plans render identically, always.
fn planned_steps(
    target: &StepId,
    steps: &[StepRun],
    invalid: &std::collections::HashSet<StepId>,
    base: &std::collections::HashSet<StepId>,
    expired: &[ExpiredInput],
    fork_rearm: &std::collections::HashSet<StepId>,
) -> Vec<PlannedStep> {
    // A Regenerate root appears at most once in `expired` (the widening loop
    // guards on `new_roots`), but `.or_insert`-style first-wins keeps the
    // attribution deterministic regardless.
    let mut consumer_of: HashMap<&StepId, &StepId> = HashMap::new();
    for e in expired {
        consumer_of.entry(&e.produced_by).or_insert(&e.consumer);
    }

    let reason_of = |s: &StepRun| -> (PlanReason, Option<StepId>) {
        if &s.step == target {
            return (PlanReason::Target, None);
        }
        if let Some(consumer) = consumer_of.get(&s.step) {
            return (PlanReason::Regenerate, Some((*consumer).clone()));
        }
        if fork_rearm.contains(&s.step) {
            return (PlanReason::ForkRunApproval, Some(target.clone()));
        }
        // Multi-parent tie-break: the minimum in-set need, by id.
        let parent = s
            .needs
            .iter()
            .filter(|n| invalid.contains(n))
            .min_by(|a, b| a.0.cmp(&b.0))
            .cloned();
        if base.contains(&s.step) {
            (PlanReason::Cascade, parent)
        } else {
            (PlanReason::RegenerateCascade, parent)
        }
    };

    // Kahn's algorithm over `needs` restricted to the set, the ready frontier
    // kept sorted by id. `needs` (not the consumption subset) is the execution
    // ordering — a step waits on all of its needs.
    let mut remaining: BTreeMap<String, &StepRun> = steps
        .iter()
        .filter(|s| invalid.contains(&s.step))
        .map(|s| (s.step.0.clone(), s))
        .collect();
    let mut emitted: std::collections::HashSet<StepId> = std::collections::HashSet::new();
    let mut out: Vec<PlannedStep> = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let ready: Vec<String> = remaining
            .iter()
            .filter(|(_, s)| {
                s.needs
                    .iter()
                    .all(|n| !invalid.contains(n) || emitted.contains(n))
            })
            .map(|(id, _)| id.clone())
            .collect();
        if ready.is_empty() {
            // A cycle cannot exist in a validated DAG; emit the rest in id
            // order rather than looping forever if one ever does.
            for (_, s) in std::mem::take(&mut remaining) {
                let (reason, because_of) = reason_of(s);
                out.push(PlannedStep {
                    step: s.step.clone(),
                    reason,
                    because_of,
                    is_gate: s.is_gate(),
                });
            }
            break;
        }
        for id in ready {
            let s = remaining.remove(&id).expect("ready keys come from the map");
            let (reason, because_of) = reason_of(s);
            emitted.insert(s.step.clone());
            out.push(PlannedStep {
                step: s.step.clone(),
                reason,
                because_of,
                is_gate: s.is_gate(),
            });
        }
    }
    out
}

/// **Pin** a Run's Workspace Snapshots (ADR-0061 s5): keep them past the cold
/// tier's retention TTL so an investigation is not raced by the sweeper.
/// Durable fact + audit event, in that order. `Ok(false)` = no such Run.
///
/// The pin acts on the cold tier's *time* bound only — it says nothing about the
/// warm workspace service, which is bounded by space and evicts LRU. That is the
/// whole point of two tiers: only the time-bounded one carries a promise, so
/// only it can be extended.
pub async fn pin_run_snapshots(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    by: Option<String>,
    via: Option<DelegationTrail>,
) -> Result<bool, DbError> {
    let now = clock.now().await;
    if !db.pin_run_snapshots(run, by.as_deref(), now).await? {
        return Ok(false);
    }
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunSnapshotsPinned { by, via },
        at: now,
    })
    .await?;
    Ok(true)
}

/// Release a [pin](pin_run_snapshots), returning the Run's Workspace Snapshots
/// to the ordinary TTL. `Ok(false)` = no such Run.
pub async fn unpin_run_snapshots(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    by: Option<String>,
    via: Option<DelegationTrail>,
) -> Result<bool, DbError> {
    if !db.unpin_run_snapshots(run).await? {
        return Ok(false);
    }
    let now = clock.now().await;
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunSnapshotsUnpinned { by, via },
        at: now,
    })
    .await?;
    Ok(true)
}

/// Rerun a step (ADR-0027): re-arm `target` and every step that transitively
/// depends on it back to `Pending`, then reopen a settled run. A subsequent
/// admission mints a fresh [`Attempt`] for each re-armed step and re-runs them
/// in dependency order; siblings and ancestors are left untouched (smart
/// invalidation — the cascade is scoped to the target's descendants).
///
/// Needs only the [`Db`] and [`Clock`] ports (no executor), so the API role can
/// call it directly without an execution backend.
///
/// **Skip-if-unchanged IS built** — this comment used to say the opposite, ~1000
/// lines above the admission code that implements it, and ADR-0027's 2026-07-24
/// amendment said the same. Both were wrong. What re-arming does is put the
/// invalidation set back to `Pending`; **admission** then decides per step
/// whether to run it, by comparing the step's recomputed input signature to the
/// one it last consumed (`tick`, "Skip-if-unchanged"). A descendant whose
/// upstreams produced the same content is skipped and carries its prior output
/// forward; the explicit target has its stored signature cleared here, so it
/// always re-runs.
///
/// **Why reading this function and concluding "not built" is so easy** — because
/// it is a correct reading of *this* function. `rerun_step` compares nothing; it
/// re-arms and stops. Admission is the only place a `Pending` step's fate is
/// decided, so "is skip-if-unchanged built?" is not answerable here. The
/// 2026-07-24 claim was wrong by twelve days (`7ea905d` shipped it on 07-12), and
/// then ADR-0061 s7 accidentally made it *true in effect* on 07-27 by putting
/// mtimes in the tree-hash preimage — a re-run could no longer reproduce its own
/// root, so nothing was ever skipped (git-bug `945b1f4`). The signature is over
/// **content identities** now (ADR-0061 s8), which is what makes the rule live
/// again as well as present.
pub async fn rerun_step(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    target: &StepId,
    by: Option<String>,
) -> Result<(), RerunError> {
    rerun_step_widened(db, clock, None, run, target, by, None)
        .await
        .map(|_| ())
}

/// [`rerun_step`], plus the ADR-0061 s5 **graceful degradation**: with a
/// [`WorkspaceSnapshots`] oracle, an input Workspace Snapshot the store no
/// longer holds *widens* the rerun upstream — the producing steps are dragged
/// into the invalidation set so the data is regenerated — instead of dispatching
/// a Step that could never be provisioned.
///
/// `rerun_step` is this function with the oracle omitted, which is the pre-0061
/// behaviour: no presence check, no widening. Callers that hold the store (the
/// API) pass it; callers that do not (in-process tests, the local executor
/// wiring) keep the plain entry point.
///
/// Returns the [`RerunPlan`] that was executed, so the caller can tell the user
/// what actually happened — the widened scope is *never* a silent expansion
/// (ADR-0027: smart never means mysterious).
pub async fn rerun_step_widened(
    db: &dyn Db,
    clock: &dyn Clock,
    snapshots: Option<&dyn WorkspaceSnapshots>,
    run: &RunId,
    target: &StepId,
    by: Option<String>,
    via: Option<DelegationTrail>,
) -> Result<RerunPlan, RerunError> {
    ensure_creation_finished(db, run).await?;
    let steps = db.steps_of_run(run).await?;
    let Some(target_step) = steps.iter().find(|s| &s.step == target) else {
        return Err(RerunError::StepNotFound(target.clone()));
    };
    // Rerun validation (ADR-0056 amendment): a prerequisite that FAILED blocks
    // the rerun — the pipeline has a real upstream failure, so the user should
    // rerun/retry THAT, not this. A prerequisite that Succeeded OR was Skipped
    // does not block (a skipped upstream is a resolved, non-failing outcome; the
    // rerun replays and re-skips as needed). The gate never inspects the
    // target's own status.
    if let Some(blocker) = blocking_dep(target_step, &steps) {
        return Err(RerunError::DependencyNotSatisfied {
            step: target.clone(),
            blocker,
        });
    }
    // ADR-0086 §9: the Run's Fork Run approval gates; empty for a Run
    // without one, which reruns exactly as before.
    let fork_gates: Vec<StepId> = match db.run_ir(run).await? {
        Some(ir) => fork_run_approval_gate_ids(&ir),
        None => Vec::new(),
    };
    if !fork_gates.is_empty() && when_excluded(&db.events(run).await?).contains(target) {
        return Err(RerunError::WhenExcluded(target.clone()));
    }
    let plan = plan_rerun_over(db, snapshots, run, target, &steps, true).await?;

    // The Take boundary (ADR-0056): record the human intervention FIRST, so a
    // Take view — a pure event-log replay up to this event — sees the run
    // exactly as it stood when the button was pressed. Carries the resolved
    // invalidation set (deterministic record), the widened subset (ADR-0061 s5)
    // and the acting principal.
    let now = clock.now().await;
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunRerunRequested {
            target: target.clone(),
            invalidated: plan.invalidated.clone(),
            by: by.clone(),
            widened: plan.widened.clone(),
            via: via.clone(),
        },
        at: now,
    })
    .await?;

    // Each resolved Fork Run approval gate (ADR-0086 §9) the Rerun re-arms
    // goes back to `Pending` before the new Take's shared services are born,
    // so it holds them from their birth: no service of the new Take launches
    // on the old Take's release. The rest of the set is re-armed below, from
    // a fresh read of the Steps. Only those gates: a Run without one writes
    // exactly the events it did before.
    let resolved_gates: Vec<&StepRun> = steps
        .iter()
        .filter(|s| {
            fork_gates.contains(&s.step)
                && s.status.is_terminal()
                && plan.invalidated.contains(&s.step)
        })
        .collect();
    for s in &resolved_gates {
        match commit_rearm(db, clock, run, target, s, by.as_deref(), via.as_ref()).await {
            Ok(()) => {}
            Err(DbError::Conflict) => {
                rearm_raced_step(db, clock, run, target, &s.step, by.as_deref(), via.as_ref())
                    .await?
            }
            Err(e) => return Err(e.into()),
        }
    }
    let steps = if resolved_gates.is_empty() {
        steps
    } else {
        db.steps_of_run(run).await?
    };

    // Fresh service instance per Take (ADR-0058): a Rerun opens a new Take, so
    // birth a new generation of every shared service keyed by the new take. The
    // prior Take's instances are torn down by `reconcile_services`, and the new
    // instances start empty — a Rerun never sees the prior Take's writes. Only
    // the birth (durable intent) happens here; launch/teardown ride the executor
    // in the scheduler's service reconcile. (A Retry stays in-Take, so it does
    // NOT bump the service generation — see `retry_step`.)
    //
    // In a Run with a Fork Run approval gate, only a Rerun whose new
    // generation has a Step to serve births one (ADR-0086 §9): the gate
    // holds the new generation until its next release, so a plan that
    // re-arms no gate would launch it on the previous Take's release. Such
    // a plan runs nothing behind the gate; the Steps that still use the
    // current generation are the previous Take's, and keep it.
    let svc_rows = db.run_services(run).await?;
    let births = fork_gates.is_empty()
        || plan.invalidated.iter().any(|s| fork_gates.contains(s))
        || serves_outside_fork_gates(db, run, &plan, &steps, &fork_gates).await?;
    if let Some(cur) = svc_rows.iter().map(|r| r.take).max().filter(|_| births) {
        let names: std::collections::BTreeSet<&str> = svc_rows
            .iter()
            .filter(|r| r.take == cur)
            .map(|r| r.name.as_str())
            .collect();
        for name in names {
            db.create_run_service(None, run, cur + 1, name, now).await?;
        }
    }

    rearm_invalidation_set(db, clock, run, target, &plan, &steps, by, via).await?;
    Ok(plan)
}

/// Retry a **Failed** step (ADR-0056 amendment 2026-07-22): re-execute it (and
/// its dependent cascade) as fresh Attempts **within the current Take** — NOT a
/// Take fork. Unlike [`rerun_step`] it emits `StepRetryRequested` (an
/// attribution/audit fact `deriveTakes` ignores) rather than the Take-boundary
/// `RunRerunRequested`, and it does not bump the shared-service generation
/// (the Take, and thus its services, is unchanged). Failed steps only — a
/// non-failed step is *reran* (a fork), not retried. Refused
/// ([`RerunError::ServicesTornDown`]) when a Step it would run uses a shared
/// service the Run tore down when it ended: the Take's services are gone,
/// and only a Rerun brings up new ones.
pub async fn retry_step(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    target: &StepId,
    by: Option<String>,
) -> Result<(), RerunError> {
    retry_step_widened(db, clock, None, run, target, by, None)
        .await
        .map(|_| ())
}

/// [`retry_step`] with the ADR-0061 s5 snapshot oracle — see
/// [`rerun_step_widened`]. Widening is orthogonal to the Take question: a Retry
/// whose inputs expired still has to regenerate them, and it still does so
/// *within* the current Take.
pub async fn retry_step_widened(
    db: &dyn Db,
    clock: &dyn Clock,
    snapshots: Option<&dyn WorkspaceSnapshots>,
    run: &RunId,
    target: &StepId,
    by: Option<String>,
    via: Option<DelegationTrail>,
) -> Result<RerunPlan, RerunError> {
    ensure_creation_finished(db, run).await?;
    let steps = db.steps_of_run(run).await?;
    let Some(target_step) = steps.iter().find(|s| &s.step == target) else {
        return Err(RerunError::StepNotFound(target.clone()));
    };
    if target_step.status != StepStatus::Failed {
        return Err(RerunError::NotFailed {
            step: target.clone(),
            status: target_step.status,
        });
    }
    // Same prerequisite gate as rerun (a failed dependency blocks). A genuinely
    // Failed target ran, so its deps all Succeeded — this is defensive/consistent.
    if let Some(blocker) = blocking_dep(target_step, &steps) {
        return Err(RerunError::DependencyNotSatisfied {
            step: target.clone(),
            blocker,
        });
    }
    // A Retry stays in its Take: a released Fork Run approval gate stays
    // released (ADR-0086 §9).
    let plan = plan_rerun_over(db, snapshots, run, target, &steps, false).await?;
    if let Some((step, services)) = uses_torn_down_service(db, run, &plan).await? {
        return Err(RerunError::ServicesTornDown { step, services });
    }

    // Attribution/audit fact — NOT a Take boundary (`deriveTakes` ignores it),
    // so the retried attempts land in the current Take's history.
    let now = clock.now().await;
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::StepRetryRequested {
            target: target.clone(),
            invalidated: plan.invalidated.clone(),
            by: by.clone(),
            widened: plan.widened.clone(),
            via: via.clone(),
        },
        at: now,
    })
    .await?;

    rearm_invalidation_set(db, clock, run, target, &plan, &steps, by, via).await?;
    Ok(plan)
}

/// Whether a Step of `plan` uses a shared service and has none of `gates`
/// upstream of it: a service such a Step uses is never held
/// (`fork_approval_hold`), so its next generation needs no release.
async fn serves_outside_fork_gates(
    db: &dyn Db,
    run: &RunId,
    plan: &RerunPlan,
    steps: &[StepRun],
    gates: &[StepId],
) -> Result<bool, DbError> {
    let graph = NeedsGraph::of_rows(steps);
    for step in &plan.invalidated {
        if !graph.fork_gates_upstream(&step.0, gates).is_empty() {
            continue;
        }
        let uses = db.step_spec(run, step).await?.map(|s| s.uses);
        if uses.is_some_and(|u| !u.is_empty()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The first Step of `plan` that uses a shared service the Run tore down
/// when it ended, with those services; `None` when there is none. A Retry
/// stays in its Take, so it births no services, and admission holds a Step
/// until each service it uses is ready: one torn down never is. Read from
/// the Steps' launch specs, as admission reads them.
async fn uses_torn_down_service(
    db: &dyn Db,
    run: &RunId,
    plan: &RerunPlan,
) -> Result<Option<(StepId, Vec<String>)>, DbError> {
    let rows = db.run_services(run).await?;
    let take = super::services::current_service_take(&rows);
    let torn_down: Vec<&str> = rows
        .iter()
        .filter(|r| r.take == take && r.status == crate::ServiceStatus::TornDown)
        .map(|r| r.name.as_str())
        .collect();
    if torn_down.is_empty() {
        return Ok(None);
    }
    for step in &plan.invalidated {
        let uses = db
            .step_spec(run, step)
            .await?
            .map(|s| s.uses)
            .unwrap_or_default();
        let gone: Vec<String> = uses
            .into_iter()
            .filter(|n| torn_down.contains(&n.as_str()))
            .collect();
        if !gone.is_empty() {
            return Ok(Some((step.clone(), gone)));
        }
    }
    Ok(None)
}

/// The Steps a Rerun or a Retry in a Run with a Fork Run approval gate
/// leaves Skipped (ADR-0086 §9): each of `excluded`, the Steps its `when:`
/// skipped at creation ([`when_excluded`]), and each `Skipped` Step
/// downstream of one, which the scheduler skipped for that need.
fn skipped_by_when(
    steps: &[StepRun],
    excluded: &std::collections::HashSet<StepId>,
) -> std::collections::HashSet<StepId> {
    let mut out = std::collections::HashSet::new();
    for e in excluded {
        out.extend(crate::invalidation_set(e, steps).into_iter().filter(|d| {
            steps
                .iter()
                .any(|s| &s.step == d && s.status == StepStatus::Skipped)
        }));
    }
    out
}

/// The Steps Run creation skipped for their `when:` (ADR-0033), read from
/// the Run's `events`: each such skip is journalled before the Run's first
/// `RunTransitioned`, when the scheduler has started nothing and so skipped
/// nothing for a need. The statuses cannot tell: a Step skipped for a need
/// that did not succeed looks the same as one its `when:` skipped while that
/// need has not Succeeded.
fn when_excluded(events: &[EventKind]) -> std::collections::HashSet<StepId> {
    events
        .iter()
        .take_while(|e| !matches!(e.kind, EventPayload::RunTransitioned { .. }))
        .filter_map(|e| match &e.kind {
            EventPayload::StepTransitioned {
                step,
                from: StepStatus::Pending,
                to: StepStatus::Skipped,
            } => Some(step.clone()),
            _ => None,
        })
        .collect()
}

/// The first `need` of `step` that is **not** in a non-failing terminal state
/// (`Succeeded` or `Skipped`) — a blocker for a rerun/retry — or `None` when
/// every dependency is Succeeded or Skipped. A Failed (or Cancelled, or
/// not-yet-terminal) dependency blocks; a Skipped one does not. Deterministic
/// order (the step's declared `needs`) so the rejection names a stable blocker.
fn blocking_dep(step: &StepRun, steps: &[StepRun]) -> Option<StepId> {
    let status_of = |id: &StepId| steps.iter().find(|s| &s.step == id).map(|s| s.status);
    step.needs
        .iter()
        .find(|d| {
            !matches!(
                status_of(d),
                Some(StepStatus::Succeeded) | Some(StepStatus::Skipped)
            )
        })
        .cloned()
}

/// Re-arm the invalidation set to `Pending` (superseding any in-flight attempt),
/// reopen a settled run, and clear the target's input signature so it re-runs.
/// Shared by rerun ([`rerun_step`]) and retry ([`retry_step`]); the caller has
/// already emitted the boundary/attribution event (and, for rerun, bumped the
/// service generation).
#[allow(clippy::too_many_arguments)] // the re-arm's arguments plus who acted and how
async fn rearm_invalidation_set(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    target: &StepId,
    plan: &RerunPlan,
    steps: &[StepRun],
    by: Option<String>,
    via: Option<DelegationTrail>,
) -> Result<(), RerunError> {
    // The set to re-arm comes from the PLAN, not from a second `invalidation_set`
    // call: the plan is what was recorded on the boundary event and (for a widened
    // rerun) what the user was shown, so re-deriving it here could only ever
    // disagree with both.
    let invalid: std::collections::HashSet<&StepId> = plan.invalidated.iter().collect();
    // Force the explicit target to re-run: clear its stored input signature so
    // admission never mistakes it for an unchanged descendant and skips it
    // (ADR-0027). Its descendants keep their signatures, so they skip-if-unchanged
    // once the target has re-run and its output is known.
    db.set_step_input(run, target, None).await?;

    // Every WIDENED step likewise (ADR-0061 s5). This is load-bearing, not
    // belt-and-braces: a widened step is upstream, so it is *not* a descendant of
    // the target, and its stored signature still matches what it consumed last
    // time (a re-run `clone` reproduces the same tree hash by construction). Left
    // alone, admission would "skip — inputs unchanged" and carry the DEAD
    // snapshot forward, and the widening would have achieved nothing.
    for w in &plan.widened {
        db.set_step_input(run, w, None).await?;
    }

    // Reopen a settled run so admission picks the re-armed steps back up.
    if let Some(current) = db.run_status(run).await? {
        if current.is_terminal() {
            reopen(db, clock, run, current, RunStatus::Running).await?;
        }
    }

    // Re-arm each invalidated step (terminal or in-flight) to Pending. A peer
    // that already moved it is a benign Conflict. An in-flight step re-armed
    // here has its running attempt SUPERSEDED (ADR-0056 amendment): its Pod's
    // teardown intent, its attempt stamped `Superseded` (never a green
    // `failed:false`), and an `AttemptSuperseded` event all land in the same
    // commit as the re-arm and its `StepTransitioned` (git-bug 586187a,
    // [`commit_rearm`]).
    for s in steps {
        // A gate still WAITING (Pending, open Attempt) is not re-armed by the
        // status loop below — it is already Pending — but its wait's premise
        // is gone (its upstream, or the gate itself, is being re-run). Close
        // the open Attempt so the next wait is a new Attempt with a fresh
        // clock and its own approvals (slice b, criterion 3). A gate has no
        // Pod, so nothing joins the teardown intent.
        if invalid.contains(&s.step) && s.status == StepStatus::Pending {
            if let Some(a) = open_gate_attempt(s) {
                let closed = supersede_gate_attempt(
                    db,
                    clock,
                    run,
                    &s.step,
                    &a.id,
                    by.as_deref(),
                    via.as_ref(),
                )
                .await?;
                if !closed {
                    // The wait ended under us — the gate resolved between the
                    // snapshot and now (or a cancel closed it). A resolved gate
                    // is terminal, so re-arm it from its LIVE status, exactly
                    // like a step that raced past the snapshot.
                    rearm_raced_step(db, clock, run, target, &s.step, by.as_deref(), via.as_ref())
                        .await?;
                }
            }
        }
        if invalid.contains(&s.step) && s.status != StepStatus::Pending {
            match commit_rearm(db, clock, run, target, s, by.as_deref(), via.as_ref()).await {
                Ok(()) => {}
                // TOCTOU (orphan fix): the optimistic `from` came from a stale
                // snapshot. A descendant may have raced Pending/Ready→Running
                // between the snapshot and now, so the guarded UPDATE matched 0
                // rows. Naively swallowing this leaves that descendant Running
                // under the old generation with no teardown — an orphan Pod.
                // Re-read the live row and re-arm from its ACTUAL status,
                // capturing an in-flight attempt for teardown.
                Err(DbError::Conflict) => {
                    rearm_raced_step(db, clock, run, target, &s.step, by.as_deref(), via.as_ref())
                        .await?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

/// The [`SUPERSEDE_TEARDOWN`] intent for one superseded attempt. The driver
/// (which owns the executor) SIGTERMs its Pod; the run itself stays alive.
fn supersede_teardown_intent(
    run: &RunId,
    target: &StepId,
    superseded: TeardownAttempt,
    now: Timestamp,
) -> OutboxMessage {
    // The idempotency key must be distinct per distinct supersession
    // (collision fix): the old `supersede:{run}:{tick}` collided for two
    // reruns landing in the same clock tick, deduping one teardown away and
    // orphaning its Pod. An attempt is superseded at most once (its re-arm
    // CAS out of `Running` wins once), so keying on the specific (step,
    // attempt) never collapses two supersessions, while an identical
    // re-enqueue still dedups exactly-once.
    let key = format!(
        "supersede:{}:{}:{}/{}",
        run.0, target.0, superseded.step, superseded.attempt
    );
    OutboxMessage {
        id: crate::OutboxId(0),
        run: run.clone(),
        kind: SUPERSEDE_TEARDOWN.to_string(),
        payload: serde_json::to_value(AttemptTeardown {
            attempts: vec![superseded],
        })
        .unwrap_or(serde_json::Value::Null),
        idempotency_key: key,
        at: now,
    }
}

/// Re-arm `s` from the status it was read in to `Pending`, as ONE commit
/// (git-bug 586187a): the guarded CAS, its `StepTransitioned`, and — when it
/// was `Running` on an in-flight attempt — that attempt stamped `Superseded`
/// with an [`AttemptSuperseded`](EventPayload::AttemptSuperseded) fact
/// (ADR-0056 amendment) and its [`SUPERSEDE_TEARDOWN`] intent. `Conflict`
/// when `s` is no longer in that status, or (a `Running` step) no longer on
/// the attempt `s` read ([`AttemptFrontier`], red team R2-E3) — nothing
/// written.
///
/// The intent rides this commit (red team A6), not one before it: it is what
/// gets a superseded Step's Pod torn down (git-bug f22056d), so the Step may
/// not leave `Running` without it (review MED2); and written on its own
/// ahead of a re-arm that then failed, it killed the still-current attempt
/// and that self-inflicted `Lost` settled as a real failure.
async fn commit_rearm(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    target: &StepId,
    s: &StepRun,
    by: Option<&str>,
    via: Option<&DelegationTrail>,
) -> Result<(), DbError> {
    let now = clock.now().await;
    let mut events = vec![event(
        run,
        EventPayload::StepTransitioned {
            step: s.step.clone(),
            from: s.status,
            to: StepStatus::Pending,
        },
        now,
    )];
    let superseded = AttemptStamp::Outcome(AttemptOutcome::Superseded);
    let mut stamp = None;
    let mut intent = Vec::new();
    let mut frontier = AttemptFrontier::Any;
    if s.status == StepStatus::Running {
        frontier = AttemptFrontier::Is(s.attempts.last().map(|a| &a.id));
        if let Some(a) = in_flight_attempt(s) {
            stamp = Some((&a.id, &superseded));
            intent.push(supersede_teardown_intent(
                run,
                target,
                TeardownAttempt {
                    step: s.step.0.clone(),
                    attempt: a.id.0.clone(),
                },
                now,
            ));
            events.push(event(
                run,
                EventPayload::AttemptSuperseded {
                    step: s.step.clone(),
                    attempt: a.id.clone(),
                    by: by.map(str::to_string),
                    via: via.cloned(),
                },
                now,
            ));
        }
    }
    db.commit_step_transition(
        run,
        &s.step,
        s.status,
        StepStatus::Pending,
        frontier,
        stamp,
        &events,
        &intent,
    )
    .await
}

/// The attempt of a `Running` step whose unit may be alive: its latest
/// attempt, if that one is still `Running` (not stamped `Cancelled`,
/// `Superseded`, or a verdict). A step just claimed `Running` whose new
/// attempt is not minted yet has none — its latest attempt is an older,
/// finished one, which a cancel or a supersession must neither restamp (that
/// would overwrite its recorded verdict) nor tear down again.
pub(super) fn in_flight_attempt(s: &StepRun) -> Option<&Attempt> {
    s.attempts
        .last()
        .filter(|a| a.outcome == AttemptOutcome::Running)
}

/// Recover a re-arm that hit [`DbError::Conflict`] because the invalidation-set
/// snapshot was stale (the TOCTOU orphan fix). Re-read the live row and re-arm
/// from its ACTUAL status; a step that raced into `Running` (an in-flight Pod
/// the snapshot missed) is re-armed with its teardown in the same commit
/// ([`commit_rearm`]), so it is torn down rather than orphaned. A step a peer already re-armed to `Pending`, or one now
/// terminal with no live attempt, is genuinely benign. Bounded re-read/retry:
/// each competing transition moves the step toward `Pending` or a terminal sink,
/// so this converges in a couple of passes — the bound only guards a
/// pathological write storm.
async fn rearm_raced_step(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    target: &StepId,
    step: &StepId,
    by: Option<&str>,
    via: Option<&DelegationTrail>,
) -> Result<(), RerunError> {
    for _ in 0..8 {
        let live = db.steps_of_run(run).await?;
        let Some(s) = live.iter().find(|x| &x.step == step) else {
            return Ok(());
        };
        if s.status == StepStatus::Pending {
            return Ok(());
        }
        match commit_rearm(db, clock, run, target, s, by, via).await {
            Ok(()) => return Ok(()),
            Err(DbError::Conflict) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-0086 §9: a Rerun of `test` re-arms the Fork Run approval gate and
    /// the Steps between it and `test`, and leaves alone a sibling branch and
    /// the cascade's own members. A gate upstream of nothing in the cascade
    /// re-arms nothing.
    #[test]
    fn a_rerun_re_arms_the_fork_gate_and_the_path_to_the_cascade() {
        let step = |id: &str, needs: &[&str]| StepRun {
            run: RunId("r".into()),
            step: StepId(id.into()),
            status: StepStatus::Succeeded,
            attempts: vec![],
            needs: needs.iter().map(|n| StepId(n.to_string())).collect(),
            gate_kind: None,
            key: None,
        };
        let steps = vec![
            step("fork", &[]),
            step("clone", &["fork"]),
            step("build", &["clone"]),
            step("test", &["build"]),
            step("report", &["test"]),
            step("lint", &["clone"]),
            step("docs", &["fork"]),
        ];
        let ids = |set: std::collections::HashSet<StepId>| {
            let mut v: Vec<String> = set.into_iter().map(|s| s.0).collect();
            v.sort();
            v
        };
        let gate = [StepId("fork".into())];
        let base = crate::invalidation_set(&StepId("test".into()), &steps);
        assert_eq!(
            ids(fork_run_approval_rearm(&gate, &base, &steps)),
            vec!["build", "clone", "fork"]
        );
        // The gate is the target: its cascade already holds everything.
        let base = crate::invalidation_set(&StepId("fork".into()), &steps);
        assert!(fork_run_approval_rearm(&gate, &base, &steps).is_empty());
        // A gate that is not upstream of the cascade.
        let other = [StepId("docs".into())];
        let base = crate::invalidation_set(&StepId("test".into()), &steps);
        assert!(fork_run_approval_rearm(&other, &base, &steps).is_empty());
    }
}
