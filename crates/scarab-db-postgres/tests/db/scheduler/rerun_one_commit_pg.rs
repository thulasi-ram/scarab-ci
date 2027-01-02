//! The Postgres twin of `gates::rerun_one_commit_inmemory` (git-bug 05a9dc5,
//! 9e01721): a Rerun and a settle racing on two connections, in each order,
//! and a Rerun's commit beside a claim and a service birth with no deadlock.
//! A third connection holds the run row so the two writers queue on it in a
//! known order. Skipped when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::{blocked_count, migrated_db, wait_until_blocked};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{
    cancel_run_request, rearm, rerun_step, Attempt, AttemptFrontier, AttemptId, AttemptOutcome,
    DbError, EventPayload, RearmKind, RearmRequest, Rearmed, RerunError, RunGuard, RunId,
    RunStatus, StepId, StepLaunch, StepRun, StepStatus, Timestamp, SCHEDULER_LEASE,
};
use scarab_testkit::{FakeClock, PgCut};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::sync::Arc;

fn run_id() -> RunId {
    RunId("run-1".into())
}

fn id(s: &str) -> StepId {
    StepId(s.into())
}

/// A Run still `Running` with every Step terminal: `build` Succeeded,
/// `test` Failed. The next settle would end it `Failed`.
async fn about_to_settle(db: &PostgresDb) -> RunGuard {
    let run = run_id();
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_step_run(&run, &id("build"), None, &[], Timestamp(0))
        .await
        .unwrap();
    db.create_step_run(&run, &id("test"), None, &[id("build")], Timestamp(0))
        .await
        .unwrap();
    for (s, to) in [
        ("build", StepStatus::Succeeded),
        ("test", StepStatus::Failed),
    ] {
        db.record_step_transition(&run, &id(s), StepStatus::Pending, to)
            .await
            .unwrap();
    }
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    db.run_guard(&run).await.unwrap().unwrap()
}

/// Wait until `n` backends of this database wait on a lock.
async fn until_blocked(pool: &PgPool, n: i64) {
    for _ in 0..200 {
        if blocked_count(pool, "%").await >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("{n} backends did not block within 5 s");
}

/// A transaction on its own connection holding the run row.
async fn hold_run_row(pool: &PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM runs WHERE id = $1 FOR NO KEY UPDATE")
        .bind(&run_id().0)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

async fn status_of(db: &PostgresDb, step: &str) -> StepStatus {
    db.steps_of_run(&run_id())
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step == id(step))
        .unwrap()
        .status
}

/// (i) A settle that read the Run before a Rerun commits first; the Rerun,
/// which planned on the Run `Running`, finds it settled, plans again,
/// reopens it and re-arms `test`.
#[tokio::test]
async fn a_settle_that_commits_first_makes_the_rerun_plan_again() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    let read = about_to_settle(&db).await;
    let holder = hold_run_row(&tdb.pool).await;

    let d = db.clone();
    let settle = tokio::spawn(async move {
        d.commit_run_transition(None, &run_id(), &read, RunStatus::Failed, &[], &[])
            .await
    });
    until_blocked(&tdb.pool, 1).await;
    let d = db.clone();
    let rerun = tokio::spawn(async move {
        rerun_step(&*d, &FakeClock::new(1_000), &run_id(), &id("test"), None).await
    });
    until_blocked(&tdb.pool, 2).await;
    holder.rollback().await.unwrap();

    settle.await.unwrap().expect("the settle was queued first");
    rerun.await.unwrap().expect("the Rerun planned again");
    let now = db.run_guard(&run_id()).await.unwrap().unwrap();
    assert_eq!(
        now,
        RunGuard {
            status: RunStatus::Running,
            generation: 1,
            rearm_seq: 1,
        }
    );
    assert_eq!(status_of(&db, "test").await, StepStatus::Pending);
    tdb.cleanup().await;
}

/// (ii) A Rerun commits first; the settle that read the Run before it
/// loses on the intervention count, and the Run goes on.
#[tokio::test]
async fn a_rerun_that_commits_first_makes_the_settle_lose() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    let read = about_to_settle(&db).await;
    let holder = hold_run_row(&tdb.pool).await;

    let d = db.clone();
    let rerun = tokio::spawn(async move {
        rerun_step(&*d, &FakeClock::new(1_000), &run_id(), &id("test"), None).await
    });
    until_blocked(&tdb.pool, 1).await;
    let d = db.clone();
    let settle = tokio::spawn(async move {
        d.commit_run_transition(None, &run_id(), &read, RunStatus::Failed, &[], &[])
            .await
    });
    until_blocked(&tdb.pool, 2).await;
    holder.rollback().await.unwrap();

    rerun.await.unwrap().expect("the Rerun was queued first");
    assert!(matches!(settle.await.unwrap(), Err(DbError::Conflict)));
    assert_eq!(
        db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Running)
    );
    assert_eq!(status_of(&db, "test").await, StepStatus::Pending);
    tdb.cleanup().await;
}

/// A Rerun of `test` in a Run the caller read at intervention count `read`.
async fn rerun_test_at(db: &PostgresDb, read: u64) -> Result<Rearmed, RerunError> {
    let (run, step, counts) = (run_id(), id("test"), [read]);
    let request = RearmRequest {
        run: &run,
        step: &step,
        kind: RearmKind::Rerun,
        unchanged_since: Some(&counts),
        by: None,
        via: None,
        by_app: false,
    };
    rearm(db, &FakeClock::new(1_000), None, request).await
}

/// The Reruns in the Run's journal.
async fn reruns(db: &PostgresDb) -> usize {
    db.events(&run_id())
        .await
        .unwrap()
        .iter()
        .filter(|e| matches!(e.kind, EventPayload::RunRerunRequested { .. }))
        .count()
}

/// Two Reruns that name the same count, both planned before either commits:
/// one lands and the other, which plans again, is refused.
/// Kills: the count compared once before the replan loop, where both pass.
#[tokio::test]
async fn two_reruns_that_name_one_count_land_once() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    let read = about_to_settle(&db).await.rearm_seq;
    let holder = hold_run_row(&tdb.pool).await;
    let sent = [db.clone(), db.clone()]
        .map(|d| tokio::spawn(async move { rerun_test_at(&d, read).await }));
    until_blocked(&tdb.pool, 2).await;
    holder.rollback().await.unwrap();

    let mut landed = 0;
    for answer in sent {
        match answer.await.unwrap() {
            Ok(done) => {
                landed += 1;
                assert_eq!(done.rearm_seq, read + 1);
            }
            Err(e) => assert!(matches!(e, RerunError::ChangedSinceRead), "{e:?}"),
        }
    }
    assert_eq!(landed, 1);
    assert_eq!(reruns(&db).await, 1);
    tdb.cleanup().await;
}

/// The answer to a Rerun's COMMIT is lost: the caller sees an error, the
/// Rerun landed, and the same request sent again is refused.
/// Kills: a request sent again that plans a second Rerun on the Run as the
/// first one left it.
#[tokio::test]
async fn a_rerun_sent_again_after_its_commit_lost_its_answer_is_refused() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let read = about_to_settle(&db).await.rearm_seq;
    let cut = PgCut::before(&tdb.url()).await;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(cut.url())
        .await
        .expect("connect through the proxy");
    let through = PostgresDb::with_pool(pool.clone());
    cut.arm(1);

    let first = rerun_test_at(&through, read).await;
    assert!(matches!(first, Err(RerunError::Db(_))), "{first:?}");
    let lost = cut.lost().expect("the COMMIT's answer was lost");
    assert_eq!(reruns(&db).await, 1, "the Rerun landed: {lost}");

    let again = rerun_test_at(&db, read).await;
    assert!(
        matches!(again, Err(RerunError::ChangedSinceRead)),
        "{again:?}"
    );
    assert_eq!(reruns(&db).await, 1);
    pool.close().await;
    tdb.cleanup().await;
}

/// Admission's three writes of a Step, each decided before a Rerun and
/// reaching Postgres while the Rerun's transaction holds the Run's row and
/// the Steps' rows: each waits for it, reads the count it committed and
/// writes nothing, though its Step is still `Pending`.
/// Kills: a guard folded into the write's own UPDATE (`AND EXISTS (SELECT …
/// rearm_seq = …)`), which waits on the Step's row and then checks the count
/// against the snapshot from before the Rerun.
#[tokio::test]
async fn an_admission_write_that_waits_for_a_rerun_writes_nothing() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    let term = db
        .lease(SCHEDULER_LEASE, "leader", 60_000)
        .await
        .unwrap()
        .held_by(SCHEDULER_LEASE, "leader")
        .expect("the lease is free");
    let run = run_id();
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    for s in ["promoted", "skipped", "unchanged"] {
        db.create_step_run(&run, &id(s), None, &[], Timestamp(0))
            .await
            .unwrap();
        db.set_step_input(&run, &id(s), Some("sig")).await.unwrap();
    }
    let (read, _) = db.steps_with_rearm_seq(&run).await.unwrap();

    // The Rerun's transaction: the Run's row, the Steps' rows, the count.
    let mut rerun = hold_run_row(&tdb.pool).await;
    sqlx::query("SELECT step_id FROM step_runs WHERE run_id = $1 FOR NO KEY UPDATE")
        .bind(&run.0)
        .execute(&mut *rerun)
        .await
        .unwrap();
    let (d, t, r) = (db.clone(), term.clone(), run.clone());
    let promote = tokio::spawn(async move {
        d.promote_step(&t, &r, &id("promoted"), read, "sig-2", &[])
            .await
    });
    let (d, t, r) = (db.clone(), term.clone(), run.clone());
    let unchanged = tokio::spawn(async move {
        d.skip_unchanged_step(&t, &r, &id("unchanged"), read, "sig", &[])
            .await
    });
    let (d, r) = (db.clone(), run.clone());
    let skip = tokio::spawn(async move {
        d.commit_step_transition(
            &r,
            &id("skipped"),
            StepStatus::Pending,
            StepStatus::Skipped,
            AttemptFrontier::Any,
            Some(read),
            None,
            &[],
            &[],
        )
        .await
    });
    until_blocked(&tdb.pool, 3).await;
    sqlx::query("UPDATE runs SET rearm_seq = rearm_seq + 1 WHERE id = $1")
        .bind(&run.0)
        .execute(&mut *rerun)
        .await
        .unwrap();
    rerun.commit().await.unwrap();

    for (what, write) in [
        ("promote", promote),
        ("skip unchanged", unchanged),
        ("transition", skip),
    ] {
        let wrote = write.await.unwrap();
        assert!(matches!(wrote, Err(DbError::Conflict)), "{what}: {wrote:?}");
    }
    for s in db.steps_of_run(&run).await.unwrap() {
        assert_eq!(s.status, StepStatus::Pending, "{s:?}");
    }
    assert_eq!(
        db.step_input(&run, &id("promoted")).await.unwrap(),
        Some("sig".into())
    );
    tdb.cleanup().await;
}

fn launch(s: &StepRun) -> Result<StepLaunch, DbError> {
    Ok(StepLaunch {
        attempt: Attempt {
            id: AttemptId(format!("a{}", s.attempts.len() + 1)),
            started_at: Timestamp(1_000),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        },
        events: Vec::new(),
        outbox: Vec::new(),
    })
}

/// Lock order, with each wait constructed. A cancel's one commit queues on
/// the run row; a leader's claim of five of its Steps and a service birth
/// land meanwhile; then the cancel holds the run row and waits for `s1`,
/// which another transaction (a Step-first writer, as a Step transition
/// is) holds and which then takes the run row's foreign-key lock (KEY
/// SHARE), as a service birth or a Step insert does. The run row's lock
/// must let it through, or the two wait on each other. The cancel then
/// plans again over the claimed Steps and cancels every one.
/// Kills: an intervention that takes the run row FOR UPDATE (the deadlock
/// with any Step-first writer that inserts a row referencing the Run), and
/// a cancel that commits over Steps claimed after it read them.
#[tokio::test]
async fn an_intervention_a_claim_and_a_birth_never_deadlock() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    let term = db
        .lease(SCHEDULER_LEASE, "leader", 60_000)
        .await
        .unwrap()
        .held_by(SCHEDULER_LEASE, "leader")
        .expect("the lease is free");
    let run = run_id();
    let steps = ["s1", "s2", "s3", "s4", "s5", "s6"];
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    // Created in reverse id order, so the claim's row order is not the
    // commit's.
    for s in steps.iter().rev() {
        db.create_step_run(&run, &id(s), None, &[], Timestamp(0))
            .await
            .unwrap();
        db.record_step_transition(&run, &id(s), StepStatus::Pending, StepStatus::Ready)
            .await
            .unwrap();
    }
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();

    // A Step-first writer holds `s1`; the run row is held so the cancel
    // queues on it first.
    let mut step_first = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT step_id FROM step_runs WHERE run_id = $1 AND step_id = 's1' FOR UPDATE")
        .bind(&run.0)
        .execute(&mut *step_first)
        .await
        .unwrap();
    let holder = hold_run_row(&tdb.pool).await;
    let (d, r) = (db.clone(), run.clone());
    let cancel = tokio::spawn(async move {
        cancel_run_request(&*d, &FakeClock::new(1_000), &r, None, None).await
    });
    wait_until_blocked(&tdb.pool, "%rearm_seq FROM runs%").await;

    // Inside the cancel's window: the claim takes every Ready Step not
    // locked (s2..s6), and a service is born.
    let claimed = db
        .claim_ready_steps(&term, steps.len() as u32, &launch)
        .await
        .expect("the claim waits on nothing");
    let mut ids: Vec<String> = claimed.iter().map(|s| s.step.0.clone()).collect();
    ids.sort();
    assert_eq!(ids, ["s2", "s3", "s4", "s5", "s6"]);
    db.create_run_service(None, &run, 1, "db", Timestamp(0))
        .await
        .expect("a birth waits on nothing");

    // The cancel takes the run row and waits for `s1`; the Step-first
    // writer then takes the run row's foreign-key lock.
    holder.rollback().await.unwrap();
    wait_until_blocked(&tdb.pool, "%step_id = ANY%").await;
    sqlx::query("SELECT id FROM runs WHERE id = $1 FOR KEY SHARE")
        .bind(&run.0)
        .execute(&mut *step_first)
        .await
        .expect("a Step-first writer's foreign-key lock waits on no intervention");
    step_first.commit().await.unwrap();

    assert!(cancel.await.unwrap().expect("no deadlock"));
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Cancelled)
    );
    for s in db.steps_of_run(&run).await.unwrap() {
        assert_eq!(s.status, StepStatus::Cancelled, "{s:?}");
    }
    tdb.cleanup().await;
}
