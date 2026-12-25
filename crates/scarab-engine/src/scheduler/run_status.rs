//! Committing a Run's status change, with its journal and its status post, in one write.

use super::*;

/// Refuse to act on `run` while its creation is unfinished
/// ([`RerunError::CreationUnfinished`]). Called first by every entry point that
/// re-arms a step or resolves a gate.
pub(super) async fn ensure_creation_finished(db: &dyn Db, run: &RunId) -> Result<(), RerunError> {
    if let Some(replacement) = db
        .run_creation_state(run)
        .await?
        .and_then(|s| s.replaced_by)
    {
        return Err(RerunError::Replaced(replacement));
    }
    if db.run_creation_unfinished(run).await? {
        return Err(RerunError::CreationUnfinished);
    }
    Ok(())
}

/// Move a run `from -> to` with its transition event (used to reopen a
/// settled run on restart).
pub(super) async fn reopen(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    from: RunStatus,
    to: RunStatus,
) -> Result<(), RerunError> {
    let now = clock.now().await;
    // A reopen out of a terminal status tells the forge the run is going
    // again (red team A7): left at the settled run's verdict, a required
    // check read green — or red — for the whole rerun. Suspended → Running
    // (a gate released) is not news to the forge: both are `pending`.
    let notify = from.is_terminal();
    match commit_run_transition(db, None, run, from, to, now, notify, &[]).await {
        Ok(()) | Err(DbError::Conflict) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Move `run` `from → to` with its `RunTransitioned` — and, when `notify`,
/// the exactly-once [`RUN_STATUS_CHANGED`] post for external observers (e.g.
/// forge commit statuses) — as ONE commit
/// ([`RunStore::commit_run_transition`]), with any `intents` the transition owes.
/// It reads the Run's [`RunGuard`] itself, right before the commit, so it is
/// for a move whose decision rests on nothing else it read: a writer that
/// ends a Run reads the guard before its decision reads and calls
/// [`commit_run_transition_after`]. `Conflict` = the run is no longer in
/// `from`, or a peer moved it, or it was reopened or intervened on since —
/// nothing written.
///
/// [`RunStore::commit_run_transition`]: crate::stores::RunStore::commit_run_transition
#[allow(clippy::too_many_arguments)] // the commit's arguments plus the leader fence
pub(super) async fn commit_run_transition(
    db: &dyn Db,
    leader: Option<&LeaderTerm>,
    run: &RunId,
    from: RunStatus,
    to: RunStatus,
    now: Timestamp,
    notify: bool,
    intents: &[OutboxMessage],
) -> Result<(), DbError> {
    let guard = match db.run_guard(run).await? {
        Some(g) if g.status == from => g,
        _ => return Err(DbError::Conflict),
    };
    commit_run_transition_after(
        db,
        leader,
        run,
        &guard,
        to,
        now,
        notify,
        intents,
        Vec::new(),
    )
    .await
}

/// End a run whose creation failed after [`RunCreationStore::begin_run_creation`]:
/// `Pending → Failed`, journalled with [`EventPayload::RunCreationFailed`]
/// carrying `reason`, and the status post any failed run owes its forge — one
/// commit. Its creation never finished, so the run never enters
/// [`RunStore::active_runs`] and nothing schedules it.
///
/// [`RunStore::active_runs`]: crate::stores::RunStore::active_runs
/// [`RunCreationStore::begin_run_creation`]: crate::stores::RunCreationStore::begin_run_creation
pub async fn fail_run_creation(
    db: &dyn Db,
    run: &RunId,
    reason: String,
    now: Timestamp,
) -> Result<(), DbError> {
    fail_run_creation_as(db, None, run, reason, now).await
}

/// [`fail_run_creation`], fenced on `leader` when the leader's sweep ends
/// the run (git-bug aaf4e3e).
pub(super) async fn fail_run_creation_as(
    db: &dyn Db,
    leader: Option<&LeaderTerm>,
    run: &RunId,
    reason: String,
    now: Timestamp,
) -> Result<(), DbError> {
    // Creation failure is the one Run ending that needs no guard read
    // before its decision: nothing can intervene on a Run whose creation
    // never finished (`ensure_creation_finished`).
    let guard = match db.run_guard(run).await? {
        Some(g) if g.status == RunStatus::Pending => g,
        _ => return Err(DbError::Conflict),
    };
    let journal = vec![event(run, EventPayload::RunCreationFailed { reason }, now)];
    commit_run_transition_after(
        db,
        leader,
        run,
        &guard,
        RunStatus::Failed,
        now,
        true,
        &[],
        journal,
    )
    .await
}

/// Move `run` out of `guard.status` into `to` against `guard`, the Run as
/// the caller read it before deciding (git-bug 05a9dc5), with `journal`
/// committed ahead of its `RunTransitioned`; see [`commit_run_transition`].
#[allow(clippy::too_many_arguments)] // commit_run_transition's arguments plus the journal
pub(super) async fn commit_run_transition_after(
    db: &dyn Db,
    leader: Option<&LeaderTerm>,
    run: &RunId,
    guard: &RunGuard,
    to: RunStatus,
    now: Timestamp,
    notify: bool,
    intents: &[OutboxMessage],
    journal: Vec<EventKind>,
) -> Result<(), DbError> {
    let (events, outbox) = run_transition_writes(run, guard, to, now, notify, intents, journal);
    db.commit_run_transition(leader, run, guard, to, &events, &outbox)
        .await
}

/// The journal and outbox of a Run's move out of `guard.status` into `to`:
/// `journal`, then its `RunTransitioned`; `intents`, then (when `notify`)
/// the exactly-once status post and, for a Run that ran and then succeeded
/// or failed, its [`RUN_FINISHED`].
pub(super) fn run_transition_writes(
    run: &RunId,
    guard: &RunGuard,
    to: RunStatus,
    now: Timestamp,
    notify: bool,
    intents: &[OutboxMessage],
    mut journal: Vec<EventKind>,
) -> (Vec<EventKind>, Vec<OutboxMessage>) {
    let from = guard.status;
    journal.push(event(run, EventPayload::RunTransitioned { from, to }, now));
    let events = journal;
    let mut outbox: Vec<OutboxMessage> = intents.to_vec();
    // The commit is guarded on the generation in `guard` (red team R2-E3 at
    // run grain): a run cancelled, rerun and back in `from` in between
    // conflicts, so the generation the post names is the one its transition
    // happens in.
    let generation = guard.generation;
    if notify {
        // Exactly once per transition: the post rides the CAS's commit, so
        // only the winner's lands. The key is unique per (run, generation,
        // state) — the generation this transition leaves the run in (a reopen
        // out of a terminal status opens the next one). Keyed per (run,
        // state) alone, a state the run reached again after a rerun
        // (Succeeded → Failed → Succeeded) collapsed onto its first post and
        // the forge's last word was the stale one (red team A7). The payload
        // carries the generation too, so a stale generation's post that is
        // redelivered late is dropped, not posted over a newer verdict (red
        // team R2-E5).
        let posted = generation + u64::from(from.is_terminal());
        outbox.push(OutboxMessage {
            id: crate::OutboxId(0),
            run: run.clone(),
            kind: RUN_STATUS_CHANGED.to_string(),
            payload: serde_json::json!({ "to": to, "generation": posted }),
            idempotency_key: run_status_post_key(run, posted, to),
            at: now,
        });
        // A Run that ran and then succeeded or failed is news to the
        // Pipelines that follow it (`on: upstream:`). A Run whose creation
        // failed (`Pending → Failed`) never ran, and a cancelled one is not
        // an ending a follow-up takes.
        if matches!(to, RunStatus::Succeeded | RunStatus::Failed) && from != RunStatus::Pending {
            outbox.push(OutboxMessage {
                id: crate::OutboxId(0),
                run: run.clone(),
                kind: RUN_FINISHED.to_string(),
                payload: serde_json::json!({ "to": to, "generation": posted }),
                idempotency_key: format!("finished:{}:g{posted}:{to:?}", run.0),
                at: now,
            });
        }
    }
    (events, outbox)
}

/// The idempotency key of the [`RUN_STATUS_CHANGED`] post a transition of
/// `run` into `to` writes in reopen generation `generation` — one per
/// (run, generation, state). The forge-status drainer asks for the key of a
/// settled run's terminal post to tell whether a redelivered non-terminal
/// post of the same generation is already superseded (red team R2-E5).
pub fn run_status_post_key(run: &RunId, generation: u64, to: RunStatus) -> String {
    format!("status:{}:g{generation}:{to:?}", run.0)
}

/// The [`RUN_STATUS_CHANGED`] message of a Rerun or Retry of `run` planned
/// against `guard`. The Run takes over the commit status name it posts under,
/// and a Run that is still running has no transition to post: without this
/// message the commit would show another Run's verdict until this one ends.
/// Keyed by the intervention count it leaves the Run with.
pub(super) fn claim_status_message(run: &RunId, guard: &RunGuard, now: Timestamp) -> OutboxMessage {
    OutboxMessage {
        id: crate::OutboxId(0),
        run: run.clone(),
        kind: RUN_STATUS_CHANGED.to_string(),
        payload: serde_json::json!({
            "to": RunStatus::Running,
            "generation": guard.generation + u64::from(guard.status.is_terminal()),
        }),
        idempotency_key: format!("status:{}:claim:i{}", run.0, guard.rearm_seq + 1),
        at: now,
    }
}
