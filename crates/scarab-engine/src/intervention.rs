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

/// A Run whose commit status may be the one a commit shows under its name
/// ([`RunStore::status_claims`]).
///
/// [`RunStore::status_claims`]: crate::stores::RunStore::status_claims
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusClaim {
    pub run: RunId,
    /// The Run's pipeline name as stamped.
    pub pipeline: Option<String>,
    /// When the Run was created, or last rerun or retried.
    pub at: Timestamp,
}

/// A commit of a Project, as a commit status names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectCommit<'a> {
    pub org: &'a str,
    pub project: &'a str,
    pub sha: &'a str,
}

/// Outbox kind of the `failure` commit status of a pipeline that a forge event
/// did not start: the Run was refused. Its payload names the commit
/// (`repo.owner`, `repo.name`, `sha`), the status name (`context`) and
/// whether the event was of a fork's code (`fork`). The row stays after it is
/// posted, and is found again by
/// [`JournalStore::newest_refusal_statuses`], so
/// [`RetentionStore::prune_sent_outbox`] keeps it: Runs of the commit can still
/// post.
///
/// [`RetentionStore::prune_sent_outbox`]: crate::stores::RetentionStore::prune_sent_outbox
/// [`JournalStore::newest_refusal_statuses`]: crate::stores::JournalStore::newest_refusal_statuses
pub const REFUSAL_STATUS: &str = "refusal_status";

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
    /// When the writes land: the `created_at` of a service born here, and
    /// the time of a claim on the commit status name.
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
    /// Claim the commit status name the Run posts under at the
    /// intervention's `at`, over every other Run of the name started or
    /// rerun before, and enqueue the message that posts it. Written by a
    /// Rerun and a Retry only: a cancel or a budget failure claims nothing.
    /// No precondition.
    ClaimStatusName(OutboxMessage),
    /// Move the Run from the guard's status to `to`, with `events` and
    /// `outbox`. Out of a terminal status it opens the next reopen
    /// generation and clears the supersede mark; into a terminal status it
    /// marks each of the Run's services that is not terminal `TornDown`,
    /// and writes each of `outbox` as `ending_outbox_message` has it.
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
                InterventionWrite::ClearInput(_)
                | InterventionWrite::BirthService { .. }
                | InterventionWrite::ClaimStatusName(_) => {}
            }
        }
        out
    }
}
