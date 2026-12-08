//! # Db port fake/real parity contract suite (test strategy Phase 1.4)
//!
//! Each contract is a generic async fn over `&dyn Db` — the SEMANTIC the
//! engine relies on, written once — and runs against BOTH implementations:
//! the in-memory fake (`scarab_testkit::InMemoryDb`, unconditional) and the
//! real Postgres adapter (`PostgresDb` on a throwaway database, skipping
//! cleanly when `SCARAB_TEST_DATABASE_URL` is unset — see `common`).
//!
//! Why here and not in scarab-testkit (where the ForgePort contract lives):
//! testkit is a dependency of this crate's tests, so a testkit-side suite
//! dev-depending on scarab-db-postgres would create a cycle. The suite is
//! the arbiter when the two stores disagree — fixes like eae99d6/b387cd5
//! had to hand-mirror semantics into the fake after the fact; a contract
//! here catches the drift at `cargo test` time instead.
//!
//! Contract notes / deviations from the naive reading of the port:
//! - Lease expiry in both stores is WALL-CLOCK time (postgres `now()`, the
//!   fake `std::time::Instant`), not the `Clock` port — `FakeClock` cannot
//!   drive it, so the lease contract uses short real TTLs and real sleeps.
//! - The fake reports `Lease::expires_at` as the raw TTL rather than an
//!   absolute epoch instant (it has no epoch clock); the engine only ever
//!   consults `Lease::owner`, so the contract asserts ownership only.
//! - The outbox poison BOUND (dead-letter after `MAX_DELIVERY_ATTEMPTS`) is
//!   scheduler policy; the Db-side semantic is the monotonic failure counter
//!   plus "dead-lettered is never claimed again", which is what is asserted.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::scheduler::MAX_DELIVERY_ATTEMPTS;
use scarab_engine::stores::*;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Db, DbError, FailureKind, LogAppendError, LogBody,
    LogLease, LogRowKind, LogStreamId, LogStreamState, LogWriter, NewLogRow, NotStoredReason,
    OutboxId, OutboxMessage, RunGuard, RunId, RunStatus, StepId, StepStatus, Timestamp,
};
use scarab_testkit::InMemoryDb;

/// Run one contract against both stores: the fake always, postgres when a
/// test server is configured (the `fresh_db()` skip pattern).
macro_rules! contract_test {
    ($name:ident, $contract:ident) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn in_memory() {
                let db = InMemoryDb::new();
                $contract(&db).await;
            }

            #[tokio::test]
            async fn postgres() {
                let Some(tdb) = fresh_db().await else {
                    eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
                    return;
                };
                let db = PostgresDb::with_pool(tdb.pool.clone());
                db.migrate().await.unwrap();
                $contract(&db).await;
                tdb.cleanup().await;
            }
        }
    };
}

mod gate_lists;
mod intervention;
mod logs;
mod run_gate_stop;

fn attempt(id: &str, started_at: i64) -> Attempt {
    Attempt {
        id: AttemptId(id.into()),
        started_at: Timestamp(started_at),
        failure: None,
        failure_detail: None,
        outcome: AttemptOutcome::Running,
        exit_code: None,
        allowed_failure: false,
    }
}

async fn seed_run_and_step(db: &dyn Db, run: &RunId, step: &StepId) {
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_step_run(run, step, None, &[], Timestamp(0))
        .await
        .unwrap();
}

fn msg(run: &RunId, kind: &str, key: &str) -> OutboxMessage {
    OutboxMessage {
        id: OutboxId(0),
        run: run.clone(),
        kind: kind.into(),
        payload: serde_json::json!({"k": key}),
        idempotency_key: key.into(),
        at: Timestamp(0),
    }
}

// ---------------------------------------------------------------------------
// 1. Transition OCC: of two competing transitions from the same observed
//    version, exactly one wins; the loser gets a clean Conflict; the final
//    state is the winner's — no lost update, no double-apply.
// ---------------------------------------------------------------------------

async fn transition_occ_exactly_one_winner(db: &dyn Db) {
    let run = RunId("occ-run".into());
    let step = StepId("s".into());
    seed_run_and_step(db, &run, &step).await;

    // Run-level: advance to Running, then race two writers off that version.
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    let (r1, r2) = tokio::join!(
        db.record_transition(&run, RunStatus::Running, RunStatus::Succeeded),
        db.record_transition(&run, RunStatus::Running, RunStatus::Failed),
    );
    assert!(
        r1.is_ok() ^ r2.is_ok(),
        "exactly one competing run transition must win: {r1:?} / {r2:?}"
    );
    let loser = if r1.is_ok() { &r2 } else { &r1 };
    assert!(
        matches!(loser, Err(DbError::Conflict)),
        "the loser must see a clean Conflict, got {loser:?}"
    );
    let expected = if r1.is_ok() {
        RunStatus::Succeeded
    } else {
        RunStatus::Failed
    };
    assert_eq!(db.run_status(&run).await.unwrap(), Some(expected));

    // A stale writer re-driving the already-applied `from` is rejected, not
    // double-applied (the crashed-worker replay case).
    let stale = db
        .record_transition(&run, RunStatus::Running, RunStatus::Succeeded)
        .await;
    assert!(matches!(stale, Err(DbError::Conflict)), "{stale:?}");

    // Step-level: same guard on the step projection.
    db.record_step_transition(&run, &step, StepStatus::Pending, StepStatus::Ready)
        .await
        .unwrap();
    let (s1, s2) = tokio::join!(
        db.record_step_transition(&run, &step, StepStatus::Ready, StepStatus::Running),
        db.record_step_transition(&run, &step, StepStatus::Ready, StepStatus::Cancelled),
    );
    assert!(
        s1.is_ok() ^ s2.is_ok(),
        "exactly one competing step transition must win: {s1:?} / {s2:?}"
    );
    let s_loser = if s1.is_ok() { &s2 } else { &s1 };
    assert!(matches!(s_loser, Err(DbError::Conflict)), "{s_loser:?}");
    let s_expected = if s1.is_ok() {
        StepStatus::Running
    } else {
        StepStatus::Cancelled
    };
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].status, s_expected);
}

contract_test!(transition_occ, transition_occ_exactly_one_winner);

// ---------------------------------------------------------------------------
// 2. record_attempt idempotency: recording the same attempt id twice is a
//    no-op (the postgres `ON CONFLICT ... DO NOTHING`) — one row, unchanged.
// ---------------------------------------------------------------------------

async fn record_attempt_is_idempotent(db: &dyn Db) {
    let run = RunId("idem-run".into());
    let step = StepId("s".into());
    seed_run_and_step(db, &run, &step).await;

    let a1 = attempt("a1", 100);
    db.record_attempt(&run, &step, &a1).await.unwrap();
    db.record_attempt(&run, &step, &a1).await.unwrap();

    let attempts = db.attempts_of_step(&run, &step).await.unwrap();
    assert_eq!(
        attempts.len(),
        1,
        "a duplicate record_attempt must be a no-op"
    );
    assert_eq!(attempts[0], a1);
}

contract_test!(record_attempt_idempotency, record_attempt_is_idempotent);

// ---------------------------------------------------------------------------
// 3. record_attempt / outcome writes never downgrade recorded evidence:
//    - a re-driven record_attempt (fresh Running row for an existing id) must
//      not reset a recorded Failed verdict + classification;
//    - a terminal-by-intent outcome (Superseded/Cancelled) is never clobbered
//      by a later failure observation or weaker outcome write.
// ---------------------------------------------------------------------------

async fn recorded_evidence_is_never_downgraded(db: &dyn Db) {
    let run = RunId("downgrade-run".into());
    let step = StepId("s".into());
    seed_run_and_step(db, &run, &step).await;

    // a1: fails, then a crash-resume re-drives the launch (same id, fresh
    // Running payload) — the Failed verdict must survive.
    db.record_attempt(&run, &step, &attempt("a1", 100))
        .await
        .unwrap();
    db.set_attempt_failure(
        &run,
        &step,
        &AttemptId("a1".into()),
        FailureKind::Step,
        Some("exit 1: tests failed"),
        Some(1),
    )
    .await
    .unwrap();
    db.record_attempt(&run, &step, &attempt("a1", 100))
        .await
        .unwrap();
    let attempts = db.attempts_of_step(&run, &step).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome, AttemptOutcome::Failed);
    assert_eq!(attempts[0].failure, Some(FailureKind::Step));
    // The human-readable cause (4cf03d7) is evidence too: it survives the
    // re-drive and reads back verbatim — kills a store that accepts the
    // detail param and drops it (write not persisted, or read not selected).
    assert_eq!(
        attempts[0].failure_detail.as_deref(),
        Some("exit 1: tests failed")
    );
    assert_eq!(
        attempts[0].exit_code,
        Some(1),
        "the exit code survives the re-drive too (ADR-0088)"
    );

    // a2: cancelled on purpose; its dying Pod's self-inflicted `Lost` (and any
    // later weaker outcome) must not clobber the intent verdict.
    db.record_attempt(&run, &step, &attempt("a2", 200))
        .await
        .unwrap();
    let a2 = AttemptId("a2".into());
    db.set_attempt_outcome(&run, &step, &a2, AttemptOutcome::Cancelled)
        .await
        .unwrap();
    db.set_attempt_failure(
        &run,
        &step,
        &a2,
        FailureKind::Lost,
        Some("self-inflicted teardown"),
        None,
    )
    .await
    .unwrap();
    db.set_attempt_outcome(&run, &step, &a2, AttemptOutcome::Succeeded)
        .await
        .unwrap();
    let attempts = db.attempts_of_step(&run, &step).await.unwrap();
    let a2_row = attempts.iter().find(|a| a.id == a2).unwrap();
    assert_eq!(
        a2_row.outcome,
        AttemptOutcome::Cancelled,
        "a terminal-by-intent outcome must never be downgraded"
    );
    assert_eq!(
        a2_row.failure, None,
        "the rejected failure write must not leak its classification"
    );
    assert_eq!(
        a2_row.failure_detail, None,
        "the rejected failure write must not leak its detail either — the \
         detail column moves in the SAME guarded UPDATE as the class"
    );
}

contract_test!(attempt_non_downgrade, recorded_evidence_is_never_downgraded);

// ---------------------------------------------------------------------------
// Allowed failures (ADR-0088): the mark lands on the attempt with the
// `Running → Failed` commit whose stamp allows it, and the step reads as an
// allowed failure only while it is `Failed` and that attempt is its latest.
// The attempt's exit code is kept when the stamp carries none.
// ---------------------------------------------------------------------------

/// `lint` and `test` of `run`, each `Running` on `a1`.
async fn two_running_steps(db: &dyn Db, run: &RunId) -> (StepId, StepId) {
    let (lint, test) = (StepId("lint".into()), StepId("test".into()));
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    for step in [&lint, &test] {
        db.create_step_run(run, step, None, &[], Timestamp(0))
            .await
            .unwrap();
        db.record_step_transition(run, step, StepStatus::Pending, StepStatus::Running)
            .await
            .unwrap();
        db.record_attempt(run, step, &attempt("a1", 1))
            .await
            .unwrap();
    }
    (lint, test)
}

/// `Running → Failed` for `step` on `attempt`, with a `Step` failure stamp.
async fn fail_step(db: &dyn Db, run: &RunId, step: &StepId, attempt: &AttemptId, allowed: bool) {
    let stamp = scarab_engine::AttemptStamp::Failure {
        kind: FailureKind::Step,
        detail: None,
        exit_code: None,
        allowed,
    };
    db.commit_step_transition(
        run,
        step,
        StepStatus::Running,
        StepStatus::Failed,
        scarab_engine::AttemptFrontier::Is(Some(attempt)),
        Some((attempt, &stamp)),
        &[],
        &[],
    )
    .await
    .unwrap();
}

async fn move_step(db: &dyn Db, run: &RunId, step: &StepId, from: StepStatus, to: StepStatus) {
    db.commit_step_transition(
        run,
        step,
        from,
        to,
        scarab_engine::AttemptFrontier::Any,
        None,
        &[],
        &[],
    )
    .await
    .unwrap();
}

async fn allowed_failure_mark_and_exit_code(db: &dyn Db) {
    let run = RunId("allowed-run".into());
    let (lint, test) = two_running_steps(db, &run).await;
    let a1 = AttemptId("a1".into());
    db.set_attempt_failure(&run, &lint, &a1, FailureKind::Step, None, Some(3))
        .await
        .unwrap();
    fail_step(db, &run, &lint, &a1, true).await;
    fail_step(db, &run, &test, &a1, false).await;
    // A re-driven failure record (`allowed = false`) after the settle keeps
    // the mark.
    db.set_attempt_failure(&run, &lint, &a1, FailureKind::Step, None, None)
        .await
        .unwrap();

    let step = |steps: &[scarab_engine::StepRun], id: &StepId| {
        steps.iter().find(|s| &s.step == id).unwrap().clone()
    };
    let steps = db.steps_of_run(&run).await.unwrap();
    assert!(
        step(&steps, &lint).is_allowed_failure(),
        "the allowed stamp marks it"
    );
    assert!(
        step(&steps, &lint).attempts[0].allowed_failure,
        "on the attempt"
    );
    assert!(
        !step(&steps, &test).is_allowed_failure(),
        "an ordinary failure has no mark"
    );
    assert_eq!(scarab_engine::allowed_failures(&steps), vec![lint.clone()]);
    assert_eq!(
        step(&steps, &lint).attempts[0].exit_code,
        Some(3),
        "a stamp with no exit code keeps the recorded one"
    );
    assert_eq!(step(&steps, &test).attempts[0].exit_code, None);
    let batched = db.steps_of_runs(std::slice::from_ref(&run)).await.unwrap();
    assert!(batched[&run]
        .iter()
        .any(|s| s.step == lint && s.is_allowed_failure()));
    let listed = |rows: Vec<scarab_engine::RunSummary>| {
        let row = rows.into_iter().find(|r| r.run == run).unwrap();
        (row.allowed_failures, row.failed_steps)
    };
    assert_eq!(
        listed(db.list_runs(50).await.unwrap()).0,
        1,
        "the runs list counts allowed failures only"
    );

    // Re-armed (a Retry or a Rerun moves it back to Pending): not an allowed
    // failure, though `a1` keeps its mark.
    move_step(db, &run, &lint, StepStatus::Failed, StepStatus::Pending).await;
    let steps = db.steps_of_run(&run).await.unwrap();
    assert!(!step(&steps, &lint).is_allowed_failure());
    assert!(scarab_engine::allowed_failures(&steps).is_empty());
    assert_eq!(listed(db.list_runs(50).await.unwrap()).0, 0);

    // It fails again with no new attempt (a shared service that never became
    // ready): `a1` is still its latest attempt, and this is a hard failure.
    move_step(db, &run, &lint, StepStatus::Pending, StepStatus::Failed).await;
    let steps = db.steps_of_run(&run).await.unwrap();
    assert!(
        !step(&steps, &lint).is_allowed_failure(),
        "a failure with no new attempt is not allowed"
    );
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    db.record_transition(&run, RunStatus::Running, RunStatus::Failed)
        .await
        .unwrap();
    assert_eq!(
        listed(db.list_runs(50).await.unwrap()),
        (0, 2),
        "both steps fail the Run in the list"
    );
}

contract_test!(allowed_failure_mark, allowed_failure_mark_and_exit_code);

/// A server built before migration 0119 knows neither column. During a
/// rolling upgrade it can Retry a step the new server marked, insert the new
/// attempt with its own column list and settle it `failed` (a timeout) with
/// its own CAS. The new attempt takes the default, so the step is a hard
/// failure, never an allowed one.
#[tokio::test]
async fn a_failure_written_by_an_older_server_is_not_an_allowed_failure() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let run = RunId("older-writer".into());
    let (lint, _) = two_running_steps(&db, &run).await;
    fail_step(&db, &run, &lint, &AttemptId("a1".into()), true).await;
    assert!(db.steps_of_run(&run).await.unwrap()[0].is_allowed_failure());

    // The older server: Retry (failed -> pending), claim (-> running, a new
    // attempt), time out (running -> failed). Its statements, as it ran them.
    let status = |from: &'static str, to: &'static str| {
        sqlx::query(
            "UPDATE step_runs SET status = $4, updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2 AND status = $3",
        )
        .bind(&run.0)
        .bind(&lint.0)
        .bind(from)
        .bind(to)
    };
    for (from, to) in [
        ("failed", "pending"),
        ("pending", "ready"),
        ("ready", "running"),
    ] {
        status(from, to).execute(&tdb.pool).await.unwrap();
    }
    sqlx::query(
        "INSERT INTO attempts
             (run_id, step_id, attempt_id, started_at, failure, failure_detail, outcome)
         VALUES ($1, $2, 'a2', 2, NULL, NULL, 'running')",
    )
    .bind(&run.0)
    .bind(&lint.0)
    .execute(&tdb.pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE attempts SET failure = 'timeout', outcome = 'failed'
         WHERE run_id = $1 AND step_id = $2 AND attempt_id = 'a2'",
    )
    .bind(&run.0)
    .bind(&lint.0)
    .execute(&tdb.pool)
    .await
    .unwrap();
    status("running", "failed")
        .execute(&tdb.pool)
        .await
        .unwrap();

    let steps = db.steps_of_run(&run).await.unwrap();
    let s = steps.iter().find(|s| s.step == lint).unwrap();
    assert_eq!(s.status, StepStatus::Failed);
    assert!(
        !s.is_allowed_failure(),
        "a timeout recorded by an older server reads as an allowed failure"
    );
    let row = db
        .list_runs(50)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.run == run)
        .unwrap();
    assert_eq!(row.allowed_failures, 0);
    tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// 4. Lease semantics: grant; no takeover while held; the holder's renewal
//    EXTENDS the lease; a peer takes over only after expiry.
//
//    Both stores expire on wall-clock time (postgres `now()`, the fake
//    `Instant`), not the Clock port, so this races real time rather than
//    driving a FakeClock. Two rules keep it honest under load: every deadline
//    is an ABSOLUTE offset from one start instant (a chain of `sleep(d)`
//    folds each step's overhead into the next), and every margin is a
//    FRACTION of the TTL rather than a fixed few hundred ms. The original
//    800ms/500ms version left 300ms of slack and flaked under `cargo
//    llvm-cov`, whose instrumented round trips cost ~500ms: the lease really
//    had expired and `b` really did win, so a stalled runner reported itself
//    as a lease-semantics bug.
// ---------------------------------------------------------------------------

async fn lease_grant_renew_and_takeover(db: &dyn Db) {
    let ttl = 2_000_i64;
    let ms = |n: i64| tokio::time::Duration::from_millis(n as u64);
    let res = "scheduler";
    let start = tokio::time::Instant::now();

    // Grant.
    let l = db.lease(res, "a", ttl).await.unwrap();
    assert_eq!(l.owner, "a");

    // No double-holding before expiry: a peer's request names the incumbent.
    let l = db.lease(res, "b", ttl).await.unwrap();
    assert_eq!(l.owner, "a", "an unexpired lease must not change hands");

    // Renew at 0.5·ttl — comfortably inside the original window.
    tokio::time::sleep_until(start + ms(ttl / 2)).await;
    let l = db.lease(res, "a", ttl).await.unwrap();
    assert_eq!(l.owner, "a", "the holder must be able to renew");
    let renewed_at = tokio::time::Instant::now();

    // Probe at 1.25·ttl: past the ORIGINAL expiry (1.0·ttl) but inside the
    // renewed one (~1.5·ttl). If renewal did not extend, `b` would win here.
    tokio::time::sleep_until(start + ms(ttl + ttl / 4)).await;
    let l = db.lease(res, "b", ttl).await.unwrap();
    // Sampled AFTER the probe returned, so it over-counts the true gap: if
    // even this upper bound sits inside the TTL, the lease was certainly live
    // when the store evaluated it, and `a` must still hold it.
    let since_renewal = renewed_at.elapsed();
    assert!(
        since_renewal < ms(ttl),
        "precondition lost to scheduling: the probe landed {since_renewal:?} after \
         the renewal, past the renewed {ttl}ms expiry — the runner stalled, so this \
         says nothing about lease semantics"
    );
    assert_eq!(
        l.owner, "a",
        "a renewed lease must be EXTENDED past the original expiry"
    );

    // Takeover: 2.0·ttl is a half-TTL past the renewed expiry (~1.5·ttl).
    tokio::time::sleep_until(start + ms(2 * ttl)).await;
    let l = db.lease(res, "b", ttl).await.unwrap();
    assert_eq!(l.owner, "b", "an expired lease must be taken over");
}

contract_test!(lease_semantics, lease_grant_renew_and_takeover);

/// git-bug da0af59 (5): a released lease is taken over at once, in the next
/// term; a release by a non-holder changes nothing.
async fn a_released_lease_is_taken_over_at_once(db: &dyn Db) {
    let ttl = 60_000_i64;
    let first = db.lease("plugin-runtime", "a", ttl).await.unwrap();
    assert_eq!(first.owner, "a");

    db.release_lease("plugin-runtime", "b").await.unwrap();
    assert_eq!(
        db.lease("plugin-runtime", "b", ttl).await.unwrap().owner,
        "a",
        "only the holder can release"
    );

    db.release_lease("plugin-runtime", "a").await.unwrap();
    let taken = db.lease("plugin-runtime", "b", ttl).await.unwrap();
    assert_eq!(taken.owner, "b", "taken over without waiting out the TTL");
    assert_eq!(
        taken.term,
        first.term + 1,
        "a takeover starts the next term"
    );
}

contract_test!(lease_release, a_released_lease_is_taken_over_at_once);

// ---------------------------------------------------------------------------
// 5. Outbox: exactly-once enqueue on the idempotency key; a claim hides the
//    message from other drainers for its visibility window (and an expired
//    claim is redeliverable); kind-scoped claims don't steal foreign work;
//    the failure counter is monotonic and a dead-lettered message is never
//    claimed again (the Db half of the ADR-0047 poison bound).
// ---------------------------------------------------------------------------

async fn outbox_claim_and_poison_semantics(db: &dyn Db) {
    let run = RunId("outbox-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();

    // Exactly-once enqueue: a duplicate idempotency key collapses.
    db.enqueue_outbox(&msg(&run, "launch_step", "m1"))
        .await
        .unwrap();
    db.enqueue_outbox(&msg(&run, "launch_step", "m1"))
        .await
        .unwrap();
    assert_eq!(db.outbox_depth().await.unwrap(), 1);

    // Claim hides the message from other drainers for the visibility window.
    let claimed = db.claim_outbox("a", None, 16, 60_000).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].idempotency_key, "m1");
    let m1_id = claimed[0].id;
    let stolen = db.claim_outbox("b", None, 16, 60_000).await.unwrap();
    assert!(
        stolen.is_empty(),
        "an unexpired claim must hide the message from other drainers"
    );

    // Dispatched: never redelivered, gone from the backlog gauge.
    db.mark_dispatched(m1_id).await.unwrap();
    assert!(db.claim_outbox("b", None, 16, 0).await.unwrap().is_empty());
    assert_eq!(db.outbox_depth().await.unwrap(), 0);

    // An EXPIRED claim is redeliverable (the crashed-drainer case): claiming
    // with a zero visibility window writes an already-expired claim, so any
    // later drainer — including one with a positive window — picks it up.
    db.enqueue_outbox(&msg(&run, "launch_step", "m2"))
        .await
        .unwrap();
    let first = db.claim_outbox("a", None, 16, 0).await.unwrap();
    assert_eq!(first.len(), 1);
    let redelivered = db.claim_outbox("b", None, 16, 60_000).await.unwrap();
    assert_eq!(
        redelivered.len(),
        1,
        "an expired claim must be redelivered to the next drainer"
    );
    let m2_id = redelivered[0].id;

    // Kind-scoped claims never steal foreign work. (m2 is still claimed by
    // "b" for 60s, so it cannot leak into these claims either.)
    db.enqueue_outbox(&msg(&run, "post_status", "m3"))
        .await
        .unwrap();
    let wrong_kind = db
        .claim_outbox("c", Some("launch_step"), 16, 0)
        .await
        .unwrap();
    assert!(
        wrong_kind.is_empty(),
        "a kind-scoped claim must not return other kinds: {wrong_kind:?}"
    );
    let right_kind = db
        .claim_outbox("c", Some("post_status"), 16, 0)
        .await
        .unwrap();
    assert_eq!(right_kind.len(), 1);
    assert_eq!(right_kind[0].idempotency_key, "m3");
    db.mark_dispatched(right_kind[0].id).await.unwrap();

    // Poison: each failed delivery bumps a monotonic counter; at the
    // scheduler's bound the message is dead-lettered and NEVER claimed again
    // (but retained — it only leaves the backlog gauge, not the table).
    for i in 1..=MAX_DELIVERY_ATTEMPTS {
        let n = db.record_outbox_failure(m2_id).await.unwrap();
        assert_eq!(n, i, "the failure counter must be monotonic");
    }
    db.dead_letter_outbox(m2_id).await.unwrap();
    let after = db.claim_outbox("d", None, 16, 0).await.unwrap();
    assert!(
        after.is_empty(),
        "a dead-lettered message must never be claimed again: {after:?}"
    );
    assert_eq!(db.outbox_depth().await.unwrap(), 0);
}

contract_test!(outbox_poison, outbox_claim_and_poison_semantics);

// ---------------------------------------------------------------------------
// 5b. Expedite (GH 287): an owner frees only its OWN unexpired claims on
//     pending messages of the kind and keys it names. Another drainer's claim
//     may be mid-poll (a drain), so it is never shortened (git-bug 068cc0b).
// ---------------------------------------------------------------------------

async fn outbox_expedite_frees_only_own_pending_claims(db: &dyn Db) {
    let run = RunId("expedite-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    let keys = |ks: &[&str]| ks.iter().map(|k| k.to_string()).collect::<Vec<_>>();

    // "b" holds k4; "a" holds k1, k2, k3 and a message of another kind.
    db.enqueue_outbox(&msg(&run, "launch_step", "k4"))
        .await
        .unwrap();
    assert_eq!(
        db.claim_outbox("b", None, 1, 60_000).await.unwrap().len(),
        1
    );
    for k in ["k1", "k2", "k3"] {
        db.enqueue_outbox(&msg(&run, "launch_step", k))
            .await
            .unwrap();
    }
    db.enqueue_outbox(&msg(&run, "post_status", "k5"))
        .await
        .unwrap();
    let held = db.claim_outbox("a", None, 16, 60_000).await.unwrap();
    assert_eq!(held.len(), 4);
    let k3 = held.iter().find(|m| m.idempotency_key == "k3").unwrap().id;
    db.mark_dispatched(k3).await.unwrap();

    let changed = db
        .expedite_outbox_claims("a", "launch_step", &keys(&["k1", "k3", "k4", "k5"]))
        .await
        .unwrap();
    assert_eq!(
        changed, 1,
        "only k1: k3 is dispatched, k4 is b's claim, k5 another kind"
    );
    let next = db.claim_outbox("c", None, 16, 60_000).await.unwrap();
    assert_eq!(
        next.iter()
            .map(|m| m.idempotency_key.as_str())
            .collect::<Vec<_>>(),
        vec!["k1"],
        "k2 was not named, and b's claim on k4 must still hide it"
    );

    // Nothing named, nothing changed; an already-lapsed own claim is not
    // counted (it is claimable as it is).
    assert_eq!(
        db.expedite_outbox_claims("a", "launch_step", &[])
            .await
            .unwrap(),
        0
    );
    db.enqueue_outbox(&msg(&run, "launch_step", "k6"))
        .await
        .unwrap();
    assert_eq!(db.claim_outbox("a", None, 16, 0).await.unwrap().len(), 1);
    assert_eq!(
        db.expedite_outbox_claims("a", "launch_step", &keys(&["k6"]))
            .await
            .unwrap(),
        0
    );

    // A claim whose last delivery failed is the pause before its retry: a
    // wake must not free it.
    db.enqueue_outbox(&msg(&run, "launch_step", "k7"))
        .await
        .unwrap();
    // (The claim also takes k6 back, its claim having lapsed.)
    let k7: Vec<_> = db
        .claim_outbox("a", None, 16, 60_000)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.idempotency_key == "k7")
        .collect();
    assert_eq!(k7.len(), 1);
    db.record_outbox_failure(k7[0].id).await.unwrap();
    assert_eq!(
        db.expedite_outbox_claims("a", "launch_step", &keys(&["k7"]))
            .await
            .unwrap(),
        0,
        "a claim after a failed delivery is not shortened"
    );
    assert!(db
        .claim_outbox("c", None, 16, 60_000)
        .await
        .unwrap()
        .is_empty());
}

contract_test!(
    outbox_expedite,
    outbox_expedite_frees_only_own_pending_claims
);

// A batch of re-claimed messages (settling polls, claimed before and shortened
// to a second) must not starve a message nobody has claimed yet.
async fn outbox_claim_serves_never_claimed_messages_first(db: &dyn Db) {
    let run = RunId("claim-order-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    for i in 0..3 {
        db.enqueue_outbox(&msg(&run, "launch_step", &format!("old{i}")))
            .await
            .unwrap();
    }
    // Claimed once, claim lapsed at once: claimable again, but not new.
    assert_eq!(db.claim_outbox("a", None, 16, 0).await.unwrap().len(), 3);
    db.enqueue_outbox(&msg(&run, "launch_step", "fresh"))
        .await
        .unwrap();
    let batch = db.claim_outbox("a", None, 2, 60_000).await.unwrap();
    assert_eq!(
        batch
            .iter()
            .map(|m| m.idempotency_key.as_str())
            .collect::<Vec<_>>(),
        vec!["old0", "fresh"],
        "the batch of 2 holds the oldest re-claim and the never-claimed message, in id order"
    );
}

contract_test!(
    outbox_claim_order,
    outbox_claim_serves_never_claimed_messages_first
);

// Neither class starves the other: 40 new intents must not hold back the
// polls of running work, and the polls must not hold back new intents.
async fn outbox_claim_batch_is_shared_between_new_and_lapsed(db: &dyn Db) {
    let run = RunId("claim-fair-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    for i in 0..5 {
        db.enqueue_outbox(&msg(&run, "launch_step", &format!("lapsed{i}")))
            .await
            .unwrap();
    }
    assert_eq!(db.claim_outbox("a", None, 16, 0).await.unwrap().len(), 5);
    for i in 0..40 {
        db.enqueue_outbox(&msg(&run, "launch_step", &format!("fresh{i}")))
            .await
            .unwrap();
    }
    let batch = db.claim_outbox("a", None, 16, 60_000).await.unwrap();
    let key = |m: &OutboxMessage| m.idempotency_key.clone();
    let lapsed = batch
        .iter()
        .filter(|m| key(m).starts_with("lapsed"))
        .count();
    let fresh = batch.iter().filter(|m| key(m).starts_with("fresh")).count();
    assert_eq!(batch.len(), 16);
    assert_eq!(
        (lapsed, fresh),
        (5, 11),
        "lapsed re-claims and fresh intents both served; unused lapsed slots go to fresh"
    );
}

contract_test!(
    outbox_claim_fair,
    outbox_claim_batch_is_shared_between_new_and_lapsed
);

// ---------------------------------------------------------------------------
// 6. Attempt-ordering determinism: attempts list back ordered by the
//    NUMERIC `a{n}` id suffix alone (so `a2` < `a10`), no matter the insertion
//    order or the `started_at` stamps — the frontier (`.last()`) that anchors
//    `?attempt=` reads and the settle-path guard must be stable and identical
//    across stores. `started_at` is NOT an order key (git-bug 90d767d): a
//    backwards clock skew across a leader failover stamps a retried `a2`
//    earlier than `a1`, and a gate-wait Attempt is minted with a frozen,
//    earlier `started_at` by design; either would make `a1` the frontier.
// ---------------------------------------------------------------------------

async fn attempts_list_in_stable_defined_order(db: &dyn Db) {
    let run = RunId("order-run".into());
    let step = StepId("s".into());
    seed_run_and_step(db, &run, &step).await;

    // Insert out of order; a1/a2/a10 tie on started_at (the FakeClock case),
    // a7 and a2 are stamped by a clock that went backwards.
    for a in [
        attempt("a10", 500),
        attempt("a1", 500),
        attempt("a7", 100), // skewed-early start: still sorts by its id
        attempt("a2", 400), // a retried a2 on a lagging leader's clock
    ] {
        db.record_attempt(&run, &step, &a).await.unwrap();
    }

    let ids: Vec<String> = db
        .attempts_of_step(&run, &step)
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.id.0)
        .collect();
    assert_eq!(
        ids,
        vec!["a1", "a2", "a7", "a10"],
        "attempts must order by the numeric id suffix alone"
    );

    // The same order must come back through the DAG snapshot read.
    let steps = db.steps_of_run(&run).await.unwrap();
    let snapshot_ids: Vec<String> = steps[0].attempts.iter().map(|a| a.id.0.clone()).collect();
    assert_eq!(snapshot_ids, vec!["a1", "a2", "a7", "a10"]);
}

contract_test!(attempt_ordering, attempts_list_in_stable_defined_order);

/// An Attempt id that is not `a<n>` with 1 to 18 digits has no number. It
/// fails no read and sorts oldest in both stores, ties by the id's bytes,
/// so both stores agree on which Attempt is the latest and carries the
/// allowed-failure mark.
async fn an_attempt_id_with_no_number_sorts_oldest(db: &dyn Db) {
    let run = RunId("odd-ids".into());
    let (lint, _) = two_running_steps(db, &run).await;
    for a in [
        attempt("a10", 2),
        attempt("legacy", 9),
        attempt("a1234567890123456789", 9),
        attempt("a2", 1),
    ] {
        db.record_attempt(&run, &lint, &a).await.unwrap();
    }
    let want = vec!["a1234567890123456789", "legacy", "a1", "a2", "a10"];
    let ids =
        |attempts: &[Attempt]| -> Vec<String> { attempts.iter().map(|a| a.id.0.clone()).collect() };
    let step = |steps: &[scarab_engine::StepRun], id: &StepId| {
        steps.iter().find(|s| &s.step == id).unwrap().clone()
    };
    assert_eq!(ids(&db.attempts_of_step(&run, &lint).await.unwrap()), want);
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(ids(&step(&steps, &lint).attempts), want);
    let batched = db.steps_of_runs(std::slice::from_ref(&run)).await.unwrap();
    assert_eq!(ids(&step(&batched[&run], &lint).attempts), want);

    // The frontier guard reads `a10` as the latest, and the mark lands there.
    fail_step(db, &run, &lint, &AttemptId("a10".into()), true).await;
    let steps = db.steps_of_run(&run).await.unwrap();
    assert!(step(&steps, &lint).is_allowed_failure());
    let row = db
        .list_runs(50)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.run == run)
        .unwrap();
    assert_eq!(row.allowed_failures, 1);
}

contract_test!(
    attempt_without_number,
    an_attempt_id_with_no_number_sorts_oldest
);

// ---------------------------------------------------------------------------
// 7. Launch-time workspace input steps (git-bug b6b8510): an attempt's
//    ordered root→step list round-trips in order, is absent (`None`) until
//    stamped, and a re-driven launch's write replaces the earlier one.
// ---------------------------------------------------------------------------

async fn attempt_workspace_input_steps_round_trip(db: &dyn Db) {
    let run = RunId("wis-run".into());
    let step = StepId("e".into());
    seed_run_and_step(db, &run, &step).await;
    let a1 = AttemptId("a1".into());
    db.record_attempt(&run, &step, &attempt("a1", 100))
        .await
        .unwrap();

    assert_eq!(
        db.attempt_workspace_input_steps(&run, &step, &a1)
            .await
            .unwrap(),
        None,
        "nothing stamped yet"
    );
    let ids = |v: &[&str]| v.iter().map(|s| StepId((*s).into())).collect::<Vec<_>>();
    db.set_attempt_workspace_input_steps(&run, &step, &a1, &ids(&["c", "b"]))
        .await
        .unwrap();
    db.set_attempt_workspace_input_steps(&run, &step, &a1, &ids(&["c", "a", "b"]))
        .await
        .unwrap();
    assert_eq!(
        db.attempt_workspace_input_steps(&run, &step, &a1)
            .await
            .unwrap(),
        Some(ids(&["c", "a", "b"])),
        "declared order kept; the last launch's write wins"
    );
}

contract_test!(
    attempt_workspace_input_steps,
    attempt_workspace_input_steps_round_trip
);

// ---------------------------------------------------------------------------
// git-bug cfb5edb: when an attempt's step process was first seen running. The
// first write wins, so a later poll cannot move the start of the timeout.
// ---------------------------------------------------------------------------

async fn attempt_execution_start_keeps_the_first_write(db: &dyn Db) {
    let run = RunId("exec-run".into());
    let step = StepId("e".into());
    seed_run_and_step(db, &run, &step).await;
    let a1 = AttemptId("a1".into());
    db.record_attempt(&run, &step, &attempt("a1", 100))
        .await
        .unwrap();

    assert_eq!(
        db.attempt_execution_started(&run, &step, &a1)
            .await
            .unwrap(),
        None,
        "not seen running yet"
    );
    assert_eq!(
        db.mark_attempt_execution_started(&run, &step, &a1, Timestamp(500))
            .await
            .unwrap(),
        Timestamp(500)
    );
    assert_eq!(
        db.mark_attempt_execution_started(&run, &step, &a1, Timestamp(900))
            .await
            .unwrap(),
        Timestamp(500),
        "a later poll returns the first time"
    );
    assert_eq!(
        db.attempt_execution_started(&run, &step, &a1)
            .await
            .unwrap(),
        Some(Timestamp(500))
    );
}

contract_test!(
    attempt_execution_start,
    attempt_execution_start_keeps_the_first_write
);

// ---------------------------------------------------------------------------
// Results ingest (ADR-0042; review safety S1): externally POSTed results land
// only on the step's RUNNING FRONTIER attempt; a superseded attempt's, or a
// late one after the step settled, is a Conflict that writes nothing.
// ---------------------------------------------------------------------------

async fn ingested_results_land_only_on_the_running_frontier(db: &dyn Db) {
    let (run, step) = (RunId("r-ingest".into()), StepId("s".into()));
    seed_run_and_step(db, &run, &step).await;
    let results =
        |v: &str| std::collections::BTreeMap::from([("v".to_string(), serde_json::json!(v))]);
    let (a1, a2) = (AttemptId("a1".into()), AttemptId("a2".into()));
    db.record_attempt(&run, &step, &attempt("a1", 1))
        .await
        .unwrap();
    assert!(
        matches!(
            db.ingest_attempt_results(&run, &step, &a1, &results("pending"))
                .await,
            Err(DbError::Conflict)
        ),
        "not running yet"
    );
    db.record_step_transition(&run, &step, StepStatus::Pending, StepStatus::Running)
        .await
        .unwrap();
    db.record_attempt(&run, &step, &attempt("a2", 2))
        .await
        .unwrap();
    assert!(
        matches!(
            db.ingest_attempt_results(&run, &step, &a1, &results("stale"))
                .await,
            Err(DbError::Conflict)
        ),
        "a1 is not the frontier"
    );
    db.ingest_attempt_results(&run, &step, &a2, &results("a2"))
        .await
        .unwrap();
    assert_eq!(
        db.attempt_results(&run, &step, &a2).await.unwrap(),
        results("a2")
    );
    db.record_step_transition(&run, &step, StepStatus::Running, StepStatus::Succeeded)
        .await
        .unwrap();
    assert!(
        matches!(
            db.ingest_attempt_results(&run, &step, &a2, &results("late"))
                .await,
            Err(DbError::Conflict)
        ),
        "the step settled"
    );
    assert_eq!(db.step_results(&run, &step).await.unwrap(), results("a2"));
    assert!(db
        .attempt_results(&run, &step, &a1)
        .await
        .unwrap()
        .is_empty());
}

contract_test!(
    ingest_attempt_results_frontier,
    ingested_results_land_only_on_the_running_frontier
);

// ---------------------------------------------------------------------------
// Batched step read (review fit-F8): `steps_of_runs` is `steps_of_run` for a
// whole page — the same steps, statuses, needs, gate kinds and attempt order
// per run — with a run that has no steps (or is unknown) absent.
// ---------------------------------------------------------------------------

async fn steps_of_runs_is_steps_of_run_per_run(db: &dyn Db) {
    let (r1, r2, empty) = (
        RunId("r-batch-1".into()),
        RunId("r-batch-2".into()),
        RunId("r-batch-empty".into()),
    );
    for run in [&r1, &r2] {
        db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
        let (build, gate) = (StepId("build".into()), StepId("gate".into()));
        db.create_step_run(run, &build, None, &[], Timestamp(0))
            .await
            .unwrap();
        db.create_step_run(run, &gate, None, std::slice::from_ref(&build), Timestamp(0))
            .await
            .unwrap();
        db.set_step_gate(run, &gate, "manual", None).await.unwrap();
        db.record_step_transition(run, &build, StepStatus::Pending, StepStatus::Running)
            .await
            .unwrap();
        // Out of insertion order, and `a10` after `a2` numerically.
        for (id, at) in [("a10", 10), ("a1", 1), ("a2", 2)] {
            db.record_attempt(run, &build, &attempt(id, at))
                .await
                .unwrap();
        }
    }
    db.create_run(&empty, 1, 1, Timestamp(0)).await.unwrap();

    let batched = db
        .steps_of_runs(&[
            r1.clone(),
            r2.clone(),
            empty.clone(),
            RunId("r-batch-unknown".into()),
        ])
        .await
        .unwrap();
    assert_eq!(batched.len(), 2, "only runs with steps");
    for run in [&r1, &r2] {
        assert_eq!(
            format!("{:?}", batched[run]),
            format!("{:?}", db.steps_of_run(run).await.unwrap()),
            "{} batched like steps_of_run",
            run.0
        );
    }
    let ids: Vec<&str> = batched[&r1][0]
        .attempts
        .iter()
        .map(|a| a.id.0.as_str())
        .collect();
    assert_eq!(ids, ["a1", "a2", "a10"]);
    assert!(db.steps_of_runs(&[]).await.unwrap().is_empty());
}

contract_test!(steps_of_runs_batched, steps_of_runs_is_steps_of_run_per_run);

// ---------------------------------------------------------------------------
// Red team R2-E3: a transition that acts on a step's in-flight attempt names
// it (`AttemptFrontier`), and a run transition names the reopen generation
// its caller read — so a step or run that went round (cancelled, rerun,
// back in the same status) between the read and the commit is a Conflict
// with nothing written, never an ABA hit on the stale attempt/generation.
// ---------------------------------------------------------------------------

async fn transitions_are_guarded_by_frontier_and_generation(db: &dyn Db) {
    use scarab_engine::{AttemptFrontier, AttemptStamp};
    let run = RunId("aba-run".into());
    let step = StepId("s".into());
    seed_run_and_step(db, &run, &step).await;
    db.record_step_transition(&run, &step, StepStatus::Pending, StepStatus::Running)
        .await
        .unwrap();
    let (a1, a2, a10) = (
        AttemptId("a1".into()),
        AttemptId("a2".into()),
        AttemptId("a10".into()),
    );
    db.record_attempt(&run, &step, &attempt("a1", 1))
        .await
        .unwrap();
    let cancelled = AttemptStamp::Outcome(AttemptOutcome::Cancelled);
    let to_cancelled = |frontier, stamp| {
        db.commit_step_transition(
            &run,
            &step,
            StepStatus::Running,
            StepStatus::Cancelled,
            frontier,
            stamp,
            &[],
            &[],
        )
    };
    // A frontier that names no attempt, or the wrong one, conflicts.
    assert!(matches!(
        to_cancelled(AttemptFrontier::Is(None), None).await,
        Err(DbError::Conflict)
    ));
    // a2 minted after the read of a1: the read's frontier is stale.
    db.record_attempt(&run, &step, &attempt("a2", 2))
        .await
        .unwrap();
    assert!(matches!(
        to_cancelled(AttemptFrontier::Is(Some(&a1)), Some((&a1, &cancelled))).await,
        Err(DbError::Conflict)
    ));
    // Nothing of the loser landed: still Running, a1 unstamped.
    let s = &db.steps_of_run(&run).await.unwrap()[0];
    assert_eq!(s.status, StepStatus::Running);
    assert_eq!(s.attempts[0].outcome, AttemptOutcome::Running);
    // Latest by mint ORDER, numerically: a10 outranks a2.
    db.record_attempt(&run, &step, &attempt("a10", 3))
        .await
        .unwrap();
    assert!(matches!(
        to_cancelled(AttemptFrontier::Is(Some(&a2)), None).await,
        Err(DbError::Conflict)
    ));
    to_cancelled(AttemptFrontier::Is(Some(&a10)), Some((&a10, &cancelled)))
        .await
        .unwrap();
    let s = &db.steps_of_run(&run).await.unwrap()[0];
    assert_eq!(s.status, StepStatus::Cancelled);
    assert_eq!(
        s.attempts.last().map(|a| (&a.id, a.outcome)),
        Some((&a10, AttemptOutcome::Cancelled))
    );

    // Run grain: the generation the caller read.
    let run = &run;
    let run_to = |status, to, generation| async move {
        let guard = RunGuard {
            status,
            generation,
            rearm_seq: 0,
        };
        db.commit_run_transition(None, run, &guard, to, &[], &[])
            .await
    };
    run_to(RunStatus::Pending, RunStatus::Running, 0)
        .await
        .unwrap();
    run_to(RunStatus::Running, RunStatus::Cancelled, 0)
        .await
        .unwrap();
    // The reopen bumps the generation…
    run_to(RunStatus::Cancelled, RunStatus::Running, 0)
        .await
        .unwrap();
    assert_eq!(db.run_reopen_generation(run).await.unwrap(), 1);
    // …so a writer that read generation 0 conflicts, though the status
    // matches again (ABA), and nothing changes.
    assert!(matches!(
        run_to(RunStatus::Running, RunStatus::Cancelled, 0).await,
        Err(DbError::Conflict)
    ));
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Running));
    run_to(RunStatus::Running, RunStatus::Cancelled, 1)
        .await
        .unwrap();
}

contract_test!(
    transitions_guarded_by_frontier_and_generation,
    transitions_are_guarded_by_frontier_and_generation
);

// ---------------------------------------------------------------------------
// `outbox_key_pending`: an intent exists and is neither dispatched nor
// dead-lettered — what an attempt teardown asks of a `launch:` intent before
// it calls an attempt with no handle gone.
// ---------------------------------------------------------------------------

async fn outbox_key_pending_is_neither_dispatched_nor_dead(db: &dyn Db) {
    let run = RunId("pending-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    assert!(!db.outbox_key_pending("k-absent").await.unwrap());
    for key in ["k-done", "k-dead"] {
        db.enqueue_outbox(&msg(&run, "kind-p", key)).await.unwrap();
        assert!(db.outbox_key_pending(key).await.unwrap(), "{key}");
    }
    let claimed = db
        .claim_outbox("o", Some("kind-p"), 10, 60_000)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 2);
    assert!(
        db.outbox_key_pending("k-done").await.unwrap(),
        "claimed is still pending"
    );
    for m in claimed {
        if m.idempotency_key == "k-done" {
            db.mark_dispatched(m.id).await.unwrap();
        } else {
            db.dead_letter_outbox(m.id).await.unwrap();
        }
    }
    assert!(!db.outbox_key_pending("k-done").await.unwrap());
    assert!(!db.outbox_key_pending("k-dead").await.unwrap());
}

contract_test!(
    outbox_key_pending_contract,
    outbox_key_pending_is_neither_dispatched_nor_dead
);

/// Refused Run creations (ADR-0076): kept per Project, listed newest first,
/// read back with every field.
async fn refused_runs_list_per_project_newest_first(db: &dyn Db) {
    let refused = |project: &str, at: i64, kind: &str| scarab_engine::RefusedRun {
        id: 0,
        org: "acme".into(),
        project: project.into(),
        pipeline: ".scarab/ci.yaml".into(),
        trigger_kind: "push".into(),
        actor: Some("octocat".into()),
        git_ref: Some("refs/heads/main".into()),
        sha: Some("1234567890abcdef1234567890abcdef12345678".into()),
        title: Some("Bump chart".into()),
        reason_kind: kind.into(),
        message: format!("refused: {kind}"),
        errors: serde_json::json!([{ "kind": "other", "message": kind }]),
        created_at: Timestamp(at),
    };
    db.record_refused_run(&refused("web", 10, "compile"))
        .await
        .unwrap();
    db.record_refused_run(&refused("web", 20, "yanked"))
        .await
        .unwrap();
    db.record_refused_run(&refused("api", 30, "policy"))
        .await
        .unwrap();
    let web = db.refused_runs_for_tenant("acme", "web", 10).await.unwrap();
    assert_eq!(
        web.iter()
            .map(|r| r.reason_kind.as_str())
            .collect::<Vec<_>>(),
        vec!["yanked", "compile"]
    );
    let first = &web[0];
    assert!(first.id > 0);
    assert_eq!(first.actor.as_deref(), Some("octocat"));
    assert_eq!(first.git_ref.as_deref(), Some("refs/heads/main"));
    assert_eq!(first.title.as_deref(), Some("Bump chart"));
    assert_eq!(first.errors[0]["message"], "yanked");
    assert_eq!(first.created_at, Timestamp(20));
    assert_eq!(
        db.refused_runs_for_tenant("acme", "web", 1)
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(db
        .refused_runs_for_tenant("globex", "web", 10)
        .await
        .unwrap()
        .is_empty());
}

contract_test!(
    refused_runs_contract,
    refused_runs_list_per_project_newest_first
);

/// A repository's Runs and refused triggers are listed under any spelling
/// of its name, as a role on the Project covers every spelling
/// (pre-release review 0.14.0 A2, owner decision: Project names compare
/// ignoring case everywhere). `GET /v1/repos/acme/web-api/runs` lists
/// `Web-API`'s Runs, and those recorded under an older spelling. The org is
/// compared as written.
async fn repository_lists_read_any_spelling_of_its_name(db: &dyn Db) {
    for (id, at, project) in [("r-old", 10, "web-api"), ("r-new", 20, "Web-API")] {
        let run = RunId(id.into());
        db.create_run(&run, 1, 1, Timestamp(at)).await.unwrap();
        db.set_run_tenant(&run, "acme", project).await.unwrap();
    }
    let other = RunId("r-other".into());
    db.create_run(&other, 1, 1, Timestamp(30)).await.unwrap();
    db.set_run_tenant(&other, "acme", "web").await.unwrap();
    let runs = |rows: Vec<scarab_engine::RunSummary>| -> Vec<String> {
        rows.into_iter().map(|r| r.run.0).collect()
    };
    for spelling in ["web-api", "WEB-API", "Web-API"] {
        assert_eq!(
            runs(
                db.list_runs_for_tenant("acme", spelling, &Default::default(), 10)
                    .await
                    .unwrap()
            ),
            vec!["r-new", "r-old"],
            "{spelling}"
        );
    }
    assert!(db
        .list_runs_for_tenant("ACME", "web-api", &Default::default(), 10)
        .await
        .unwrap()
        .is_empty());

    for project in ["web-api", "Web-API"] {
        db.record_refused_run(&scarab_engine::RefusedRun {
            id: 0,
            org: "acme".into(),
            project: project.into(),
            pipeline: ".scarab/ci.yaml".into(),
            trigger_kind: "push".into(),
            actor: None,
            git_ref: None,
            sha: None,
            title: None,
            reason_kind: "compile".into(),
            message: project.into(),
            errors: serde_json::json!([]),
            created_at: Timestamp(40),
        })
        .await
        .unwrap();
    }
    let refused = db
        .refused_runs_for_tenant("acme", "WEB-API", 10)
        .await
        .unwrap();
    assert_eq!(refused.len(), 2, "{refused:?}");
    assert!(db
        .refused_runs_for_tenant("ACME", "web-api", 10)
        .await
        .unwrap()
        .is_empty());
}

contract_test!(
    repository_lists_any_spelling,
    repository_lists_read_any_spelling_of_its_name
);

/// The Projects whose Runs deployed into an Environment, from Run history
/// (git-bug d002a0c): one name per Project, sorted, any status, only that
/// Environment's and only that org's.
async fn projects_with_runs_in_reads_run_history(db: &dyn Db) {
    let deploy = |org: &str, project: &str, environment: &str| scarab_engine::DeployContext {
        org: org.into(),
        project: project.into(),
        environment: environment.into(),
        git_ref: "refs/heads/main".into(),
        locked_out: false,
    };
    for (id, ctx) in [
        ("r1", Some(deploy("acme", "web", "prod"))),
        ("r2", Some(deploy("acme", "api", "prod"))),
        ("r3", Some(deploy("acme", "web", "prod"))),
        ("r4", Some(deploy("acme", "jobs", "staging"))),
        ("r5", Some(deploy("globex", "web2", "prod"))),
        ("r6", None),
    ] {
        let run = RunId(id.into());
        db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
        if let Some(ctx) = ctx {
            db.set_run_deploy_context(&run, &ctx).await.unwrap();
        }
    }
    assert_eq!(
        db.projects_with_runs_in("acme", "prod").await.unwrap(),
        ["api", "web"]
    );
    assert_eq!(
        db.projects_with_runs_in("acme", "staging").await.unwrap(),
        ["jobs"]
    );
    assert!(db
        .projects_with_runs_in("acme", "nowhere")
        .await
        .unwrap()
        .is_empty());
}

contract_test!(
    projects_with_runs_in_contract,
    projects_with_runs_in_reads_run_history
);

/// An index a `CONCURRENTLY` migration builds, as Postgres holds it:
/// `(valid, unique)`, or `None` with no index of that name.
async fn index_state(pool: &sqlx::PgPool, name: &str) -> Option<(bool, bool)> {
    sqlx::query_as(
        "SELECT i.indisvalid, i.indisunique FROM pg_index i
         WHERE i.indexrelid = to_regclass($1)",
    )
    .bind(name)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// Leave index `name` on `table (column)` invalid the way a failed
/// `CONCURRENTLY` build does: a unique build over two rows with one value
/// fails.
async fn break_index(pool: &sqlx::PgPool, name: &str, table: &str, column: &str) {
    sqlx::raw_sql(&format!("DROP INDEX IF EXISTS {name}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::raw_sql(&format!(
        "CREATE UNIQUE INDEX CONCURRENTLY {name} ON {table} ({column})"
    ))
    .execute(pool)
    .await
    .unwrap_err();
    assert_eq!(index_state(pool, name).await, Some((false, true)));
}

/// A migration's `CONCURRENTLY` index: a build that fails or is killed
/// leaves an invalid index of its name, which `IF NOT EXISTS` passes over;
/// `migrate` builds it again, when the migration runs again (the failed run
/// was not recorded) and when it is recorded already. `seed` writes two rows
/// with one value of the column. Kills: an invalid index left in place,
/// which the planner never uses; an index left out of `CONCURRENT_INDEXES`.
async fn rebuilds_an_invalid_concurrent_index(
    name: &str,
    table: &str,
    column: &str,
    version: i64,
    seed: impl for<'a> Fn(
        &'a PostgresDb,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>>,
) {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    assert_eq!(index_state(&tdb.pool, name).await, Some((true, false)));
    seed(&db).await;

    // The build failed, so the migration was not recorded: it runs again.
    break_index(&tdb.pool, name, table, column).await;
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = $1")
        .bind(version)
        .execute(&tdb.pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    assert_eq!(index_state(&tdb.pool, name).await, Some((true, false)));

    // The migration recorded with the index invalid.
    break_index(&tdb.pool, name, table, column).await;
    db.migrate().await.unwrap();
    assert_eq!(index_state(&tdb.pool, name).await, Some((true, false)));
    tdb.cleanup().await;
}

/// 0100's `attempts_started_at_idx`.
#[tokio::test]
async fn migrate_builds_again_an_index_a_failed_concurrent_build_left_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "attempts_started_at_idx",
        "attempts",
        "started_at",
        100,
        |db| {
            Box::pin(async move {
                let (run, step) = (RunId("r-idx".into()), StepId("build".into()));
                seed_run_and_step(db, &run, &step).await;
                for a in ["a1", "a2"] {
                    db.record_attempt(&run, &step, &attempt(a, 7))
                        .await
                        .unwrap();
                }
            })
        },
    )
    .await;
}

/// M3: 0105's `webhook_deliveries_at_idx` (ADR-0083 §9).
#[tokio::test]
async fn migrate_builds_webhook_deliveries_at_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "webhook_deliveries_at_idx",
        "webhook_deliveries",
        "at",
        105,
        |db| {
            Box::pin(async move {
                for id in ["d1", "d2"] {
                    sqlx::query(
                        "INSERT INTO webhook_deliveries (forge, id, at) VALUES ('github', $1, 7)",
                    )
                    .bind(id)
                    .execute(db.pool_for_tests())
                    .await
                    .unwrap();
                }
            })
        },
    )
    .await;
}

/// 0132's `runs_tenant_project_key_idx`, the repository runs list's index
/// by the folded Project name.
#[tokio::test]
async fn migrate_builds_runs_tenant_project_key_idx_again_when_it_is_invalid() {
    rebuilds_an_invalid_concurrent_index(
        "runs_tenant_project_key_idx",
        "runs",
        "tenant_org",
        132,
        |db| {
            Box::pin(async move {
                for id in ["r1", "r2"] {
                    let run = RunId(id.into());
                    db.create_run(&run, 1, 1, Timestamp(7)).await.unwrap();
                    db.set_run_tenant(&run, "acme", "web").await.unwrap();
                }
            })
        },
    )
    .await;
}

// ---------------------------------------------------------------------------
// Step keys: the store mints a key when it makes a step row — 12 characters of
// lowercase base32, distinct within the run — and the key never changes: a
// new attempt, a rerun's re-arm and a step added later (a new Take) leave the
// keys already handed out alone. `step_by_key` finds a step by its key within
// its own run only.
// ---------------------------------------------------------------------------

async fn step_keys_are_minted_unique_and_stable(db: &dyn Db) {
    let (run, other) = (RunId("r-keys".into()), RunId("r-keys-other".into()));
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_run(&other, 1, 1, Timestamp(0)).await.unwrap();
    let ids = ["build", "amd64/image", "test[os=linux,arch=arm64]"];
    for id in ids {
        db.create_step_run(&run, &StepId(id.into()), None, &[], Timestamp(0))
            .await
            .unwrap();
    }
    db.create_step_run(&other, &StepId("build".into()), None, &[], Timestamp(0))
        .await
        .unwrap();

    let keys_of = |steps: Vec<scarab_engine::StepRun>| {
        steps
            .into_iter()
            .map(|s| (s.step.0, s.key.expect("steps_of_run reads the key")))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = keys_of(db.steps_of_run(&run).await.unwrap());
    assert_eq!(before.len(), 3);
    for (id, key) in &before {
        assert!(scarab_engine::is_step_key_shape(key), "{id}: {key}");
        assert_eq!(
            db.step_key(&run, &StepId(id.clone()))
                .await
                .unwrap()
                .as_ref(),
            Some(key)
        );
        assert_eq!(
            db.step_by_key(&run, key).await.unwrap(),
            Some(StepId(id.clone()))
        );
        // A key names a step of its own run only.
        assert_eq!(db.step_by_key(&other, key).await.unwrap(), None);
    }
    let distinct: std::collections::BTreeSet<_> = before.values().collect();
    assert_eq!(
        distinct.len(),
        3,
        "keys are distinct within a run: {before:?}"
    );
    assert_eq!(db.step_by_key(&run, "aaaaaaaaaaaa").await.unwrap(), None);
    assert_eq!(
        db.step_key(&run, &StepId("missing".into())).await.unwrap(),
        None
    );

    // A first attempt, a failure, a rerun's re-arm and a second attempt.
    let build = StepId("build".into());
    db.record_step_transition(&run, &build, StepStatus::Pending, StepStatus::Running)
        .await
        .unwrap();
    db.record_attempt(&run, &build, &attempt("a1", 1))
        .await
        .unwrap();
    db.record_step_transition(&run, &build, StepStatus::Running, StepStatus::Failed)
        .await
        .unwrap();
    db.record_step_transition(&run, &build, StepStatus::Failed, StepStatus::Pending)
        .await
        .unwrap();
    db.record_attempt(&run, &build, &attempt("a2", 2))
        .await
        .unwrap();
    // A later Take adds a step to the same run.
    db.create_step_run(&run, &StepId("publish".into()), None, &[], Timestamp(3))
        .await
        .unwrap();

    let mut after = keys_of(db.steps_of_run(&run).await.unwrap());
    let publish = after.remove("publish").expect("the added step has a key");
    assert_eq!(after, before, "keys survive attempts, reruns and new steps");
    assert!(!before.values().any(|k| *k == publish));
    let batched = db.steps_of_runs(std::slice::from_ref(&run)).await.unwrap();
    assert!(batched[&run].iter().all(|s| s.key.is_some()));
}

contract_test!(step_keys, step_keys_are_minted_unique_and_stable);

/// A Run's Pipeline file reads back as written, a commit-less read keeps no
/// sha, and a Run with none recorded (an inline Run) reads `None`.
async fn run_pipeline_source_round_trips(db: &dyn Db) {
    let run = RunId("r-manifest".into());
    let inline = RunId("r-inline".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_run(&inline, 1, 1, Timestamp(0)).await.unwrap();
    assert_eq!(db.run_pipeline_source(&run).await.unwrap(), None);
    let file = scarab_engine::RunPipelineSource {
        path: ".scarab/ci.yaml".into(),
        source: "on:\n  push: {}\nsteps:\n  - { id: test, image: busybox }\n".into(),
        sha: Some("1234567890abcdef1234567890abcdef12345678".into()),
    };
    db.set_run_pipeline_source(&run, &file).await.unwrap();
    assert_eq!(
        db.run_pipeline_source(&run).await.unwrap(),
        Some(file.clone())
    );
    let at_tag = scarab_engine::RunPipelineSource { sha: None, ..file };
    db.set_run_pipeline_source(&run, &at_tag).await.unwrap();
    assert_eq!(db.run_pipeline_source(&run).await.unwrap(), Some(at_tag));
    assert_eq!(db.run_pipeline_source(&inline).await.unwrap(), None);
    assert_eq!(
        db.run_pipeline_source(&RunId("r-unknown".into()))
            .await
            .unwrap(),
        None
    );
}

contract_test!(run_manifest_source, run_pipeline_source_round_trips);

/// What a runs-list row says beside the run's own columns: the first of a
/// failed run's failed steps and how many failed, a suspended governed
/// run's Environment approval gates from its IR, and the newer Run that
/// cancelled a run (shown only once it is cancelled; the first mark kept).
async fn run_summaries_carry_the_list_facts(db: &dyn Db) {
    let tenant = |run: &RunId| {
        let run = run.clone();
        async move {
            db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
            db.set_run_tenant(&run, "acme", "web").await.unwrap();
        }
    };
    let start = |run: &RunId, step: &str, started: i64| {
        let (run, step) = (run.clone(), StepId(step.into()));
        async move {
            db.create_step_run(&run, &step, None, &[], Timestamp(0))
                .await
                .unwrap();
            db.record_attempt(&run, &step, &attempt(&format!("{}-a1", step.0), started))
                .await
                .unwrap();
            for (from, next) in [
                (StepStatus::Pending, StepStatus::Ready),
                (StepStatus::Ready, StepStatus::Running),
            ] {
                db.record_step_transition(&run, &step, from, next)
                    .await
                    .unwrap();
            }
        }
    };
    let end = |run: &RunId, step: &str, to: StepStatus| {
        let (run, step) = (run.clone(), StepId(step.into()));
        async move {
            db.record_step_transition(&run, &step, StepStatus::Running, to)
                .await
                .unwrap();
            // Postgres stamps a step's change to the millisecond.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    };

    // `build` starts first and sorts first, but `test` fails first; `lint`
    // passes.
    let failed = RunId("r-failed".into());
    tenant(&failed).await;
    start(&failed, "build", 10).await;
    start(&failed, "test", 20).await;
    start(&failed, "lint", 30).await;
    end(&failed, "test", StepStatus::Failed).await;
    end(&failed, "build", StepStatus::Failed).await;
    end(&failed, "lint", StepStatus::Succeeded).await;
    db.record_transition(&failed, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    db.record_transition(&failed, RunStatus::Running, RunStatus::Failed)
        .await
        .unwrap();

    // Held at its gates, in a Run the `production` Environment governs.
    let held = RunId("r-held".into());
    tenant(&held).await;
    db.store_run_ir(
        &held,
        &serde_json::json!({ "ir_version": 1, "steps": [
            { "id": "build", "image": "busybox" },
            { "id": "qa", "gate": "manual", "environment_approval_gate": false },
            { "id": "environment-approval", "gate": "manual", "environment_approval_gate": true },
            { "id": "legacy", "gate": "manual" },
            { "id": "soak", "gate": "timer" },
        ]}),
    )
    .await
    .unwrap();
    db.set_run_deploy_context(
        &held,
        &scarab_engine::DeployContext {
            org: "acme".into(),
            project: "web".into(),
            environment: "production".into(),
            git_ref: "refs/heads/main".into(),
            locked_out: false,
        },
    )
    .await
    .unwrap();
    db.record_transition(&held, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    db.record_transition(&held, RunStatus::Running, RunStatus::Suspended)
        .await
        .unwrap();

    // `older` was cancelled for `newer`; `finished` was marked and then
    // finished before the cancel reached it.
    let (older, newer, other, finished) = (
        RunId("r-older".into()),
        RunId("r-newer".into()),
        RunId("r-other".into()),
        RunId("r-finished".into()),
    );
    for run in [&older, &newer, &finished] {
        tenant(run).await;
        db.record_transition(run, RunStatus::Pending, RunStatus::Running)
            .await
            .unwrap();
    }
    db.set_run_superseded_by(&older, &newer).await.unwrap();
    db.set_run_superseded_by(&older, &other).await.unwrap();
    db.record_transition(&older, RunStatus::Running, RunStatus::Cancelled)
        .await
        .unwrap();
    db.set_run_superseded_by(&finished, &newer).await.unwrap();
    db.record_transition(&finished, RunStatus::Running, RunStatus::Succeeded)
        .await
        .unwrap();

    let rows = db
        .list_runs_for_tenant("acme", "web", &Default::default(), 10)
        .await
        .unwrap();
    let row = |run: &RunId| rows.iter().find(|r| &r.run == run).unwrap().clone();
    let ids = |steps: &[StepId]| steps.iter().map(|s| s.0.clone()).collect::<Vec<_>>();

    let f = row(&failed);
    assert_eq!(f.failed_step, Some(StepId("test".into())));
    assert_eq!(f.failed_steps, 2);
    assert!(f.environment_approval_gates.is_empty());

    let h = row(&held);
    assert_eq!(h.failed_step, None);
    assert_eq!(h.failed_steps, 0);
    assert_eq!(
        ids(&h.environment_approval_gates),
        vec!["environment-approval", "legacy"]
    );

    assert_eq!(row(&older).replaced_by, Some(newer.clone()));
    assert_eq!(row(&finished).replaced_by, None);
    assert_eq!(row(&newer).replaced_by, None);
}

contract_test!(run_list_facts, run_summaries_carry_the_list_facts);

/// The runs list says a suspended Run an Environment governs waits on an
/// Environment approval gate for each `manual` gate not marked `false` and
/// not a Fork Run approval gate (ADR-0086 §9), whatever its mark: that gate
/// is released by write on the repository, so labelling it the
/// Environment's would send the wrong people to approve it. A step whose
/// `origin` is missing, null, empty, not an array, or holds no link of that
/// kind has no fork link. The SQL and the in-memory store agree on each.
async fn run_summaries_never_count_a_fork_run_approval_gate(db: &dyn Db) {
    use serde_json::json;
    let fork = || json!([{ "kind": "fork_run_approval_gate", "name": "all", "content_hash": "" }]);
    // (case, the gate Step as stored, it counts as an Environment approval gate)
    let cases = [
        (
            "environment-marked",
            json!({ "id": "g", "gate": "manual", "environment_approval_gate": true,
                    "origin": [{ "kind": "environment", "name": "production", "content_hash": "" }] }),
            true,
        ),
        (
            "fork-unmarked",
            json!({ "id": "g", "gate": "manual", "origin": fork() }),
            false,
        ),
        (
            "fork-marked-false",
            json!({ "id": "g", "gate": "manual", "environment_approval_gate": false, "origin": fork() }),
            false,
        ),
        (
            "fork-marked-true",
            json!({ "id": "g", "gate": "manual", "environment_approval_gate": true, "origin": fork() }),
            false,
        ),
        (
            "fork-after-a-library-link",
            json!({ "id": "g", "gate": "manual", "origin": [
                { "kind": "library", "name": "lib", "content_hash": "abc" },
                { "kind": "fork_run_approval_gate", "name": "all", "content_hash": "" }] }),
            false,
        ),
        (
            "plain-marked-false",
            json!({ "id": "g", "gate": "manual", "environment_approval_gate": false }),
            false,
        ),
        (
            "no-origin-key",
            json!({ "id": "g", "gate": "manual" }),
            true,
        ),
        (
            "origin-null",
            json!({ "id": "g", "gate": "manual", "origin": null }),
            true,
        ),
        (
            "origin-empty",
            json!({ "id": "g", "gate": "manual", "origin": [] }),
            true,
        ),
        (
            "origin-not-an-array",
            json!({ "id": "g", "gate": "manual", "origin": "fork_run_approval_gate" }),
            true,
        ),
        (
            "origin-link-not-an-object",
            json!({ "id": "g", "gate": "manual", "origin": ["fork_run_approval_gate"] }),
            true,
        ),
    ];
    for (case, gate, _) in &cases {
        let run = RunId(format!("r-{case}"));
        db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
        db.set_run_tenant(&run, "acme", "web").await.unwrap();
        db.store_run_ir(
            &run,
            &json!({ "ir_version": 1, "steps": [{ "id": "build", "image": "busybox" }, gate] }),
        )
        .await
        .unwrap();
        db.set_run_deploy_context(
            &run,
            &scarab_engine::DeployContext {
                org: "acme".into(),
                project: "web".into(),
                environment: "production".into(),
                git_ref: "refs/heads/main".into(),
                locked_out: false,
            },
        )
        .await
        .unwrap();
        db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
            .await
            .unwrap();
        db.record_transition(&run, RunStatus::Running, RunStatus::Suspended)
            .await
            .unwrap();
    }

    let rows = db
        .list_runs_for_tenant("acme", "web", &Default::default(), 50)
        .await
        .unwrap();
    for (case, _, counts) in &cases {
        let run = RunId(format!("r-{case}"));
        let row = rows
            .iter()
            .find(|r| r.run == run)
            .unwrap_or_else(|| panic!("{case}: not listed"));
        assert_eq!(
            row.environment_approval_gates,
            if *counts {
                vec![StepId("g".into())]
            } else {
                vec![]
            },
            "{case}"
        );
    }
}

contract_test!(
    run_list_fork_gate,
    run_summaries_never_count_a_fork_run_approval_gate
);

/// A Run gets one number (git-bug 7225678): allocating again for a Run that
/// has one returns the same number and does not move the repo's counter, so
/// the next Run of the repo gets the next number. Allocating for a Run that
/// does not exist is an error and moves nothing.
async fn run_number_is_allocated_once_per_run(db: &dyn Db) {
    let first = RunId("num-first".into());
    let second = RunId("num-second".into());
    for run in [&first, &second] {
        db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
        db.set_run_tenant(run, "acme", "app").await.unwrap();
    }

    let n = db.allocate_run_number(&first, "acme", "app").await.unwrap();
    assert_eq!(n, 1);
    assert_eq!(
        db.allocate_run_number(&first, "acme", "app").await.unwrap(),
        1,
        "a numbered Run keeps its number"
    );
    assert_eq!(db.run_number(&first).await.unwrap(), Some(1));

    let missing = db
        .allocate_run_number(&RunId("num-missing".into()), "acme", "app")
        .await;
    assert!(missing.is_err(), "no Run, no number: {missing:?}");

    assert_eq!(
        db.allocate_run_number(&second, "acme", "app")
            .await
            .unwrap(),
        2,
        "neither the repeat nor the missing Run moved the counter"
    );
}

contract_test!(run_number_once, run_number_is_allocated_once_per_run);
