//! Rerun and Retry: planning which steps a request re-arms, and committing the re-arm.

use super::gate_wait::open_gate_attempt;
use super::gates::{fork_run_approval_gate_ids, NeedsGraph};
use super::run_status::{claim_status_message, ensure_creation_finished, run_transition_writes};
use super::*;
use crate::inputs::Recorded;
use crate::render::ir_step;
use crate::{guarded_off_steps, skipped_by_condition, FilesRead, RunFileDeletion, RunFileKind};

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
    /// The CAS merkle root that is gone. Empty when retention deleted the
    /// Run's record of the root with the snapshot (git-bug 12831fc): the
    /// producer's content identity is still recorded, its root is not.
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
/// It does reject what the POST always refuses and the UI cannot tell
/// apart: a guarded-off target, one skipped behind a guarded-off Step, or
/// one behind a Step Skipped by condition ([`refuse_kept_skipped`], ADR 0093,
/// ADR-0094 §7).
///
/// It plans a Rerun: in a Run with a Fork Run approval gate the plan holds
/// the [`PlanReason::ForkRunApproval`] members, which a Retry leaves out, so
/// a client previewing a Retry drops them.
pub async fn plan_rerun(
    db: &dyn Db,
    snapshots: Option<&dyn WorkspaceSnapshots>,
    run: &RunId,
    target: &StepId,
) -> Result<RerunPlan, RerunError> {
    let steps = db.steps_of_run(run).await?;
    let Some(target_step) = steps.iter().find(|s| &s.step == target) else {
        return Err(RerunError::StepNotFound(target.clone()));
    };
    refuse_kept_skipped(db, run, target_step, &steps).await?;
    refuse_expired_files(db, snapshots, run).await?;
    let plan = plan_rerun_over(db, snapshots, run, target, &steps, true).await?;
    refuse_secret_inputs(db, run, &plan, false).await?;
    Ok(plan)
}

/// ADR 0096 §7: a Rerun or Retry of a Run whose file input's file is no
/// longer stored is refused ([`RerunError::FileExpired`]), whichever Steps
/// it would run: a Step would get no file. Each distinct root the Run
/// stored is asked of `snapshots` once; only a definite absence refuses (an
/// error counts as present). With no oracle (the local executor, which
/// keeps no Workspace Snapshots) nothing is refused. Reads only. A Step's
/// automatic retry needs no check: it runs while the Run is not terminal,
/// and the fences of such a Run never expire.
///
/// A file that an admin has had deleted is refused without asking `snapshots`, whose
/// disk can still have a copy.
async fn refuse_expired_files(
    db: &dyn Db,
    snapshots: Option<&dyn WorkspaceSnapshots>,
    run: &RunId,
) -> Result<(), RerunError> {
    let closed = |d: &RunFileDeletion| d.closes(RunFileKind::UploadedFiles, FilesRead::OfTheRun);
    if db.run_file_deletions(run).await?.iter().any(closed) {
        if let Some(row) = db.run_file_roots(run).await?.into_iter().next() {
            return Err(RerunError::FileExpired { param: row.param });
        }
    }
    let Some(oracle) = snapshots else {
        return Ok(());
    };
    let mut asked = std::collections::BTreeSet::new();
    for row in db.run_file_roots(run).await? {
        if !asked.insert(row.root.clone()) {
            continue;
        }
        if !oracle.snapshot_present(&row.root).await {
            return Err(RerunError::FileExpired { param: row.param });
        }
    }
    Ok(())
}

/// ADR 0108: a plan with a Step that gets a secret input, a plugin gate among
/// them (ADR 0109), is refused for an app (`by_app`), which may not use one,
/// and for anyone once the value is gone: the Step would launch without it. A Run that goes on keeps its
/// values, so a Step's automatic retry needs no check.
async fn refuse_secret_inputs(
    db: &dyn Db,
    run: &RunId,
    plan: &RerunPlan,
    by_app: bool,
) -> Result<(), RerunError> {
    let inputs = db.secret_inputs(run).await?;
    if inputs.is_empty() {
        return Ok(());
    }
    let ir = db.run_ir(run).await?;
    for step in &plan.invalidated {
        // A gate has no launch spec: the Run's Pipeline says what it gets.
        let given = match db.step_spec(run, step).await? {
            Some(spec) => spec.secret_inputs,
            None => ir
                .as_ref()
                .and_then(|ir| ir_step(ir, step)?.get("secret_inputs").cloned())
                .and_then(|given| serde_json::from_value(given).ok())
                .unwrap_or_default(),
        };
        let named = |s: &scarab_pipeline::SecretInputRef| (step.clone(), s.input.clone());
        if let Some((step, input)) = given.first().filter(|_| by_app).map(named) {
            return Err(RerunError::SecretInputByApp { step, input });
        }
        let stored = |name: &str| inputs.iter().any(|i| i.name == name && i.stored);
        let gone = given.iter().find(|s| !stored(&s.input));
        if let Some((step, input)) = gone.map(named) {
            return Err(RerunError::SecretInputExpired { step, input });
        }
    }
    Ok(())
}

/// ADR 0093: a Rerun of a guarded-off Step is refused, since it is not
/// brought back in its Run, and so is a Rerun of a Step skipped behind one,
/// which can never run in it. ADR-0094 §7: a Rerun or Retry of a Step
/// behind a Step Skipped by condition is refused too, since it would be
/// skipped again; a Rerun of that Step, or of one upstream of it, decides
/// its condition again. The preview ([`plan_rerun`]), the Rerun and the
/// Retry check it here. With no `Skipped` Step in the Run, none of these
/// can hold, and the journal is not read.
async fn refuse_kept_skipped(
    db: &dyn Db,
    run: &RunId,
    target: &StepRun,
    steps: &[StepRun],
) -> Result<(), RerunError> {
    if !steps.iter().any(|s| s.status == StepStatus::Skipped) {
        return Ok(());
    }
    let events = db.events(run).await?;
    let by_condition = skipped_by_condition(&events, steps);
    if let Some(skipped) = guarded_off_need(&target.step, steps, &by_condition) {
        return Err(RerunError::BehindSkippedByCondition {
            step: target.step.clone(),
            skipped,
        });
    }
    if target.status != StepStatus::Skipped {
        return Ok(());
    }
    let guarded_off = guarded_off_steps(&events);
    if guarded_off.contains(&target.step) {
        return Err(RerunError::GuardedOff(target.step.clone()));
    }
    if let Some(need) = guarded_off_need(&target.step, steps, &guarded_off) {
        return Err(RerunError::BehindGuardedOff {
            step: target.step.clone(),
            guarded_off: need,
        });
    }
    Ok(())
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
        // An allowed failure passes its own inputs through.
        let through = super::pass_through(db, run, steps).await?;
        let mut consumed_of: HashMap<StepId, Vec<StepId>> = HashMap::new();
        for s in steps {
            let explicit = db.step_inputs(run, &s.step).await?;
            consumed_of.insert(
                s.step.clone(),
                crate::inputs::consumed_steps(&s.needs, explicit.as_deref(), &through),
            );
        }
        // The same record launch reads (git-bug 12831fc): a producer whose
        // root retention forgot is gone without asking the oracle, as launch
        // refuses to start its consumer.
        let recorded = crate::inputs::RecordedOutputs::read(db, run, steps).await?;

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
                let consumed = consumed_of.get(&s.step).map(Vec::as_slice).unwrap_or(&[]);
                for p in consumed {
                    if invalid.contains(p) {
                        continue; // producer re-runs too — its old snapshot is moot
                    }
                    // A gone root needs no probe: it is the empty root below.
                    let root = match recorded.of(p) {
                        Some(Recorded::Root(root)) => root.to_string(),
                        Some(Recorded::Gone) => String::new(),
                        None => continue,
                    };
                    boundary.push((s.step.clone(), p.clone(), root));
                }
            }
            // Deterministic order, so the recorded plan and the reported diagnostic
            // do not depend on map iteration order.
            boundary.sort_by(|a, b| (&a.0 .0, &a.1 .0, &a.2).cmp(&(&b.0 .0, &b.1 .0, &b.2)));
            boundary.dedup();
            for (consumer, producer, root) in boundary {
                let ok = match present.get(&root) {
                    Some(ok) => *ok,
                    None if root.is_empty() => false,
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
    // A guarded-off Step (ADR 0093) stays Skipped for the whole Run, in
    // every Run: neither a Rerun nor a Retry evaluates `when:` again, so each
    // leaves alone every Step its `when:` skipped at creation and every Step
    // skipped only because it is behind one, whether they are in the
    // target's cascade or on the path to it, and whatever the status of
    // their needs. A Step skipped by the cascade for a need that failed or
    // was cancelled is re-armed as before. The target itself is re-armed (a
    // Rerun of a guarded-off Step, or of a Skipped Step behind one, is
    // refused before this, and a Retry's target is Failed); behind a Step that stays
    // Skipped, the scheduler skips it again, and it re-arms no Fork Run
    // approval gate: the gate re-arms only in front of a Step that can run.
    // Only a `Skipped` Step can stay Skipped, so with none the journal is not
    // read.
    //
    // A Step Skipped by condition (ADR-0094) that the plan does not re-arm
    // stays Skipped likewise, with every Step skipped behind it: only a
    // Rerun that reaches it again decides its condition again.
    let stays_skipped = if steps.iter().any(|s| s.status == StepStatus::Skipped) {
        let events = db.events(run).await?;
        let mut kept = guarded_off_steps(&events);
        kept.extend(
            skipped_by_condition(&events, steps)
                .into_iter()
                .filter(|s| !invalid.contains(s)),
        );
        skipped_by_when(steps, &kept)
    } else {
        std::collections::HashSet::new()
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
/// The fact and its audit event land in one transaction. `Ok(false)` = no such
/// Run.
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
    let event = EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunSnapshotsPinned {
            by: by.clone(),
            via,
        },
        at: now,
    };
    db.pin_run_snapshots(run, by.as_deref(), now, &event).await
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
    let event = EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunSnapshotsUnpinned { by, via },
        at: clock.now().await,
    };
    db.unpin_run_snapshots(run, &event).await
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
    let request = RearmRequest {
        run,
        step: target,
        kind: RearmKind::Rerun,
        unchanged_since: None,
        by: by.as_deref(),
        via: via.as_ref(),
        by_app: false,
    };
    Ok(rearm(db, clock, snapshots, request).await?.plan)
}

/// What a person asks of one Step of a Run ([`rearm`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RearmKind {
    /// [`rerun_step_widened`].
    Rerun,
    /// [`retry_step_widened`].
    Retry,
    /// [`ask_anyway`].
    AskAnyway,
}

/// One request to [`rearm`] a Step.
#[derive(Debug, Clone, Copy)]
pub struct RearmRequest<'a> {
    pub run: &'a RunId,
    pub step: &'a StepId,
    pub kind: RearmKind,
    /// The intervention counts ([`RunGuard::rearm_seq`]) the caller read the
    /// Run at. A Run whose count is none of these was changed since, and the
    /// request is refused ([`RerunError::ChangedSinceRead`]). `None`: no
    /// requirement.
    pub unchanged_since: Option<&'a [u64]>,
    pub by: Option<&'a str>,
    pub via: Option<&'a DelegationTrail>,
    /// An app asks for the person, so no Step that names a secret input may
    /// run again ([`RerunError::SecretInputByApp`]).
    pub by_app: bool,
}

/// An accepted [`rearm`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rearmed {
    /// The plan that was executed.
    pub plan: RerunPlan,
    /// The Run's intervention count after it.
    pub rearm_seq: u64,
}

/// A Rerun, a Retry or ask anyway, held to the Run the caller read. The same
/// request sent again after its answer was lost carries the same
/// `unchanged_since`, so it is refused once the first one landed: the count
/// is compared with the guard each plan reads, and the commit holds only on
/// that guard (git-bug 1fc77ae).
///
/// It reads the guard, plans and commits; a commit that finds the Run
/// changed since the guard was read plans again on the Run as it is now
/// (git-bug 05a9dc5). The plan it returns is the one that landed.
pub async fn rearm(
    db: &dyn Db,
    clock: &dyn Clock,
    snapshots: Option<&dyn WorkspaceSnapshots>,
    request: RearmRequest<'_>,
) -> Result<Rearmed, RerunError> {
    ensure_creation_finished(db, request.run).await?;
    let ask = Intervention {
        db,
        clock,
        snapshots,
        run: request.run,
        target: request.step,
        kind: request.kind,
        unchanged_since: request.unchanged_since,
        by: request.by,
        via: request.via,
        by_app: request.by_app,
    };
    for _ in 0..REPLAN_LIMIT {
        let (plan, intervention) = match request.kind {
            RearmKind::Rerun | RearmKind::AskAnyway => ask.plan_rerun().await?,
            RearmKind::Retry => ask.plan_retry().await?,
        };
        match db.commit_intervention(None, &intervention).await {
            Ok(()) => {
                return Ok(Rearmed {
                    plan,
                    rearm_seq: intervention.guard.rearm_seq + 1,
                })
            }
            Err(DbError::Conflict) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(RerunError::Contended)
}

/// **Ask anyway** (ADR-0094 §7): a Rerun of gate `gate`, which is Skipped by
/// condition now, that re-arms it without deciding its `skip_when` for the
/// reach it starts. The gate then waits for a person, with its approvers,
/// step-up and `gate.resolve` Policies; its `approve_when` is not decided
/// for that reach. The Steps after it come back. In a Fork Run it re-arms
/// the Fork Run approval gate too, as any Rerun does. Recorded
/// as a Rerun (`RunRerunRequested`, a new Take) followed by
/// [`SkipWhenAskedAnyway`](crate::SkipWhenAskedAnyway) naming `by`.
///
/// Refused on a Step that is not a `manual` gate, the only kind that asks
/// a person ([`RerunError::AskAnywayNotManual`]), and on a gate that is not
/// Skipped by condition now ([`RerunError::NotSkippedByCondition`]);
/// otherwise as
/// [`rerun_step_widened`].
pub async fn ask_anyway(
    db: &dyn Db,
    clock: &dyn Clock,
    snapshots: Option<&dyn WorkspaceSnapshots>,
    run: &RunId,
    gate: &StepId,
    by: Option<String>,
    via: Option<DelegationTrail>,
) -> Result<RerunPlan, RerunError> {
    let request = RearmRequest {
        run,
        step: gate,
        kind: RearmKind::AskAnyway,
        unchanged_since: None,
        by: by.as_deref(),
        via: via.as_ref(),
        by_app: false,
    };
    Ok(rearm(db, clock, snapshots, request).await?.plan)
}

/// One Rerun or Retry request: what it reads and plans each time it plans
/// again.
struct Intervention<'a> {
    db: &'a dyn Db,
    clock: &'a dyn Clock,
    snapshots: Option<&'a dyn WorkspaceSnapshots>,
    run: &'a RunId,
    target: &'a StepId,
    kind: RearmKind,
    unchanged_since: Option<&'a [u64]>,
    by: Option<&'a str>,
    via: Option<&'a DelegationTrail>,
    by_app: bool,
}

impl Intervention<'_> {
    /// The Run's guard, then its Steps, read for one plan. `StepNotFound`
    /// for an unknown Run or target, then `ChangedSinceRead` for a Run
    /// changed since the caller read it, before any other refusal.
    async fn read(&self) -> Result<(RunGuard, Vec<StepRun>), RerunError> {
        let missing = || RerunError::StepNotFound(self.target.clone());
        let guard = self.db.run_guard(self.run).await?.ok_or_else(missing)?;
        let steps = self.db.steps_of_run(self.run).await?;
        if !steps.iter().any(|s| &s.step == self.target) {
            return Err(missing());
        }
        if self
            .unchanged_since
            .is_some_and(|read| !read.contains(&guard.rearm_seq))
        {
            return Err(RerunError::ChangedSinceRead);
        }
        Ok((guard, steps))
    }

    /// A Rerun's plan and every write of it, against the guard read first
    /// (ADR-0056 Take boundary, ADR-0058 next service generation, ADR-0086
    /// §9 Fork Run approval gates re-armed).
    async fn plan_rerun(&self) -> Result<(RerunPlan, RunIntervention), RerunError> {
        let (db, run, target) = (self.db, self.run, self.target);
        let (guard, steps) = self.read().await?;
        // Ask anyway comes through here too.
        refuse_expired_files(db, self.snapshots, run).await?;
        let target_step = steps
            .iter()
            .find(|s| &s.step == target)
            .expect("read checks it");
        // Rerun validation (ADR-0056 amendment): a prerequisite that FAILED blocks
        // the rerun — the pipeline has a real upstream failure, so the user should
        // rerun/retry THAT, not this. A prerequisite that Succeeded OR was Skipped
        // does not block (a skipped upstream is a resolved, non-failing outcome; the
        // rerun replays and re-skips as needed). The gate never inspects the
        // target's own status.
        if self.kind == RearmKind::AskAnyway {
            if target_step.gate_kind.as_deref() != Some("manual") {
                return Err(RerunError::AskAnywayNotManual(target.clone()));
            }
            let skipped = target_step.status == StepStatus::Skipped
                && skipped_by_condition(&db.events(run).await?, std::slice::from_ref(target_step))
                    .contains(target);
            if !skipped {
                return Err(RerunError::NotSkippedByCondition(target.clone()));
            }
        }
        if let Some(blocker) = blocking_dep(target_step, &steps) {
            return Err(RerunError::DependencyNotSatisfied {
                step: target.clone(),
                blocker,
            });
        }
        // ADR-0086 §9: the Run's Fork Run approval gates; empty for a Run
        // without one, which re-arms no gate.
        let fork_gates: Vec<StepId> = match db.run_ir(run).await? {
            Some(ir) => fork_run_approval_gate_ids(&ir),
            None => Vec::new(),
        };
        refuse_kept_skipped(db, run, target_step, &steps).await?;
        let plan = plan_rerun_over(db, self.snapshots, run, target, &steps, true).await?;
        refuse_secret_inputs(db, run, &plan, self.by_app).await?;

        // The Take boundary (ADR-0056) comes first in the journal, so a Take
        // view — a pure event-log replay up to this event — sees the run
        // exactly as it stood when the button was pressed. Carries the resolved
        // invalidation set (deterministic record), the widened subset (ADR-0061 s5)
        // and the acting principal.
        let now = self.clock.now().await;
        let head = EventPayload::RunRerunRequested {
            target: target.clone(),
            invalidated: plan.invalidated.clone(),
            by: self.by.map(str::to_string),
            widened: plan.widened.clone(),
            via: self.via.cloned(),
        };
        let grouped = db.run_concurrency(run).await?.is_some();
        let mut writes = self.rearm_writes(&guard, head, &plan, &steps, grouped, now);
        // Ask anyway: after the gate's re-arm, so the reach it starts reads
        // it and is decided as without the gate's `skip_when`.
        if self.kind == RearmKind::AskAnyway {
            writes.push(InterventionWrite::Journal(event(
                run,
                crate::SkipWhenAskedAnyway {
                    step: target.clone(),
                    by: self.by.map(str::to_string),
                    via: self.via.cloned(),
                }
                .payload(),
                now,
            )));
        }

        // Fresh service instance per Take (ADR-0058): a Rerun opens a new Take, so
        // birth a new generation of every shared service keyed by the new take,
        // in the same commit as the re-arm. The prior Take's instances are torn
        // down by `reconcile_services` once the new Take exists, and the new
        // instances start empty — a Rerun never sees the prior Take's writes. Only
        // the rows are born here; launch and teardown ride the executor in the
        // scheduler's service reconcile. (A Retry stays in-Take, so it does
        // NOT bump the service generation — see `retry_step`.)
        //
        // A Fork Run approval gate the Rerun re-arms goes back to `Pending` in
        // this same commit, so it holds the new generation from its birth: no
        // service of the new Take launches on the old Take's release, and no
        // crash can leave the gate waiting while the old Take runs on
        // (git-bug 9e01721). In a Run with such a gate, only a Rerun whose new
        // generation has a Step to serve births one (ADR-0086 §9): a plan that
        // re-arms no gate runs nothing behind it; the Steps that still use the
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
            writes.extend(
                names
                    .into_iter()
                    .map(|name| InterventionWrite::BirthService {
                        take: cur + 1,
                        name: name.to_string(),
                    }),
            );
        }
        let intervention = RunIntervention {
            run: run.clone(),
            guard,
            at: now,
            writes,
        };
        Ok((plan, intervention))
    }

    /// A Retry's plan and every write of it, against the guard read first.
    async fn plan_retry(&self) -> Result<(RerunPlan, RunIntervention), RerunError> {
        let (db, run, target) = (self.db, self.run, self.target);
        let (guard, steps) = self.read().await?;
        refuse_expired_files(db, self.snapshots, run).await?;
        let target_step = steps
            .iter()
            .find(|s| &s.step == target)
            .expect("read checks it");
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
        refuse_kept_skipped(db, run, target_step, &steps).await?;
        // A Retry stays in its Take: a released Fork Run approval gate stays
        // released (ADR-0086 §9).
        let plan = plan_rerun_over(db, self.snapshots, run, target, &steps, false).await?;
        refuse_secret_inputs(db, run, &plan, self.by_app).await?;
        if let Some((step, services)) = uses_torn_down_service(db, run, &plan).await? {
            return Err(RerunError::ServicesTornDown { step, services });
        }
        // Attribution/audit fact — NOT a Take boundary (`deriveTakes` ignores it),
        // so the retried attempts land in the current Take's history.
        let now = self.clock.now().await;
        let head = EventPayload::StepRetryRequested {
            target: target.clone(),
            invalidated: plan.invalidated.clone(),
            by: self.by.map(str::to_string),
            widened: plan.widened.clone(),
            via: self.via.cloned(),
        };
        let grouped = self.db.run_concurrency(run).await?.is_some();
        let writes = self.rearm_writes(&guard, head, &plan, &steps, grouped, now);
        let intervention = RunIntervention {
            run: run.clone(),
            guard,
            at: now,
            writes,
        };
        Ok((plan, intervention))
    }

    /// The writes a Rerun and a Retry share, in journal order: the request
    /// (`head`), the reopen of a settled Run, the claim on the commit status
    /// name, each Step of the plan back to `Pending`, and the input
    /// signatures cleared.
    ///
    /// Each Step of the plan is re-armed from the status and Attempt it was
    /// read in, terminal or in flight, and one already `Pending` is required
    /// to be still `Pending` on the same Attempt: a Step that moved since the
    /// read makes the commit a `Conflict`, and the request plans again from
    /// the Step's live row. An in-flight Step re-armed here has its running
    /// attempt SUPERSEDED (ADR-0056 amendment): its Pod's teardown intent,
    /// its attempt stamped `Superseded` (never a green `failed:false`), and an
    /// `AttemptSuperseded` event ride its re-arm (git-bug 586187a). A gate
    /// still WAITING (Pending, open Attempt) has that wait closed: its
    /// premise is gone (its upstream, or the gate itself, is being re-run),
    /// so the next wait is a new Attempt with a fresh clock and its own
    /// approvals (slice b, criterion 3). A gate has no Pod, so nothing joins
    /// the teardown intent.
    ///
    /// The explicit target has its stored input signature cleared so
    /// admission never mistakes it for an unchanged descendant and skips it
    /// (ADR-0027); its descendants keep theirs, so they skip-if-unchanged once
    /// the target has re-run and its output is known. Every WIDENED step
    /// likewise (ADR-0061 s5): a widened step is upstream, so it is *not* a
    /// descendant of the target, and its stored signature still matches what
    /// it consumed last time (a re-run `clone` reproduces the same tree hash by
    /// construction). Left alone, admission would "skip — inputs unchanged" and
    /// carry the DEAD snapshot forward, and the widening would have achieved
    /// nothing.
    ///
    /// The set comes from the PLAN, not from a second `invalidation_set`
    /// call: the plan is what the request event records and (for a widened
    /// rerun) what the user was shown.
    fn rearm_writes(
        &self,
        guard: &RunGuard,
        head: EventPayload,
        plan: &RerunPlan,
        steps: &[StepRun],
        grouped: bool,
        now: Timestamp,
    ) -> Vec<InterventionWrite> {
        let run = self.run;
        let mut writes = vec![InterventionWrite::Journal(event(run, head, now))];
        // Reopen a settled run so admission picks the re-armed steps back
        // up. Out of a terminal status it tells the forge the run is going
        // again (red team A7): left at the settled run's verdict, a required
        // check read green — or red — for the whole rerun.
        //
        // A Run of a concurrency group that never started (no Step of it has
        // an Attempt: it ended queued, a newer Run of its group replaced it,
        // ADR-0092) reopens `Pending`, so admission takes it through the
        // group's slot like any queued Run instead of starting it beside the
        // holder.
        if guard.status.is_terminal() {
            let to = if grouped && steps.iter().all(|s| s.attempts.is_empty()) {
                RunStatus::Pending
            } else {
                RunStatus::Running
            };
            let (events, outbox) =
                run_transition_writes(run, guard, to, now, true, &[], Vec::new());
            writes.push(InterventionWrite::Run { to, events, outbox });
        }
        writes.push(InterventionWrite::ClaimStatusName(claim_status_message(
            run, guard, now,
        )));
        let superseded = |s: &StepRun, a: &Attempt| {
            event(
                run,
                EventPayload::AttemptSuperseded {
                    step: s.step.clone(),
                    attempt: a.id.clone(),
                    by: self.by.map(str::to_string),
                    via: self.via.cloned(),
                },
                now,
            )
        };
        for s in steps.iter().filter(|s| plan.invalidated.contains(&s.step)) {
            let mut change = StepChange {
                step: s.step.clone(),
                from: s.status,
                to: StepStatus::Pending,
                frontier: s.attempts.last().map(|a| a.id.clone()),
                stamp: None,
                events: Vec::new(),
                outbox: Vec::new(),
            };
            let wait = open_gate_attempt(s).filter(|_| s.status == StepStatus::Pending);
            if s.status != StepStatus::Pending {
                change.events.push(event(
                    run,
                    EventPayload::StepTransitioned {
                        step: s.step.clone(),
                        from: s.status,
                        to: StepStatus::Pending,
                    },
                    now,
                ));
            }
            if let Some(a) = in_flight_attempt(s).filter(|_| s.status == StepStatus::Running) {
                change.stamp = Some((
                    a.id.clone(),
                    AttemptStamp::Outcome(AttemptOutcome::Superseded),
                ));
                change.outbox.push(supersede_teardown_intent(
                    run,
                    self.target,
                    TeardownAttempt {
                        step: s.step.0.clone(),
                        attempt: a.id.0.clone(),
                    },
                    now,
                ));
                change.events.push(superseded(s, a));
            } else if let Some(a) = in_flight_attempt(s)
                .filter(|a| s.status == StepStatus::Succeeded && a.failure.is_none())
            {
                // An Attempt stored before Attempts had an outcome reads as
                // Running. On a Succeeded step it is the one that succeeded:
                // record that, so skip-if-unchanged can still skip the step.
                change.stamp = Some((
                    a.id.clone(),
                    AttemptStamp::Outcome(AttemptOutcome::Succeeded),
                ));
            }
            writes.push(InterventionWrite::Step(change));
            if let Some(a) = wait {
                writes.push(InterventionWrite::CloseWait {
                    step: s.step.clone(),
                    attempt: a.id.clone(),
                    outcome: AttemptOutcome::Superseded,
                    event: Some(superseded(s, a)),
                });
            }
        }
        writes.push(InterventionWrite::ClearInput(self.target.clone()));
        writes.extend(
            plan.widened
                .iter()
                .cloned()
                .map(InterventionWrite::ClearInput),
        );
        writes
    }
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
/// and only a Rerun brings up new ones. A `manual` gate rejected
/// earlier in the Run waits for a person whenever it is reached again
/// ([`GateAskedAgain`](crate::GateAskedAgain)).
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
    let request = RearmRequest {
        run,
        step: target,
        kind: RearmKind::Retry,
        unchanged_since: None,
        by: by.as_deref(),
        via: via.as_ref(),
        by_app: false,
    };
    Ok(rearm(db, clock, snapshots, request).await?.plan)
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

/// The Steps a Rerun or a Retry leaves Skipped (ADR 0093): each of
/// `guarded_off`, the Steps their `when:` skipped at creation
/// ([`guarded_off_steps`]), and each `Skipped` Step downstream of one,
/// which the scheduler skipped for that need.
fn skipped_by_when(
    steps: &[StepRun],
    guarded_off: &std::collections::HashSet<StepId>,
) -> std::collections::HashSet<StepId> {
    let mut out = std::collections::HashSet::new();
    for e in guarded_off {
        out.extend(crate::invalidation_set(e, steps).into_iter().filter(|d| {
            steps
                .iter()
                .any(|s| &s.step == d && s.status == StepStatus::Skipped)
        }));
    }
    out
}

/// The guarded-off Step that `step` needs, directly or through other Steps,
/// when `step` is not guarded off itself: one of the nearest by `needs`,
/// the least id among them. `None` when no Step it needs is guarded off.
/// Such a Step can never run in its Run (ADR 0093): the scheduler skips it
/// for that need, in every Take.
pub fn guarded_off_need(
    step: &StepId,
    steps: &[StepRun],
    guarded_off: &std::collections::HashSet<StepId>,
) -> Option<StepId> {
    if guarded_off.contains(step) {
        return None;
    }
    let by_id: HashMap<&StepId, &StepRun> = steps.iter().map(|s| (&s.step, s)).collect();
    let mut seen: std::collections::HashSet<&StepId> = std::collections::HashSet::new();
    let mut level: Vec<&StepId> = by_id
        .get(step)
        .map(|s| s.needs.iter().collect())
        .unwrap_or_default();
    while !level.is_empty() {
        if let Some(hit) = level
            .iter()
            .filter(|n| guarded_off.contains(**n))
            .min_by(|a, b| a.0.cmp(&b.0))
        {
            return Some((*hit).clone());
        }
        let mut next = Vec::new();
        for n in level {
            if seen.insert(n) {
                if let Some(s) = by_id.get(n) {
                    next.extend(s.needs.iter());
                }
            }
        }
        level = next;
    }
    None
}

/// The first `need` of `step` that is **not** in a non-failing terminal state
/// (`Succeeded`, `Skipped`, or an allowed failure) — a blocker for
/// a rerun/retry — or `None` when there is none. A Failed (or Cancelled, or
/// not-yet-terminal) dependency blocks; a Skipped one does not. Deterministic
/// order (the step's declared `needs`) so the rejection names a stable blocker.
fn blocking_dep(step: &StepRun, steps: &[StepRun]) -> Option<StepId> {
    let unblocking = |id: &StepId| {
        steps
            .iter()
            .find(|s| &s.step == id)
            .is_some_and(|s| s.meets_needs() || s.status == StepStatus::Skipped)
    };
    step.needs.iter().find(|d| !unblocking(d)).cloned()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: EventPayload) -> EventKind {
        EventKind {
            version: crate::EVENT_VERSION,
            run: RunId("r".into()),
            kind,
            at: Timestamp(0),
        }
    }

    fn skipped(step: &str) -> EventKind {
        ev(EventPayload::StepTransitioned {
            step: StepId(step.into()),
            from: StepStatus::Pending,
            to: StepStatus::Skipped,
        })
    }

    /// ADR 0093: a `StepGuardedOff` record names a guarded-off Step
    /// wherever it sits in the journal, even after events Run creation does
    /// not write; the skip beside it and other later skips do not count by
    /// position.
    #[test]
    fn a_guarded_off_record_counts_wherever_it_is() {
        let launched = ev(EventPayload::AttemptStarted {
            step: StepId("build".into()),
            attempt: AttemptId("a1".into()),
        });
        let events = vec![
            ev(EventPayload::RunCreated),
            launched,
            skipped("docs"),
            ev(crate::StepGuardedOff {
                step: StepId("docs".into()),
            }
            .payload()),
            skipped("test"),
        ];
        let mut v: Vec<String> = guarded_off_steps(&events)
            .into_iter()
            .map(|s| s.0)
            .collect();
        v.sort();
        assert_eq!(v, vec!["docs"]);
    }

    /// ADR 0093, a Run created before the `StepGuardedOff` record existed:
    /// with no record, only the skips Run creation journalled are guarded
    /// off. A skip after the Run's start, or after any launch when the start
    /// was not journalled, is the cascade's.
    #[test]
    fn guarded_off_steps_are_the_skips_before_anything_ran() {
        let started = ev(EventPayload::RunTransitioned {
            from: crate::RunStatus::Pending,
            to: crate::RunStatus::Running,
        });
        let launched = ev(EventPayload::AttemptStarted {
            step: StepId("build".into()),
            attempt: AttemptId("a1".into()),
        });
        let names = |events: &[EventKind]| {
            let mut v: Vec<String> = guarded_off_steps(events).into_iter().map(|s| s.0).collect();
            v.sort();
            v
        };
        let created = vec![
            ev(EventPayload::RunCreated),
            ev(EventPayload::Raw(serde_json::json!({ "trigger": {} }))),
            skipped("docs"),
        ];
        let mut with_start = created.clone();
        with_start.extend([started, skipped("report")]);
        assert_eq!(names(&with_start), vec!["docs"]);
        let mut without_start = created.clone();
        without_start.extend([launched, skipped("test")]);
        assert_eq!(names(&without_start), vec!["docs"]);
        // ADR-0094: a Step with no needs Skipped by condition on a first
        // pass whose start was not journalled is not guarded off, nor is
        // any skip after it.
        let mut by_condition = created;
        by_condition.extend([
            ev(crate::StepSkippedByCondition {
                step: StepId("apply".into()),
                condition: crate::GateCondition {
                    expression: "true".into(),
                    values: Default::default(),
                },
            }
            .payload()),
            skipped("apply"),
            skipped("after"),
        ]);
        assert_eq!(names(&by_condition), vec!["docs"]);
    }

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
            check_lane: None,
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
