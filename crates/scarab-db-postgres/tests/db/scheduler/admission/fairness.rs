//! Fairness / backpressure / priority acceptance (ADR-0011) against *real*
//! Postgres: a busy project can't exceed its cap, a global cap holds, and
//! higher-priority work admits first. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{RunGuard, RunId, RunStatus, Scheduler, Timestamp};
use scarab_testkit::{FakeClock, FakeExecutor};

/// Seed a run (no steps needed — we only exercise admission) in `project` with
/// `priority`, created at `created`.
async fn seed_run(db: &PostgresDb, id: &str, project: &str, priority: i32, created: i64) -> RunId {
    let run = RunId(id.into());
    db.create_run(&run, 1, 1, Timestamp(created)).await.unwrap();
    db.set_run_scheduling(&run, project, priority)
        .await
        .unwrap();
    run
}

/// Admit every active run once, in the store's (priority) order — one admission
/// pass, as the converged driver does.
async fn admit_pass(sched: &Scheduler<'_>, db: &PostgresDb) {
    for run in db.active_runs().await.unwrap() {
        sched.admit(&run).await.unwrap();
    }
}

async fn status(db: &PostgresDb, id: &str) -> RunStatus {
    db.run_status(&RunId(id.into())).await.unwrap().unwrap()
}

/// A project's in-flight runs cannot exceed its cap; the rest wait Pending.
#[tokio::test]
async fn per_project_cap_holds() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    for (i, id) in ["a", "b", "c"].iter().enumerate() {
        seed_run(&db, id, "proj", 0, i as i64 + 1).await;
    }

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1").with_project_run_cap(2);
    admit_pass(&sched, &db).await;

    // Two admitted, the third held back by the project cap.
    assert_eq!(status(&db, "a").await, RunStatus::Running);
    assert_eq!(status(&db, "b").await, RunStatus::Running);
    assert_eq!(
        status(&db, "c").await,
        RunStatus::Pending,
        "third exceeds the project cap"
    );
    assert_eq!(db.count_in_flight_runs(Some("proj")).await.unwrap(), 2);

    tdb.cleanup().await;
}

/// No cap unless one is configured (SCARAB_PROJECT_RUN_CAP): every run of a
/// busy project admits.
#[tokio::test]
async fn no_project_cap_by_default() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for (i, id) in ["a", "b", "c"].iter().enumerate() {
        seed_run(&db, id, "proj", 0, i as i64 + 1).await;
    }
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1");
    admit_pass(&sched, &db).await;
    for id in ["a", "b", "c"] {
        assert_eq!(
            status(&db, id).await,
            RunStatus::Running,
            "{id} admits with no cap"
        );
    }
    tdb.cleanup().await;
}

/// A run waiting on a gate (Suspended) holds no Pods and does not count toward
/// the project cap: runs waiting for approval must not stop the project's
/// other runs.
#[tokio::test]
async fn a_suspended_run_does_not_count_toward_the_project_cap() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    seed_run(&db, "waiting", "proj", 0, 1).await;
    seed_run(&db, "next", "proj", 0, 2).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1").with_project_run_cap(1);
    admit_pass(&sched, &db).await;
    assert_eq!(status(&db, "waiting").await, RunStatus::Running);
    assert_eq!(
        status(&db, "next").await,
        RunStatus::Pending,
        "the cap of 1 holds"
    );
    // The running run now waits on a gate.
    db.commit_run_transition(
        None,
        &RunId("waiting".into()),
        &RunGuard {
            status: RunStatus::Running,
            generation: 0,
            rearm_seq: 0,
        },
        RunStatus::Suspended,
        &[],
        &[],
    )
    .await
    .unwrap();
    // Admit only `next`: admitting the Suspended run here would reopen it,
    // because this test gives it no real gate to wait on.
    sched.admit(&RunId("next".into())).await.unwrap();
    assert_eq!(
        status(&db, "next").await,
        RunStatus::Running,
        "a Suspended run must not hold the project's slot"
    );
    tdb.cleanup().await;
}

/// The global in-flight cap holds across projects.
#[tokio::test]
async fn global_cap_holds() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    seed_run(&db, "a", "p1", 0, 1).await;
    seed_run(&db, "b", "p2", 0, 2).await;
    seed_run(&db, "c", "p3", 0, 3).await;

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1").with_global_run_cap(2);
    admit_pass(&sched, &db).await;

    assert_eq!(
        db.count_in_flight_runs(None).await.unwrap(),
        2,
        "global cap holds"
    );
    // The two oldest admit; the newest waits.
    assert_eq!(status(&db, "c").await, RunStatus::Pending);

    tdb.cleanup().await;
}

/// With one slot free, the higher-priority run admits first even though it was
/// created later.
#[tokio::test]
async fn higher_priority_admits_first() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    seed_run(&db, "low", "proj", 0, 1).await; // older, low priority
    seed_run(&db, "high", "proj", 5, 2).await; // newer, high priority

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1").with_project_run_cap(1);
    admit_pass(&sched, &db).await;

    assert_eq!(
        status(&db, "high").await,
        RunStatus::Running,
        "priority wins the single slot"
    );
    assert_eq!(status(&db, "low").await, RunStatus::Pending);

    tdb.cleanup().await;
}

/// A run from `begin_run_creation` stays out of the scheduler's work list
/// until `finish_run_creation`: a tick must never admit a run whose params,
/// steps or `when:` skips are still being written.
#[tokio::test]
async fn a_run_being_created_is_not_active_until_finished() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let run = RunId("creating".into());
    db.begin_run_creation(&run, 1, 1, Timestamp(1))
        .await
        .unwrap();
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Pending));
    assert!(db.active_runs().await.unwrap().is_empty());

    db.finish_run_creation(&run).await.unwrap();
    assert_eq!(db.active_runs().await.unwrap(), vec![run]);

    tdb.cleanup().await;
}

/// The project cap counts a Project's Runs under any spelling of its name,
/// so Runs recorded as `acme/Web-API` and `acme/web-api` (before and after a
/// rename that changed only case) share one cap (pre-release review 0.14.0
/// A2). The owner is compared as written.
#[tokio::test]
async fn the_project_cap_counts_every_spelling_of_the_project() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    seed_run(&db, "a", "acme/Web-API", 0, 1).await;
    seed_run(&db, "b", "acme/web-api", 0, 2).await;
    seed_run(&db, "c", "ACME/web-api", 0, 3).await;

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1").with_project_run_cap(1);
    admit_pass(&sched, &db).await;

    assert_eq!(status(&db, "a").await, RunStatus::Running);
    assert_eq!(
        status(&db, "b").await,
        RunStatus::Pending,
        "another spelling of a's Project is held by its cap"
    );
    assert_eq!(status(&db, "c").await, RunStatus::Running, "another owner");
    assert_eq!(db.count_running_runs("acme/WEB-API").await.unwrap(), 1);
    assert_eq!(
        db.count_in_flight_runs(Some("acme/WEB-API")).await.unwrap(),
        1
    );
    tdb.cleanup().await;
}
