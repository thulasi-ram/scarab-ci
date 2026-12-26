//! Gates: releasing, rejecting and approving them, plugin gates, and the scheduler's
//! evaluation of waiting gates.

use super::gate_wait::{gate_reached, is_gate_rearm, open_gate_attempt, wait_began_at};
use super::reach_condition::SkipWhenStep;
use super::run_status::{ensure_creation_finished, reopen};
use super::*;
pub use crate::event::GATE_NO_LONGER_NEEDED;
use crate::stores::{GateStore, JournalStore, StepStore};

/// Release a gate `step`: mark it Succeeded and resume its suspended run so the
/// DAG continues (ADR-0008, 0011). Needs only the [`Db`] + [`Clock`] ports (no
/// executor), so the API role calls it directly. Exactly-once — a second
/// release finds the step already terminal (a no-op) and resumes nothing.
///
/// The gate must be **reached** — every need Succeeded — or this is
/// [`RerunError::GateNotReached`]: releasing it earlier would run its
/// dependents before, or beside, the work it guards. Its open wait is closed
/// `Succeeded` and the verdict journalled ([`resolve_gate`]). A reached gate
/// with **no** open Attempt — a run suspended before gate Attempts existed, or
/// one the scheduler has not visited since its needs finished — still
/// releases: the Attempt is minted already closed, its `started_at` derived
/// exactly as [`wait_began_at`] would have.
///
/// The run reopens `Suspended → Running` only when something is runnable
/// after the release; one that leaves only other gate waits stays suspended.
pub async fn release_gate(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    step: &StepId,
    wait: Option<&AttemptId>,
) -> Result<(), RerunError> {
    ensure_creation_finished(db, run).await?;
    // The target must be a known gate step.
    let steps = db.steps_of_run(run).await?;
    let Some(gate) = steps.iter().find(|s| &s.step == step && s.is_gate()) else {
        return Err(RerunError::StepNotFound(step.clone()));
    };
    if gate.status == StepStatus::Pending && !gate_reached(gate, &steps) {
        return Err(RerunError::GateNotReached { step: step.clone() });
    }
    if gate.status == StepStatus::Pending {
        ensure_waiting_on(gate, wait)?;
    } else {
        ensure_released_by(gate, wait)?;
    }

    let verdict = GateVerdict {
        passed: true,
        reason: "released".to_string(),
        expired: false,
    };
    // Already resolved (or never gated) — exactly-once: do not resume again.
    // Fenced on `wait` when one is named: a wait closed since is not
    // released, and the gate's next wait is not either.
    if !resolve_gate(db, clock, run, gate, &verdict, None, None, wait.cloned()).await? {
        if wait.is_none() {
            return Ok(());
        }
        let steps = db.steps_of_run(run).await?;
        return match steps.iter().find(|s| &s.step == step) {
            Some(now) => ensure_released_by(now, wait),
            None => Err(RerunError::StepNotFound(step.clone())),
        };
    }
    reopen_if_runnable(db, clock, run).await
}

/// Refuse a decision about wait `wait` of `gate` (a `Pending` gate) when
/// it is not the gate's open wait ([`RerunError::StaleWait`]). `None`
/// names no wait and is not checked.
fn ensure_waiting_on(gate: &StepRun, wait: Option<&AttemptId>) -> Result<(), RerunError> {
    match wait {
        Some(w) if open_gate_attempt(gate).map(|a| &a.id) != Some(w) => {
            Err(RerunError::StaleWait {
                step: gate.step.clone(),
                wait: w.clone(),
            })
        }
        _ => Ok(()),
    }
}

/// Refuse a release naming wait `wait` of `gate` (a gate that no longer
/// waits) unless that wait released it: a repeat of the release that
/// decided it is a no-op, and a release naming any other wait, or a gate
/// that failed, is [`RerunError::StaleWait`]. `None` names no wait and is
/// not checked.
fn ensure_released_by(gate: &StepRun, wait: Option<&AttemptId>) -> Result<(), RerunError> {
    match wait {
        Some(w)
            if gate.status != StepStatus::Succeeded
                || gate.attempts.last().map(|a| &a.id) != Some(w) =>
        {
            Err(RerunError::StaleWait {
                step: gate.step.clone(),
                wait: w.clone(),
            })
        }
        _ => Ok(()),
    }
}

/// Who rejects a gate, and why, for [`reject_gate`].
pub struct GateRejection<'a> {
    pub by: &'a str,
    pub reason: &'a str,
    /// The token the request came with; `None` for a session, or for a
    /// rejection no request made.
    pub via: Option<DelegationTrail>,
    /// The wait the rejection is for; `None` for whichever is open.
    pub wait: Option<&'a AttemptId>,
}

/// Reject gate `step`: fail its wait **with a reason** (slice b, criterion 3;
/// ADR-0070 §9 "a rejected approval asks again"). Returns whether this call
/// resolved it (`false`: a racing resolver got there first).
///
/// Any gate kind can be rejected ([`RerunError::NotARejectableGate`] for a
/// plain step). Only while it waits: `Pending`
/// ([`RerunError::GateNotPending`]) and reached
/// ([`RerunError::GateNotReached`]).
///
/// The wait's Attempt fails with [`FailureKind::Gate`] and the detail
/// `rejected by {by}: {reason}`; `GateResolved { passed: false, reason, by }`
/// and `StepTransitioned → Failed` are journalled. The gate's dependents are
/// Skipped on the next pass and the Run settles `Failed` — a verdict, never
/// `DeadLettered`, never auto-retried. The wait's approvals stay in the log;
/// a [`retry_step`] of the gate opens a new wait with a fresh clock and none
/// of them.
pub async fn reject_gate(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    step: &StepId,
    rejection: GateRejection<'_>,
) -> Result<bool, RerunError> {
    let GateRejection {
        by,
        reason,
        via,
        wait,
    } = rejection;
    ensure_creation_finished(db, run).await?;
    let steps = db.steps_of_run(run).await?;
    let Some(gate) = steps.iter().find(|s| &s.step == step) else {
        return Err(RerunError::StepNotFound(step.clone()));
    };
    if !matches!(
        gate.gate_kind.as_deref(),
        Some("manual") | Some("timer") | Some("external") | Some("plugin")
    ) {
        return Err(RerunError::NotARejectableGate(step.clone()));
    }
    if gate.status != StepStatus::Pending {
        return Err(RerunError::GateNotPending {
            step: step.clone(),
            status: gate.status,
        });
    }
    if !gate_reached(gate, &steps) {
        return Err(RerunError::GateNotReached { step: step.clone() });
    }
    ensure_waiting_on(gate, wait)?;
    let verdict = GateVerdict {
        passed: false,
        reason: reason.to_string(),
        expired: false,
    };
    let resolved = resolve_gate(
        db,
        clock,
        run,
        gate,
        &verdict,
        Some(by.to_string()),
        via,
        wait.cloned(),
    )
    .await?;
    if resolved {
        reopen_if_runnable(db, clock, run).await?;
    }
    Ok(resolved)
}

/// A plugin's answer to one of its gates (ADR-0076 §7).
#[derive(Debug, Clone)]
pub struct PluginGateVerdict {
    /// `true` releases the gate with `outputs`; `false` fails it with
    /// `reason`.
    pub passed: bool,
    /// Why the gate failed (required, already bounded, when `passed` is
    /// false).
    pub reason: Option<String>,
    /// The outputs of a release, checked here against what the gate
    /// declares.
    pub outputs: serde_json::Map<String, serde_json::Value>,
}

/// Why a plugin's answer to a gate was not taken (ADR-0076 §7).
#[derive(Debug, thiserror::Error)]
pub enum PluginGateError {
    /// No such gate for this releaser: an unknown step, a gate of another
    /// kind (a manual gate never takes a plugin's answer), or a plugin gate
    /// another installation releases. One answer for all of them, so a
    /// plugin learns nothing about gates that are not its own.
    #[error("no such plugin gate")]
    NotFound,
    /// The gate is not waiting on this answer: not reached, already
    /// resolved, or `attempt` is not its open wait (superseded or retried).
    #[error("the gate is not waiting on this answer: {0}")]
    NotWaiting(String),
    /// The wait passed its `gate.expires_after`; the scheduler fails it.
    #[error("the gate expired {0}s after its needs finished; it can no longer be released")]
    Expired(i64),
    /// The outputs do not match what the gate declares.
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Db(#[from] DbError),
}

/// Whether `step` of `run` is a gate of kind `plugin` that `releaser`
/// (`plugin:<installation>`) releases (ADR-0076 §7). The caller decides
/// this before any other check on the gate, and answers "no such gate" when
/// it is false, so a plugin learns nothing about gates that are not its own:
/// not their kind, state, expiry, library or Environment. The caller checks
/// the Run's org.
pub async fn releases_plugin_gate(
    db: &dyn Db,
    run: &RunId,
    step: &StepId,
    releaser: &str,
) -> Result<bool, DbError> {
    let is_plugin_gate = db
        .steps_of_run(run)
        .await?
        .iter()
        .any(|s| &s.step == step && s.gate_kind.as_deref() == Some("plugin"));
    Ok(is_plugin_gate && db.gate_releaser(run, step).await?.as_deref() == Some(releaser))
}

/// Resolve plugin gate `step` of `run` as `releaser` (`plugin:<installation>`)
/// answering its wait `attempt` (ADR-0076 §7). The machine path: no
/// approval, no step-up. Taken only when the gate is of kind `plugin`, names
/// `releaser`, is reached and still waits on `attempt`, and has not passed
/// its expiry; a release's outputs must be exactly what the gate declares,
/// of their types. The verdict is journalled `by` the releaser and fenced on
/// `attempt`, so an answer to a superseded or retried wait is dropped.
/// Returns whether this call resolved the gate (`false`: a racing resolver
/// got there first). The caller checks the Run's org.
pub async fn resolve_plugin_gate(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    step: &StepId,
    releaser: &str,
    attempt: &AttemptId,
    verdict: PluginGateVerdict,
) -> Result<bool, PluginGateError> {
    let steps = db.steps_of_run(run).await?;
    let Some(gate) = steps
        .iter()
        .find(|s| &s.step == step && s.gate_kind.as_deref() == Some("plugin"))
    else {
        return Err(PluginGateError::NotFound);
    };
    if !releases_plugin_gate(db, run, step, releaser).await? {
        return Err(PluginGateError::NotFound);
    }
    if gate.status != StepStatus::Pending {
        return Err(PluginGateError::NotWaiting(format!(
            "it is {:?}",
            gate.status
        )));
    }
    if !gate_reached(gate, &steps) {
        return Err(PluginGateError::NotWaiting("it is not reached yet".into()));
    }
    let open = open_gate_attempt(gate)
        .ok_or_else(|| PluginGateError::NotWaiting("it has no open wait".into()))?;
    if &open.id != attempt {
        return Err(PluginGateError::NotWaiting(format!(
            "its open wait is `{}`, not `{}`",
            open.id.0, attempt.0
        )));
    }
    let now = clock.now().await;
    let expiry = db
        .run_ir(run)
        .await?
        .as_ref()
        .and_then(|ir| crate::render::ir_step(ir, step))
        .and_then(scarab_pipeline::stored_gate)
        .and_then(|g| g.expires_after)
        .map(i64::from);
    if let Some(secs) = expiry {
        if now.0 >= open.started_at.0.saturating_add(secs.saturating_mul(1000)) {
            return Err(PluginGateError::Expired(secs));
        }
    }
    let (reason, outputs) = if verdict.passed {
        let declared = crate::render::gate_declared_outputs(db, run, step)
            .await?
            .ok_or(PluginGateError::NotFound)?;
        let outputs = scarab_pipeline::check_gate_outputs(&declared, &verdict.outputs)
            .map_err(PluginGateError::Invalid)?;
        (format!("released by {releaser}"), Some(outputs))
    } else {
        let reason = verdict
            .reason
            .filter(|r| !r.trim().is_empty())
            .ok_or_else(|| PluginGateError::Invalid("a fail needs a reason".into()))?;
        (reason, None)
    };
    let res = GateResolution {
        passed: verdict.passed,
        reason,
        expired: false,
        by: Some(releaser.to_string()),
        via: None,
        fence: Some(attempt.clone()),
        legacy_started_at: now,
        at: now,
        outputs,
        condition: None,
    };
    let resolved = db.resolve_gate_wait(run, step, &res).await?.is_some();
    if resolved {
        reopen_if_runnable(db, clock, run)
            .await
            .map_err(|e| match e {
                RerunError::Db(e) => PluginGateError::Db(e),
                other => PluginGateError::NotWaiting(other.to_string()),
            })?;
    }
    Ok(resolved)
}

/// Store `releaser`'s note on plugin gate `step` of `run`: why its open wait
/// `attempt` is not answered yet (git-bug 9f76ee1). The same ownership and
/// wait checks as [`resolve_plugin_gate`] (a gate that is not the caller's
/// is [`PluginGateError::NotFound`]; a closed or superseded wait is
/// [`PluginGateError::NotWaiting`]), and nothing else: a note never moves
/// the gate. The caller checks the Run's org and the note's size.
pub async fn note_plugin_gate(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    step: &StepId,
    releaser: &str,
    attempt: &AttemptId,
    note: &str,
) -> Result<(), PluginGateError> {
    let steps = db.steps_of_run(run).await?;
    let Some(gate) = steps
        .iter()
        .find(|s| &s.step == step && s.gate_kind.as_deref() == Some("plugin"))
    else {
        return Err(PluginGateError::NotFound);
    };
    if !releases_plugin_gate(db, run, step, releaser).await? {
        return Err(PluginGateError::NotFound);
    }
    if gate.status != StepStatus::Pending || !gate_reached(gate, &steps) {
        return Err(PluginGateError::NotWaiting("it has no open wait".into()));
    }
    let open = open_gate_attempt(gate)
        .ok_or_else(|| PluginGateError::NotWaiting("it has no open wait".into()))?;
    if &open.id != attempt {
        return Err(PluginGateError::NotWaiting(format!(
            "its open wait is `{}`, not `{}`",
            open.id.0, attempt.0
        )));
    }
    let now = clock.now().await;
    if !db.set_gate_wait_note(run, step, attempt, note, now).await? {
        return Err(PluginGateError::NotWaiting("it has no open wait".into()));
    }
    Ok(())
}

/// Reopen a `Suspended` run once something besides gate waits is outstanding
/// (a gate just resolved). A run that still has only gate waits stays
/// suspended — it bills no budget — and the next tick reopens it if needed.
async fn reopen_if_runnable(db: &dyn Db, clock: &dyn Clock, run: &RunId) -> Result<(), RerunError> {
    if db.run_status(run).await? != Some(RunStatus::Suspended) {
        return Ok(());
    }
    let steps = db.steps_of_run(run).await?;
    if !only_gate_waits(db, run, &steps, &mut ForkGates::default()).await? {
        reopen(db, clock, run, RunStatus::Suspended, RunStatus::Running).await?;
    }
    Ok(())
}

/// How one gate wait resolved (slice b, criterion 3).
struct GateVerdict {
    /// `true` → the gate step goes `Succeeded`; `false` → `Failed` with
    /// [`FailureKind::Gate`].
    passed: bool,
    /// The human line journalled on `GateResolved` (and, on a failure, the
    /// Attempt's `failure_detail`).
    reason: String,
    /// The failure is a `gate.expires_after` deadline — also emit the legacy
    /// `GateExpired` fact.
    expired: bool,
}

/// Whether `step`, a Step of a stored IR read as JSON, is a Fork Run approval
/// gate (ADR-0086 §9): an `origin` link of that kind. Never an Environment
/// approval gate (`StepSpec::counts_as_environment_approval_gate`).
pub(super) fn is_fork_run_approval_gate(step: &serde_json::Value) -> bool {
    step.get("origin")
        .and_then(|o| o.as_array())
        .into_iter()
        .flatten()
        .any(|link| {
            link.get("kind").and_then(|k| k.as_str())
                == Some(scarab_pipeline::FORK_RUN_APPROVAL_GATE_KIND)
        })
}

/// The ids of the Fork Run approval gates (ADR-0086 §9) of the Run whose
/// stored IR is `ir`, read as JSON.
pub(super) fn fork_run_approval_gate_ids(ir: &serde_json::Value) -> Vec<StepId> {
    ir.get("steps")
        .and_then(|s| s.as_array())
        .into_iter()
        .flatten()
        .filter(|s| is_fork_run_approval_gate(s))
        .filter_map(|s| s.get("id").and_then(|i| i.as_str()))
        .map(|id| StepId(id.to_string()))
        .collect()
}

/// The `needs` edges of a Run's Steps, by id, read once per pass: from its
/// step rows (admission, a Rerun) or from its stored IR read as JSON (the
/// shared-service hold, which reads the IR as the definition of the Run).
pub(super) struct NeedsGraph<'a> {
    needs: HashMap<&'a str, Vec<&'a str>>,
}

impl<'a> NeedsGraph<'a> {
    pub(super) fn of_rows(steps: &'a [StepRun]) -> Self {
        let needs = steps
            .iter()
            .map(|s| {
                (
                    s.step.0.as_str(),
                    s.needs.iter().map(|n| n.0.as_str()).collect(),
                )
            })
            .collect();
        NeedsGraph { needs }
    }

    pub(super) fn of_ir(ir: &'a serde_json::Value) -> Self {
        let needs = ir
            .get("steps")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let id = s.get("id")?.as_str()?;
                let needs = s
                    .get("needs")
                    .and_then(|n| n.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|n| n.as_str())
                    .collect();
                Some((id, needs))
            })
            .collect();
        NeedsGraph { needs }
    }

    /// The members of `gates`, the Run's Fork Run approval gates, upstream
    /// of `step` through `needs`. A Step may start only while each of them
    /// has Succeeded, and never once one has ended otherwise: admission
    /// reads this for the Step, and the shared-service hold for the Steps
    /// that use a service, so the two agree. Its direct `needs` alone do not
    /// say it: a Rerun puts a gate back to `Pending` without re-arming every
    /// Step behind it.
    pub(super) fn fork_gates_upstream<'g>(
        &self,
        step: &str,
        gates: &'g [StepId],
    ) -> Vec<&'g StepId> {
        if gates.is_empty() {
            return Vec::new();
        }
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut stack: Vec<&str> = self.needs.get(step).cloned().unwrap_or_default();
        while let Some(id) = stack.pop() {
            if seen.insert(id) {
                stack.extend(self.needs.get(id).into_iter().flatten());
            }
        }
        gates
            .iter()
            .filter(|g| seen.contains(g.0.as_str()))
            .collect()
    }
}

/// The Run's Fork Run approval gates (ADR-0086 §9), read from its stored IR
/// at most once per pass, and only for a snapshot with a gate that has not
/// Succeeded: while every gate has, none holds anything.
#[derive(Default)]
pub(super) struct ForkGates(Option<Vec<StepId>>);

impl ForkGates {
    /// The Fork Run approval gates that can hold a Step of `steps`.
    pub(super) async fn of(
        &mut self,
        db: &dyn Db,
        run: &RunId,
        steps: &[StepRun],
    ) -> Result<Vec<StepId>, DbError> {
        if !steps
            .iter()
            .any(|s| s.is_gate() && s.status != StepStatus::Succeeded)
        {
            return Ok(Vec::new());
        }
        if self.0.is_none() {
            let ir = db.run_ir(run).await?;
            self.0 = Some(
                ir.map(|ir| fork_run_approval_gate_ids(&ir))
                    .unwrap_or_default(),
            );
        }
        Ok(self.0.clone().unwrap_or_default())
    }
}

/// Whether the only outstanding work in `steps` is gate waits
/// ([`GateHolds::only_waits_outstanding`]). The IR is read only when the
/// direct `needs` alone do not say so: without the Fork Run approval gates
/// fewer Steps count as held, so a `true` from them stands.
pub(super) async fn only_gate_waits(
    db: &dyn Db,
    run: &RunId,
    steps: &[StepRun],
    fork_gates: &mut ForkGates,
) -> Result<bool, DbError> {
    // The unneeded marks are read as admission reads them: a gate Skipped as
    // no longer needed is not refused, so a Step that needs it does not
    // count as outstanding work, and the Run does not reopen for it.
    if GateHolds::new(steps, Vec::new())
        .reading_unneeded(db, run)
        .await?
        .only_waits_outstanding()
    {
        return Ok(true);
    }
    let gates = fork_gates.of(db, run, steps).await?;
    if gates.is_empty() {
        return Ok(false);
    }
    Ok(GateHolds::new(steps, gates)
        .reading_unneeded(db, run)
        .await?
        .only_waits_outstanding())
}

/// Where a Step stands behind the Run's Fork Run approval gates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ForkHold {
    /// Every such gate upstream of it has Succeeded, or there is none.
    Clear,
    /// One has not Succeeded and was not refused: it waits, is not reached
    /// yet, or was Skipped as no longer needed, and the next pass puts it
    /// back to `Pending`.
    Waits,
    /// One was refused: rejected, expired, cancelled, or Skipped for a need
    /// that did not succeed.
    Refused,
}

/// What a Run's gates hold, over one snapshot of its Steps. Admission, the
/// suspend check and [`settle_unneeded_gates`](Scheduler::settle_unneeded_gates)
/// read it, so a Step one of them counts as held behind a gate, the others
/// count as held too.
pub(super) struct GateHolds<'a> {
    steps: &'a [StepRun],
    status: HashMap<&'a StepId, StepStatus>,
    /// The Steps that meet their dependents' need ([`StepRun::meets_needs`]).
    met: std::collections::HashSet<&'a StepId>,
    graph: NeedsGraph<'a>,
    fork_gates: Vec<StepId>,
    /// The gates Skipped as no longer needed ([`GATE_NO_LONGER_NEEDED`]);
    /// empty unless [`reading_unneeded`](Self::reading_unneeded) read them.
    unneeded: std::collections::HashSet<StepId>,
}

impl<'a> GateHolds<'a> {
    /// `fork_gates` from [`ForkGates::of`] over the same `steps`.
    pub(super) fn new(steps: &'a [StepRun], fork_gates: Vec<StepId>) -> Self {
        GateHolds {
            steps,
            status: steps.iter().map(|s| (&s.step, s.status)).collect(),
            met: steps
                .iter()
                .filter(|s| s.meets_needs())
                .map(|s| &s.step)
                .collect(),
            graph: NeedsGraph::of_rows(steps),
            fork_gates,
            unneeded: std::collections::HashSet::new(),
        }
    }

    /// Also tell a gate Skipped as no longer needed from one that was
    /// refused, from the event log. The log is read only when a `Pending`
    /// Step needs a `Skipped` gate or has one upstream: a Step re-armed
    /// between a pass's settle and its admission.
    pub(super) async fn reading_unneeded(
        mut self,
        db: &dyn Db,
        run: &RunId,
    ) -> Result<Self, DbError> {
        let skipped: Vec<&StepId> = self
            .steps
            .iter()
            .filter(|s| s.is_gate() && s.status == StepStatus::Skipped)
            .map(|s| &s.step)
            .collect();
        let behind_skipped = |s: &&StepRun| {
            s.needs.iter().any(|n| skipped.contains(&n))
                || self
                    .graph
                    .fork_gates_upstream(&s.step.0, &self.fork_gates)
                    .into_iter()
                    .any(|g| skipped.contains(&g))
        };
        if !self
            .steps
            .iter()
            .filter(|s| s.status == StepStatus::Pending)
            .any(|s| behind_skipped(&s))
        {
            return Ok(self);
        }
        let events = db.events(run).await?;
        let unneeded = skipped
            .into_iter()
            .filter(|g| skipped_as_unneeded(&events, g))
            .cloned()
            .collect();
        self.unneeded = unneeded;
        Ok(self)
    }

    fn status(&self, id: &StepId) -> StepStatus {
        self.status.get(id).copied().unwrap_or(StepStatus::Pending)
    }

    /// Whether `id` ended without meeting its dependents' need and was not
    /// merely Skipped as no longer needed: what needs it will never run. An
    /// allowed failure meets it.
    fn refused(&self, id: &StepId) -> bool {
        let s = self.status(id);
        s.is_terminal() && !self.met(id) && !self.unneeded.contains(id)
    }

    /// Whether `id` Succeeded or is an allowed failure.
    fn met(&self, id: &StepId) -> bool {
        self.met.contains(id)
    }

    /// Whether a need of `step` was refused, so `step` is Skipped.
    pub(super) fn need_refused(&self, step: &StepRun) -> bool {
        step.needs.iter().any(|n| self.refused(n))
    }

    /// Where `step` stands behind the Fork Run approval gates upstream of
    /// it, through `needs`. Its direct `needs` alone do not say it: a Rerun
    /// puts a gate back to `Pending` without re-arming every Step behind it.
    pub(super) fn fork_hold(&self, step: &StepId) -> ForkHold {
        let up = self.graph.fork_gates_upstream(&step.0, &self.fork_gates);
        if up.iter().any(|g| self.refused(g)) {
            ForkHold::Refused
        } else if up.iter().any(|g| self.status(g) != StepStatus::Succeeded) {
            ForkHold::Waits
        } else {
            ForkHold::Clear
        }
    }

    /// The Steps gate `gate` holds: those that need it and, for a Fork Run
    /// approval gate, every Step it is upstream of.
    fn held_by(&self, gate: &'a StepId) -> impl Iterator<Item = &'a StepRun> + '_ {
        let fork = self.fork_gates.contains(gate);
        self.steps.iter().filter(move |s| {
            s.needs.contains(gate)
                || (fork
                    && !self
                        .graph
                        .fork_gates_upstream(&s.step.0, std::slice::from_ref(gate))
                        .is_empty())
        })
    }

    /// Suspend predicate (slice b, criterion 3): the run may suspend iff at
    /// least one step is **waiting** — a gate that is Pending with every
    /// need Succeeded — no step is `Ready`/`Running`, and every other
    /// non-terminal step is held behind a waiting one: transitively, through
    /// non-terminal `needs`, or by a Fork Run approval gate upstream that
    /// has not Succeeded ([`fork_hold`](Self::fork_hold), as admission holds
    /// it). A step held for any other reason — a `uses:` readiness hold, a
    /// Pending step a dead upstream will Skip next pass, even one that is
    /// also behind a waiting gate — keeps the run `Running`: only a gate wait
    /// is a near-zero-cost durable wait (re-evaluated every pass, Suspended
    /// or not).
    pub(super) fn only_waits_outstanding(&self) -> bool {
        let steps = self.steps;
        let by_id: HashMap<&StepId, &StepRun> = steps.iter().map(|s| (&s.step, s)).collect();
        let met = |id: &StepId| self.met(id);
        let waiting: std::collections::HashSet<&StepId> = steps
            .iter()
            .filter(|s| s.status == StepStatus::Pending && s.needs.iter().all(met) && s.is_gate())
            .map(|s| &s.step)
            .collect();
        if waiting.is_empty() {
            return false;
        }
        let mut memo: HashMap<&StepId, bool> = HashMap::new();
        for s in steps {
            if s.status.is_terminal() || waiting.contains(&s.step) {
                continue;
            }
            if s.status != StepStatus::Pending {
                return false; // Ready or Running: real work is in flight.
            }
            // A need was refused: admission Skips the Step, and then a gate
            // it waits on may be no longer needed (git-bug 92fb685).
            if self.need_refused(s) {
                return false;
            }
            if !behind_waiting_gate(&s.step, &by_id, &waiting, &mut memo)
                && self.fork_hold(&s.step) != ForkHold::Waits
            {
                return false;
            }
        }
        true
    }
}

/// A gate's settings that live only in the run's IR (see
/// `Scheduler::gate_settings`).
#[derive(Debug, Clone, Default)]
struct GateSettings {
    /// `gate.expires_after`, seconds.
    expires_after_secs: Option<i64>,
    /// A `manual` gate that may be an Environment approval gate (ADR-0078):
    /// marked one, or of a Run created before the mark existed, and never a
    /// Fork Run approval gate. Its approvals may have met the rules with a
    /// wait timer still running.
    environment_approval: bool,
    /// A `manual` gate's `gate.approve_when` (ADR-0091 §2), decided when it
    /// is reached ([`decide_gate_condition`](Scheduler::decide_gate_condition)),
    /// and whether the gate may be an Environment approval gate of a Run an
    /// Environment governs, which a condition never approves.
    approve_when: Option<(String, bool)>,
    /// The gate's `skip_when` (ADR-0094), decided when it is reached, before
    /// its `approve_when` and its wait.
    skip_when: Option<String>,
}

/// The distinct principals who approved gate `step` **in its current wait**,
/// in approval order (ADR-0037; ADR-0070 §9 "a rejected approval asks
/// again"). Only `GateApproved` events appended after the gate's latest re-arm
/// count — by event *position*, never by time, so two facts in the same
/// millisecond still order correctly. An approval given to a wait that expired
/// and was retried does not carry into the retry.
///
/// The single definition both the engine's dedup and the server's quorum read.
pub fn gate_approvers(events: &[EventKind], step: &StepId) -> Vec<String> {
    let from = events
        .iter()
        .rposition(|e| is_gate_rearm(&e.kind, step))
        .map_or(0, |i| i + 1);
    let mut seen: Vec<String> = Vec::new();
    for e in &events[from..] {
        if let EventPayload::GateApproved { step: s, by, .. } = &e.kind {
            if s == step && !seen.contains(by) {
                seen.push(by.clone());
            }
        }
    }
    seen
}

/// What an Environment approval gate's current wait recorded when its
/// approvals met the Environment's rules (ADR-0078 §4): see
/// [`EventPayload::EnvironmentApprovalMet`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentApproval {
    pub approvers: Vec<String>,
    pub required: Option<u32>,
    /// Unix ms: the earliest the gate releases.
    pub release_at: i64,
}

/// The latest [`EnvironmentApproval`] of gate `step` since its latest re-arm
/// (so of its current wait, or of the wait that released it), by event
/// position like [`gate_approvers`]. `None` when its approvals have not met
/// the rules in that wait, or it released before this record existed.
pub fn environment_approval_met(
    events: &[EventKind],
    step: &StepId,
) -> Option<EnvironmentApproval> {
    let from = events
        .iter()
        .rposition(|e| is_gate_rearm(&e.kind, step))
        .map_or(0, |i| i + 1);
    events[from..].iter().rev().find_map(|e| match &e.kind {
        EventPayload::EnvironmentApprovalMet {
            step: s,
            approvers,
            required,
            release_at,
        } if s == step => Some(EnvironmentApproval {
            approvers: approvers.clone(),
            required: *required,
            release_at: *release_at,
        }),
        _ => None,
    })
}

/// When gate `step` last passed: the time of its latest `GateResolved {
/// passed: true }`, or of a `GateReleased` journalled before verdicts were.
/// `None` when it never passed.
pub fn gate_released_at(events: &[EventKind], step: &StepId) -> Option<Timestamp> {
    events.iter().rev().find_map(|e| match &e.kind {
        EventPayload::GateResolved {
            step: s,
            passed: true,
            ..
        }
        | EventPayload::GateReleased { step: s }
            if s == step =>
        {
            Some(e.at)
        }
        _ => None,
    })
}

/// Resolve gate `gate` per `verdict` — the ONE place a gate wait ends, shared
/// by the scheduler's per-gate evaluation (`fence = Some(open attempt)`) and
/// the API's [`release_gate`] / [`reject_gate`] (`fence = None`). A thin
/// wrapper over [`GateStore::resolve_gate_wait`], which does all of it in one
/// transaction: close the wait's Attempt (or, unfenced with none open, mint
/// one already closed), CAS the gate `Pending → Succeeded|Failed`, and journal
/// [`gate_resolution_events`](crate::gate_resolution_events). A racing
/// resolver, a superseded or cancelled fence, or a gate no longer `Pending`
/// writes nothing.
///
/// Returns whether this call resolved it.
///
/// [`GateStore::resolve_gate_wait`]: crate::stores::GateStore::resolve_gate_wait
#[allow(clippy::too_many_arguments)] // the verdict's arguments plus who decided and how
async fn resolve_gate(
    db: &(impl GateStore + JournalStore + ?Sized),
    clock: &dyn Clock,
    run: &RunId,
    gate: &StepRun,
    verdict: &GateVerdict,
    by: Option<String>,
    via: Option<DelegationTrail>,
    fence: Option<AttemptId>,
) -> Result<bool, DbError> {
    let now = clock.now().await;
    // Only an unfenced resolve can mint a closed Attempt; it gets the clock
    // start the scheduler would have frozen on the wait.
    let legacy_started_at = match fence {
        Some(_) => now,
        None => wait_began_at(&db.events(run).await?, gate, now),
    };
    let res = GateResolution {
        passed: verdict.passed,
        reason: verdict.reason.clone(),
        expired: verdict.expired,
        by,
        via,
        fence,
        legacy_started_at,
        at: now,
        outputs: None,
        condition: None,
    };
    Ok(db.resolve_gate_wait(run, &gate.step, &res).await?.is_some())
}

/// Close a gate's still-open wait as `Superseded` (no Pod to tear down — a
/// gate launches none). Used when the wait's premise is gone: an upstream (or
/// the gate itself) was re-armed while it waited. The `AttemptSuperseded`
/// event is a re-arm boundary ([`is_gate_rearm`]), so the next wait is a new
/// Attempt with a fresh clock and its own approvals. It is appended in the
/// same transaction, and only when this call closed the wait: `false` means
/// the wait had already ended (a concurrent resolve or cancel).
pub(super) async fn supersede_gate_attempt(
    db: &dyn StepStore,
    clock: &dyn Clock,
    run: &RunId,
    step: &StepId,
    attempt: &AttemptId,
    by: Option<&str>,
    via: Option<&DelegationTrail>,
) -> Result<bool, DbError> {
    let now = clock.now().await;
    let event = EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::AttemptSuperseded {
            step: step.clone(),
            attempt: attempt.clone(),
            by: by.map(str::to_string),
            via: via.cloned(),
        },
        at: now,
    };
    db.close_running_attempt(run, step, attempt, AttemptOutcome::Superseded, Some(&event))
        .await
}

/// Whether gate `step`'s current `Skipped` is the "no longer needed" skip:
/// its latest move to `Skipped` is the one journalled with a `StepSkipped`
/// carrying [`GATE_NO_LONGER_NEEDED`], and no re-arm follows it. A re-arm is
/// a transition to `Pending`: every Rerun and Retry that re-arms a gate
/// journals one. A Rerun that names the gate in its `invalidated` without
/// one did not re-arm it (it read the gate `Pending` before a pass skipped
/// it), so it does not end this skip (9f602b4). A later skip without a
/// `StepSkipped` (a dead upstream) is not this skip.
fn skipped_as_unneeded(events: &[EventKind], step: &StepId) -> bool {
    // The unneeded skip journals `StepSkipped` and then its transition, so a
    // transition to `Skipped` is that skip only when the step's previous
    // event is that `StepSkipped`.
    let mut skipped_without_reason = false;
    for e in events.iter().rev() {
        match &e.kind {
            EventPayload::StepSkipped { step: s, reason } if s == step => {
                return reason == GATE_NO_LONGER_NEEDED;
            }
            EventPayload::StepTransitioned { step: s, to, .. } if s == step => {
                if skipped_without_reason || *to != StepStatus::Skipped {
                    return false;
                }
                skipped_without_reason = true;
            }
            _ => {}
        }
    }
    false
}

/// Is `id` transitively behind a waiting gate — some need is one, or is a
/// non-terminal step that itself is? Memoised; a (never-valid) cycle reads as
/// "not behind", which keeps the run Running rather than wrongly suspending.
fn behind_waiting_gate<'a>(
    id: &'a StepId,
    by_id: &HashMap<&'a StepId, &'a StepRun>,
    waiting: &std::collections::HashSet<&'a StepId>,
    memo: &mut HashMap<&'a StepId, bool>,
) -> bool {
    if let Some(&b) = memo.get(id) {
        return b;
    }
    memo.insert(id, false);
    let Some(step) = by_id.get(id).copied() else {
        return false;
    };
    let behind = step.needs.iter().any(|n| {
        waiting.contains(n)
            || by_id.get(n).is_some_and(|ns| {
                !ns.status.is_terminal() && behind_waiting_gate(&ns.step, by_id, waiting, memo)
            })
    });
    memo.insert(id, behind);
    behind
}

/// The open wait of `manual` gate `step` among `steps` (its Run's), as an
/// approval needs it: the step exists ([`RerunError::StepNotFound`], a
/// 404), is a `manual` gate ([`RerunError::NotAManualGate`]: timer and
/// external gates are released by other means, ADR-0034), is `Pending`
/// ([`RerunError::GateNotPending`]: a skipped, cancelled, failed or
/// released gate cannot be reopened, and an approval there would forge a
/// `GateApproved` that releases nothing) and is reached
/// ([`RerunError::GateNotReached`]: there is no wait until every need is
/// met). `None` when the gate is reached and its wait not opened yet (the
/// scheduler opens it on its next pass). Reads only, so the approve route
/// asks it before anything else, a step-up included.
pub fn approvable_gate_wait<'a>(
    steps: &'a [StepRun],
    step: &StepId,
) -> Result<Option<&'a Attempt>, RerunError> {
    let Some(gate) = steps.iter().find(|s| &s.step == step) else {
        return Err(RerunError::StepNotFound(step.clone()));
    };
    if gate.gate_kind.as_deref() != Some("manual") {
        return Err(RerunError::NotAManualGate(step.clone()));
    }
    if gate.status != StepStatus::Pending {
        return Err(RerunError::GateNotPending {
            step: step.clone(),
            status: gate.status,
        });
    }
    if !gate_reached(gate, steps) {
        return Err(RerunError::GateNotReached { step: step.clone() });
    }
    Ok(open_gate_attempt(gate))
}

/// Record a single approval against a `manual` gate `step` by principal `by`
/// (ADR-0037). This is **append-only**: it emits a [`GateApproved`] event and
/// does *not* transition the step or resume the run — accumulation toward a
/// quorum and the decision to [`release_gate`] belong to the policy layer
/// (the server, which knows the environment's approver rules).
///
/// The gate must take an approval ([`approvable_gate_wait`]). With `wait`
/// named, the approval is of that wait only: refused
/// ([`RerunError::StaleWait`]) when it is not the open wait, and appended
/// in the same transaction that checks it is still open
/// ([`GateStore::append_on_open_wait`]), so it never counts for a wait a
/// Rerun opened since.
///
/// Idempotent per `(step, by)`: a repeat approval from the same principal is a
/// no-op, so a retried request never inflates the approver count.
///
/// [`GateApproved`]: EventPayload::GateApproved
/// [`GateStore::append_on_open_wait`]: crate::stores::GateStore::append_on_open_wait
pub async fn record_gate_approval(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    step: &StepId,
    by: &str,
    via: Option<DelegationTrail>,
    wait: Option<&AttemptId>,
) -> Result<(), RerunError> {
    append_gate_approval(db, clock, run, step, by, via, wait, false).await
}

/// [`record_gate_approval`], appended though `by` already approved the
/// current wait: the server stopped counting their earlier approval (they
/// left the org after giving it) and they approve again now. The new
/// record dates their approval; the count stays one per principal
/// ([`gate_approvers`]).
pub async fn record_gate_approval_again(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    step: &StepId,
    by: &str,
    via: Option<DelegationTrail>,
    wait: Option<&AttemptId>,
) -> Result<(), RerunError> {
    append_gate_approval(db, clock, run, step, by, via, wait, true).await
}

#[allow(clippy::too_many_arguments)] // record_gate_approval's arguments plus `again`
async fn append_gate_approval(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    step: &StepId,
    by: &str,
    via: Option<DelegationTrail>,
    wait: Option<&AttemptId>,
    again: bool,
) -> Result<(), RerunError> {
    ensure_creation_finished(db, run).await?;
    let steps = db.steps_of_run(run).await?;
    let open = approvable_gate_wait(&steps, step)?;
    let stale = |w: &AttemptId| RerunError::StaleWait {
        step: step.clone(),
        wait: w.clone(),
    };
    if let Some(w) = wait {
        if open.map(|a| &a.id) != Some(w) {
            return Err(stale(w));
        }
    }

    // Best-effort dedup: skip if this principal already approved this gate's
    // CURRENT wait (an approval of an earlier, expired-then-retried wait does
    // not count — [`gate_approvers`]). The authoritative dedup is
    // distinct-subject counting at read time, so a race here is harmless — it
    // can only append a duplicate the reader collapses.
    let already = gate_approvers(&db.events(run).await?, step)
        .iter()
        .any(|b| b == by);
    if already && !again {
        return Ok(());
    }

    let now = clock.now().await;
    let event = EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::GateApproved {
            step: step.clone(),
            by: by.to_string(),
            via,
        },
        at: now,
    };
    match wait {
        Some(w) => {
            if !db.append_on_open_wait(run, step, w, &event).await? {
                // The gate moved since the read above: say how (released,
                // failed, cancelled), or that the wait closed.
                let steps = db.steps_of_run(run).await?;
                approvable_gate_wait(&steps, step)?;
                return Err(stale(w));
            }
        }
        None => db.append_event(&event).await?,
    }
    Ok(())
}

impl<'a> Scheduler<'a> {
    /// Evaluate **every** reached gate of `run` against its own clock (slice b,
    /// criterion 3) — called at the top of admission for a Running *and* a
    /// Suspended run, replacing the run-level `suspended_at` arithmetic (which
    /// found ONE gate and timed it from when the whole run suspended).
    ///
    /// For each `Pending` gate:
    ///
    /// - **not reached** (a need is not Succeeded) — nothing to do, except
    ///   closing a stale open Attempt left by a re-arm of its upstream (its
    ///   wait's premise is gone; the next wait is a new Attempt);
    /// - **reached** — ensure it has an open Attempt (mint `a{n}` with
    ///   `started_at` = [`wait_began_at`], frozen), then ask
    ///   [`gate_verdict`](Self::gate_verdict) and, on a decision, resolve it
    ///   via the shared exactly-once path.
    ///
    /// A terminal gate is never re-evaluated. The gate step stays `Pending`
    /// throughout its wait.
    pub(super) async fn evaluate_waiting_gates(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
    ) -> Result<(), SchedulerError> {
        let (rearm_seq, steps) = self.db.steps_with_rearm_seq(run).await?;
        if !steps
            .iter()
            .any(|s| s.is_gate() && s.status == StepStatus::Pending)
        {
            return Ok(());
        }
        let by_id: HashMap<&StepId, &StepRun> = steps.iter().map(|s| (&s.step, s)).collect();
        // The event log is read at most once per pass, and only to mint; the
        // IR at most once, and only once a reached gate needs its settings.
        let mut events: Option<Vec<EventKind>> = None;
        let mut settings: Option<HashMap<String, GateSettings>> = None;
        for gate in steps
            .iter()
            .filter(|s| s.is_gate() && s.status == StepStatus::Pending)
        {
            let reached = gate
                .needs
                .iter()
                .all(|d| by_id.get(d).is_some_and(|s| s.meets_needs()));
            if !reached {
                if let Some(a) = open_gate_attempt(gate) {
                    supersede_gate_attempt(self.db, self.clock, run, &gate.step, &a.id, None, None)
                        .await?;
                }
                continue;
            }
            // A `manual` gate rejected earlier in the Run waits for
            // a person, whatever re-armed it: neither condition is decided.
            // Then its `skip_when` (ADR-0094 §1, §5), once per reach: a
            // gate Skipped by condition opens no wait, and one it did not
            // skip is decided as without the key. One someone asked anyway
            // waits for a person: its `approve_when` is not decided.
            let mut asks_a_person = false;
            if open_gate_attempt(gate).is_none() && gate.gate_kind.as_deref() == Some("manual") {
                match self.reach_after_rejection(leader, run, &gate.step).await? {
                    SkipWhenStep::Proceeds => {}
                    SkipWhenStep::AsksAPerson => asks_a_person = true,
                    SkipWhenStep::Leaves => continue,
                }
            }
            if open_gate_attempt(gate).is_none() && !asks_a_person {
                if settings.is_none() {
                    settings = Some(self.gate_settings(run).await?);
                }
                let skip_when = settings
                    .as_ref()
                    .and_then(|m| m.get(gate.step.0.as_str()))
                    .and_then(|s| s.skip_when.clone());
                if let Some(expr) = skip_when {
                    match self.reach_skip_when(leader, run, &gate.step, &expr).await? {
                        SkipWhenStep::Proceeds => {}
                        SkipWhenStep::AsksAPerson => asks_a_person = true,
                        SkipWhenStep::Leaves => continue,
                    }
                }
            }
            // A `manual` gate's condition is decided when it is reached,
            // before its wait opens (ADR-0091 §2), unless the reach asks a
            // person.
            let condition = match (open_gate_attempt(gate), gate.gate_kind.as_deref()) {
                (None, Some("manual")) if !asks_a_person => {
                    if settings.is_none() {
                        settings = Some(self.gate_settings(run).await?);
                    }
                    settings
                        .as_ref()
                        .and_then(|m| m.get(gate.step.0.as_str()))
                        .and_then(|s| s.approve_when.clone())
                }
                _ => None,
            };
            let attempt = match open_gate_attempt(gate) {
                Some(a) => a.clone(),
                None if condition.is_some() => {
                    let (expr, environment_approval) = condition.unwrap_or_default();
                    // `None`: approved by condition, or nothing written;
                    // either way there is no wait to evaluate now.
                    match self
                        .decide_gate_condition(leader, run, &gate.step, &expr, environment_approval)
                        .await?
                    {
                        Some(a) => a,
                        None => continue,
                    }
                }
                None => {
                    if events.is_none() {
                        events = Some(self.db.events(run).await?);
                    }
                    let now = self.clock.now().await;
                    let started = wait_began_at(events.as_deref().unwrap_or_default(), gate, now);
                    // `None`: the gate left `Pending` under us (a release, a
                    // reject, a cancel), or a Rerun came after the read that
                    // showed it reached. Nothing to wait on; the next pass
                    // reads again.
                    match self
                        .db
                        .open_gate_wait(leader, run, &gate.step, rearm_seq, started, now)
                        .await?
                    {
                        Some(a) => a,
                        None => continue,
                    }
                }
            };
            // A plugin gate's inputs render once, when it is reached
            // (ADR-0076 §7), and are stored on this wait before the plugin
            // can list it. One that does not render fails the gate with the
            // reason. Before that, the executor may refuse the wait (a
            // connection the gate chose is no longer bound): the gate fails
            // with its reason, and the plugin never lists the wait.
            if gate.gate_kind.as_deref() == Some("plugin")
                && self
                    .db
                    .gate_wait_inputs(run, &gate.step, &attempt.id)
                    .await?
                    .is_none()
            {
                if let Some(reason) = self.executor.plugin_wait_refusal(gate).await? {
                    let verdict = GateVerdict {
                        passed: false,
                        reason,
                        expired: false,
                    };
                    resolve_gate(
                        self.db,
                        self.clock,
                        run,
                        gate,
                        &verdict,
                        None,
                        None,
                        Some(attempt.id.clone()),
                    )
                    .await?;
                    continue;
                }
                match crate::render::render_gate_inputs(self.db, run, &gate.step, &gate.needs)
                    .await?
                {
                    Ok(inputs) => {
                        self.db
                            .set_gate_wait_inputs(leader, run, &gate.step, &attempt.id, &inputs)
                            .await?;
                    }
                    Err(reason) => {
                        let verdict = GateVerdict {
                            passed: false,
                            reason: format!("its inputs do not render: {reason}"),
                            expired: false,
                        };
                        resolve_gate(
                            self.db,
                            self.clock,
                            run,
                            gate,
                            &verdict,
                            None,
                            None,
                            Some(attempt.id.clone()),
                        )
                        .await?;
                        continue;
                    }
                }
            }
            if settings.is_none() {
                settings = Some(self.gate_settings(run).await?);
            }
            let gate_settings = settings
                .as_ref()
                .and_then(|m| m.get(gate.step.0.as_str()).cloned())
                .unwrap_or_default();
            // An Environment approval gate whose approvals met the rules
            // before its wait timer ran out (ADR-0078 §4): when it may
            // release.
            let approval_release_at = if gate_settings.environment_approval {
                if events.is_none() {
                    events = Some(self.db.events(run).await?);
                }
                environment_approval_met(events.as_deref().unwrap_or_default(), &gate.step)
                    .map(|m| m.release_at)
            } else {
                None
            };
            let now = self.clock.now().await;
            if let Some(mut verdict) = self
                .gate_verdict(
                    run,
                    gate,
                    &attempt,
                    &gate_settings,
                    approval_release_at,
                    now,
                )
                .await?
            {
                // A pass is the executor's to refuse (ADR-0076 §6: a gate
                // from a yanked library version), as a launch is: the gate
                // fails with the reason instead of releasing.
                if verdict.passed {
                    if let Some(refusal) = self.executor.gate_refusal(gate).await? {
                        verdict = GateVerdict {
                            passed: false,
                            reason: format!("the gate cannot release: {refusal}"),
                            expired: false,
                        };
                    }
                }
                // Fenced on THIS wait: a wait superseded or cancelled since the
                // snapshot takes no verdict.
                resolve_gate(
                    self.db,
                    self.clock,
                    run,
                    gate,
                    &verdict,
                    None,
                    None,
                    Some(attempt.id.clone()),
                )
                .await?;
            }
        }
        Ok(())
    }

    /// Gates whose verdict can no longer change the Run (git-bug 2c37802).
    ///
    /// The Steps a gate holds are those that need it and, for a Fork Run
    /// approval gate, every Step it is upstream of ([`GateHolds`]): a Rerun
    /// re-arms that gate without re-arming a Step on another branch behind
    /// it, which waits for the gate all the same.
    ///
    /// - In a Run that already has a failure (a Step `Failed` or
    ///   `Cancelled`), a `Pending` gate (waiting, or not yet reached) with at
    ///   least one dependent, every Step it holds terminal, ends `Skipped`
    ///   with the reason [`GATE_NO_LONGER_NEEDED`]; its open wait, if any, is
    ///   closed `Cancelled`. No approval can matter, so the Run settles Failed
    ///   at once. A leaf gate (no dependents) keeps waiting: its verdict is
    ///   the Run's outcome. So does a gate whose dependents are terminal only
    ///   because `when:` excluded them, in a Run with no failure: it is a
    ///   sign-off, and someone is asked (git-bug 0130969).
    /// - A gate skipped that way goes back to `Pending` once a Step it holds
    ///   is no longer terminal (a rerun of the failed sibling re-armed it),
    ///   so the Step waits on the gate again instead of being skipped for a
    ///   gate nobody refused; admission holds it meanwhile
    ///   ([`GateHolds::need_refused`]). A gate `Skipped` for any other reason
    ///   (a dead upstream, a `when:` exclusion) is left alone.
    pub(super) async fn settle_unneeded_gates(
        &self,
        run: &RunId,
        fork_gates: &mut ForkGates,
    ) -> Result<(), SchedulerError> {
        let (seq, steps) = self.db.steps_with_rearm_seq(run).await?;
        if !steps
            .iter()
            .any(|s| s.is_gate() && matches!(s.status, StepStatus::Pending | StepStatus::Skipped))
        {
            return Ok(());
        }
        // An allowed failure is not one.
        let run_has_failure = steps.iter().any(StepRun::fails_run);
        let mut events: Option<Vec<EventKind>> = None;
        // Built, and the IR read, only for a gate whose dependents have all
        // finished: one not terminal already says the gate is needed.
        let mut holds: Option<GateHolds> = None;
        for gate in steps.iter().filter(|s| {
            s.is_gate() && matches!(s.status, StepStatus::Pending | StepStatus::Skipped)
        }) {
            let dependents: Vec<&StepRun> = steps
                .iter()
                .filter(|s| s.needs.contains(&gate.step))
                .collect();
            if dependents.is_empty() {
                continue; // a leaf gate: its verdict is the outcome
            }
            let mut all_finished = dependents.iter().all(|d| d.status.is_terminal());
            if all_finished && (gate.status == StepStatus::Skipped || run_has_failure) {
                if holds.is_none() {
                    let gates = fork_gates.of(self.db, run, &steps).await?;
                    holds = Some(GateHolds::new(&steps, gates));
                }
                all_finished = holds
                    .as_ref()
                    .is_some_and(|h| h.held_by(&gate.step).all(|d| d.status.is_terminal()));
            }
            match gate.status {
                StepStatus::Pending if all_finished && run_has_failure => {
                    let now = self.clock.now().await;
                    let cancelled = AttemptStamp::Outcome(AttemptOutcome::Cancelled);
                    let stamp = open_gate_attempt(gate).map(|a| (&a.id, &cancelled));
                    let journal = [
                        EventPayload::StepSkipped {
                            step: gate.step.clone(),
                            reason: GATE_NO_LONGER_NEEDED.to_string(),
                        },
                        EventPayload::StepTransitioned {
                            step: gate.step.clone(),
                            from: StepStatus::Pending,
                            to: StepStatus::Skipped,
                        },
                    ]
                    .map(|kind| event(run, kind, now));
                    // Fenced on the Attempt and the intervention count read:
                    // a wait opened or closed since, or a Rerun of a Step
                    // the gate holds, is a Conflict, and the next pass
                    // decides again.
                    match self
                        .db
                        .commit_step_transition(
                            run,
                            &gate.step,
                            StepStatus::Pending,
                            StepStatus::Skipped,
                            AttemptFrontier::Is(gate.attempts.last().map(|a| &a.id)),
                            Some(seq),
                            stamp,
                            &journal,
                            &[],
                        )
                        .await
                    {
                        Ok(()) | Err(DbError::Conflict) => {}
                        Err(e) => return Err(e.into()),
                    }
                }
                // Back to `Pending` with no new intervention count on the
                // Run (git-bug 05a9dc5), because the count already moved: the
                // gate goes back only because a Rerun or Retry made one of its
                // dependents not terminal, and that commit is what changed the
                // count. A settle that read the Run before it loses on the
                // count; one that read after it sees that dependent not
                // terminal and does not settle. A Rerun or Retry that planned
                // on the gate `Skipped` requires it `Skipped` in its own
                // commit, and plans again. This move is not a new reach for
                // the gate's `skip_when`: its decision stands, so a gate
                // someone asked anyway waits for a person again.
                StepStatus::Skipped if !all_finished => {
                    if events.is_none() {
                        events = Some(self.db.events(run).await?);
                    }
                    if skipped_as_unneeded(events.as_deref().unwrap_or_default(), &gate.step) {
                        self.transition_step(
                            run,
                            &gate.step,
                            seq,
                            StepStatus::Skipped,
                            StepStatus::Pending,
                        )
                        .await?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The decision, if any, for a waiting gate at `now` — measured from ITS
    /// Attempt's frozen `started_at`, never from the run's suspension.
    ///
    /// 1. The kind's own verdict first (so a timer that elapses at the same
    ///    instant as its deadline passes): `timer` passes at
    ///    `started_at + gate.after`. `manual` and `external` pass only by an
    ///    explicit [`release_gate`] — except an Environment approval gate
    ///    whose approvals already met the rules, which passes at
    ///    `approval_release_at`, when its wait timer runs out (ADR-0078 §4).
    ///    A `deployment` gate — possible only in a
    ///    Run created before ADR-0074 removed the Deployment record — fails
    ///    at once, its reason saying why: nothing can pass it any more.
    /// 2. Then **expiry**, for any kind with `gate.expires_after`: failed at
    ///    `started_at + gate.expires_after`.
    async fn gate_verdict(
        &self,
        run: &RunId,
        gate: &StepRun,
        attempt: &Attempt,
        settings: &GateSettings,
        approval_release_at: Option<i64>,
        now: Timestamp,
    ) -> Result<Option<GateVerdict>, SchedulerError> {
        let started = attempt.started_at.0;
        match gate.gate_kind.as_deref() {
            Some("manual") => {
                if approval_release_at.is_some_and(|at| now.0 >= at) {
                    return Ok(Some(GateVerdict {
                        passed: true,
                        reason: "approved; the Environment's wait timer ran out".to_string(),
                        expired: false,
                    }));
                }
            }
            Some("timer") => {
                if let Some(wait_secs) = self.db.gate_timer_seconds(run, &gate.step).await? {
                    if now.0 >= started.saturating_add(wait_secs.saturating_mul(1000)) {
                        return Ok(Some(GateVerdict {
                            passed: true,
                            reason: format!(
                                "timer elapsed ({wait_secs}s after its needs finished)"
                            ),
                            expired: false,
                        }));
                    }
                }
            }
            Some("deployment") => {
                return Ok(Some(GateVerdict {
                    passed: false,
                    reason: "this gate waited on the Deployment record, which Scarab no \
                             longer keeps (ADR-0074); wait for your CD tool in a step instead"
                        .to_string(),
                    expired: false,
                }));
            }
            _ => {}
        }
        if let Some(expiry_secs) = settings.expires_after_secs {
            if now.0 >= started.saturating_add(expiry_secs.saturating_mul(1000)) {
                return Ok(Some(GateVerdict {
                    passed: false,
                    reason: format!("not released within {expiry_secs}s of its needs finishing"),
                    expired: true,
                }));
            }
        }
        Ok(None)
    }

    /// Every gate's settings that live only in the stored IR (`gate.expires_after`
    /// in seconds, whether it may be an Environment approval gate, its
    /// `approve_when`), keyed by step id — one IR read for all of a pass's
    /// gates.
    async fn gate_settings(
        &self,
        run: &RunId,
    ) -> Result<HashMap<String, GateSettings>, SchedulerError> {
        let Some(ir) = self.db.run_ir(run).await? else {
            return Ok(HashMap::new());
        };
        let governed = ir.get("environment").is_some_and(|e| !e.is_null());
        Ok(ir
            .get("steps")
            .and_then(|s| s.as_array())
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let id = s.get("id").and_then(|i| i.as_str())?;
                let gate = scarab_pipeline::stored_gate(s);
                let manual = gate.as_ref().and_then(|g| g.kind()) == Some("manual");
                let environment_approval = manual
                    && s.get("environment_approval_gate").and_then(|m| m.as_bool()) != Some(false)
                    && !is_fork_run_approval_gate(s);
                let settings = GateSettings {
                    expires_after_secs: gate.as_ref().and_then(|g| g.expires_after).map(i64::from),
                    environment_approval,
                    approve_when: gate
                        .and_then(|g| g.approve_when)
                        .filter(|_| manual)
                        .map(|c| (c, governed && environment_approval)),
                    skip_when: s
                        .get("skip_when")
                        .and_then(|c| c.as_str())
                        .map(str::to_string),
                };
                Some((id.to_string(), settings))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(kind: EventPayload) -> EventKind {
        event(&RunId("r".into()), kind, Timestamp(0))
    }

    fn unneeded_skip(gate: &StepId) -> [EventKind; 2] {
        [
            ev(EventPayload::StepSkipped {
                step: gate.clone(),
                reason: GATE_NO_LONGER_NEEDED.to_string(),
            }),
            ev(EventPayload::StepTransitioned {
                step: gate.clone(),
                from: StepStatus::Pending,
                to: StepStatus::Skipped,
            }),
        ]
    }

    /// Review CC-5 (git-bug 2c37802): a rerun re-arms the gate, and a dead
    /// upstream then skips it with no `StepSkipped`. That latest skip is not
    /// the "no longer needed" one, so the gate is not re-armed for it (a
    /// spurious Skipped→Pending pair). A rerun that names the gate without
    /// its transition to `Pending` did not re-arm it (9f602b4).
    #[test]
    fn only_the_latest_skip_counts_as_unneeded() {
        let gate = StepId("approve".into());
        let mut events = unneeded_skip(&gate).to_vec();
        assert!(skipped_as_unneeded(&events, &gate));

        events.push(ev(EventPayload::RunRerunRequested {
            target: StepId("build".into()),
            invalidated: vec![StepId("build".into()), gate.clone()],
            by: None,
            widened: vec![],
            via: None,
        }));
        assert!(
            skipped_as_unneeded(&events, &gate),
            "a rerun that only names the gate did not re-arm it"
        );

        events.push(ev(EventPayload::StepTransitioned {
            step: gate.clone(),
            from: StepStatus::Skipped,
            to: StepStatus::Pending,
        }));
        assert!(!skipped_as_unneeded(&events, &gate), "a rerun re-armed it");

        events.push(ev(EventPayload::StepTransitioned {
            step: gate.clone(),
            from: StepStatus::Pending,
            to: StepStatus::Skipped,
        }));
        assert!(
            !skipped_as_unneeded(&events, &gate),
            "a dead upstream skipped it"
        );

        events.extend(unneeded_skip(&gate));
        assert!(skipped_as_unneeded(&events, &gate));
    }
}
