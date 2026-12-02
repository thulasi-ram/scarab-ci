//! A human intervention on a Run (a Rerun, a Retry, a cancel) as ONE store
//! commit, and the guard every writer that ends a Run checks
//! (git-bug 05a9dc5, 9e01721).
//!
//! A Rerun used to be about seven separate commits: its request, the Fork
//! Run approval gates back to `Pending`, the next Take's services, the input
//! signatures cleared, the reopen, the gate waits closed and each Step
//! re-armed. A scheduler pass between two of them settled the Run over the
//! Rerun, and a crash between two of them left the previous service
//! generation running behind a gate that waits for a new release.
//! [`RunIntervention`] carries all of those writes, and
//! [`RunStore::commit_intervention`] lands all of them or none.
//!
//! Each intervention adds one to the Run's `rearm_seq`. A writer that ends a
//! Run reads the [`RunGuard`] before its own decision reads and commits only
//! while the guard still holds, so a settle that did not see a Rerun loses.
//!
//! [`RunStore::commit_intervention`]: crate::stores::RunStore::commit_intervention

use crate::{
    AttemptId, AttemptOutcome, AttemptStamp, EventKind, OutboxMessage, RunId, RunStatus, StepId,
    StepStatus, Timestamp,
};

/// What a writer read of a Run before it decided anything
/// ([`RunStore::run_guard`]). A commit made against it lands only while the
/// Run still has this status, reopen generation and intervention count.
///
/// [`RunStore::run_guard`]: crate::stores::RunStore::run_guard
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunGuard {
    /// The Run's status.
    pub status: RunStatus,
    /// Its reopen generation ([`RunStore::run_reopen_generation`]).
    ///
    /// [`RunStore::run_reopen_generation`]: crate::stores::RunStore::run_reopen_generation
    pub generation: u64,
    /// How many interventions have been committed on it (`runs.rearm_seq`).
    pub rearm_seq: u64,
}

/// A Rerun, a Retry, a cancel, or a Run ended with its Steps (a budget
/// failure, a dead-letter): every write of it, in journal order, committed
/// by [`RunStore::commit_intervention`] as one transaction against `guard`.
///
/// [`RunStore::commit_intervention`]: crate::stores::RunStore::commit_intervention
#[derive(Debug, Clone, PartialEq)]
pub struct RunIntervention {
    pub run: RunId,
    /// The guard read before the writes were planned.
    pub guard: RunGuard,
    /// When the writes land: the `created_at` of a service born here.
    pub at: Timestamp,
    /// The writes, applied in this order.
    pub writes: Vec<InterventionWrite>,
}

/// One write of a [`RunIntervention`]. Each carries its own precondition:
/// a miss rolls back the whole intervention.
#[derive(Debug, Clone, PartialEq)]
pub enum InterventionWrite {
    /// Append an event. No precondition.
    Journal(EventKind),
    /// Move a Step, or (`from == to`) require it to be where it was read.
    Step(StepChange),
    /// Close a gate's open wait. Precondition: `attempt` is still `Running`.
    CloseWait {
        step: StepId,
        attempt: AttemptId,
        outcome: AttemptOutcome,
        /// Journalled with the close.
        event: Option<EventKind>,
    },
    /// Clear a Step's stored input signature, so admission runs it rather
    /// than skip it as unchanged. No precondition of its own.
    ClearInput(StepId),
    /// Birth a shared service of take `take` in `Starting` (rows only: the
    /// service reconcile launches it). Precondition: no `{run, take, name}`
    /// row exists.
    BirthService { take: i64, name: String },
    /// Move the Run from the guard's status to `to`, with `events` and
    /// `outbox`. Out of a terminal status it opens the next reopen
    /// generation and clears the supersede mark; into a terminal status it
    /// marks each of the Run's services that is not terminal `TornDown`,
    /// and writes each of `outbox` as [`ending_outbox_message`] has it.
    Run {
        to: RunStatus,
        events: Vec<EventKind>,
        outbox: Vec<OutboxMessage>,
    },
}

/// A Step's part of a [`RunIntervention`]: the guarded `from → to` (or,
/// with `from == to`, only the guard), with what rides it.
#[derive(Debug, Clone, PartialEq)]
pub struct StepChange {
    pub step: StepId,
    /// The status it was read in.
    pub from: StepStatus,
    pub to: StepStatus,
    /// Its latest Attempt as it was read (`None`: it had none). A wait or a
    /// claim minted since is a miss.
    pub frontier: Option<AttemptId>,
    /// What the move stamps on one of its Attempts.
    pub stamp: Option<(AttemptId, AttemptStamp)>,
    /// Journalled with the move.
    pub events: Vec<EventKind>,
    /// The teardown intents the move owes.
    pub outbox: Vec<OutboxMessage>,
}

impl RunIntervention {
    /// Every Step the intervention names, sorted by id and without
    /// repeats: the order a store locks their rows in.
    pub fn steps(&self) -> Vec<&StepId> {
        let mut out: Vec<&StepId> = self
            .writes
            .iter()
            .filter_map(|w| match w {
                InterventionWrite::Step(c) => Some(&c.step),
                InterventionWrite::CloseWait { step, .. } => Some(step),
                InterventionWrite::ClearInput(step) => Some(step),
                _ => None,
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out.dedup();
        out
    }

    /// Every event the intervention journals, in order.
    pub fn events(&self) -> Vec<&EventKind> {
        let mut out = Vec::new();
        for w in &self.writes {
            match w {
                InterventionWrite::Journal(e) => out.push(e),
                InterventionWrite::Step(c) => out.extend(c.events.iter()),
                InterventionWrite::CloseWait { event, .. } => out.extend(event.iter()),
                InterventionWrite::Run { events, .. } => out.extend(events.iter()),
                InterventionWrite::ClearInput(_) | InterventionWrite::BirthService { .. } => {}
            }
        }
        out
    }
}

/// `msg` as a store writes it in the commit that moves a Run into a
/// terminal status, given `newest_take`, the newest Take of the Run's
/// shared services in that same commit (`None`: it has none). A services
/// teardown intent ([`CANCEL_SERVICES`]) that names no Take, the one a
/// dead-letter writes when it could not read the Run's services, is given
/// that Take as its `through_take` (`1` when there is none), so its drain
/// tears down exactly the Takes the ending stopped. The drain used to work
/// that out later from the Run's intervention count, which a Retry, or a
/// Rerun that births no Take, also changes: it then left the ended Take
/// running (git-bug 9e01721). Every other message is written as it is.
///
/// [`CANCEL_SERVICES`]: crate::CANCEL_SERVICES
pub fn ending_outbox_message(msg: &OutboxMessage, newest_take: Option<i64>) -> OutboxMessage {
    let mut msg = msg.clone();
    if msg.kind == crate::CANCEL_SERVICES && msg.payload.get("through_take").is_none() {
        if let Some(fields) = msg.payload.as_object_mut() {
            fields.insert(
                "through_take".to_string(),
                serde_json::json!(newest_take.unwrap_or(1)),
            );
        }
    }
    msg
}
