//! `replace-waiting` acceptance (ADR-0092): a newer Run of the group replaces
//! older Runs of it that have not reached their commit point, and leaves the
//! rest alone. Each Run is `plan` → `approve` (a `manual` gate) → `apply`,
//! with `approve` and `apply` its commit point. Against real Postgres with a
//! fake executor, skipping when `SCARAB_TEST_DATABASE_URL` is unset; the race
//! with an approval runs on the in-memory store, whose hook runs code between
//! a read and the commit planned from it.

use std::sync::Arc;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    release_gate, rerun_step, ConcurrencyPolicy, Db, EventKind, EventPayload, ReplacedWhile, RunId,
    RunStatus, RunSummary, Scheduler, StepId, StepSpec, Timestamp, EVENT_VERSION,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};

const GROUP: &str = "acme/app:deploy-prod";

fn spec() -> StepSpec {
    StepSpec {
        image: "busybox:latest".into(),
        command: vec!["true".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}

fn id(s: &str) -> StepId {
    StepId(s.into())
}

/// A `plan` → `approve` → `apply` Run in [`GROUP`] under `policy`, created
/// at `created`; its commit point is stored as Run creation stores it for
/// `replace-waiting`.
async fn seed(db: &dyn Db, run: &str, created: i64, policy: ConcurrencyPolicy) -> RunId {
    let run = RunId(run.into());
    let at = Timestamp(created);
    db.create_run(&run, 1, 1, at).await.unwrap();
    db.set_run_concurrency(&run, GROUP, policy).await.unwrap();
    if policy == ConcurrencyPolicy::ReplaceWaiting {
        db.set_run_commit_points(&run, &[id("approve"), id("apply")], Some(at))
            .await
            .unwrap();
    }
    db.create_step_run(&run, &id("plan"), Some(&spec()), &[], at)
        .await
        .unwrap();
    db.create_step_run(&run, &id("approve"), None, &[id("plan")], at)
        .await
        .unwrap();
    db.set_step_gate(&run, &id("approve"), "manual", None)
        .await
        .unwrap();
    db.create_step_run(&run, &id("apply"), Some(&spec()), &[id("approve")], at)
        .await
        .unwrap();
    run
}

async fn tick_until(
    db: &dyn Db,
    clock: &FakeClock,
    exec: &FakeExecutor,
    run: &RunId,
    want: RunStatus,
) {
    let sched = Scheduler::new(db, clock, exec, "sched");
    for _ in 0..10 {
        if db.run_status(run).await.unwrap() == Some(want) {
            return;
        }
        sched.tick(run).await.unwrap();
    }
    assert_eq!(db.run_status(run).await.unwrap(), Some(want), "{}", run.0);
}

async fn summary(db: &dyn Db, run: &RunId) -> RunSummary {
    db.list_runs(50)
        .await
        .unwrap()
        .into_iter()
        .find(|s| &s.run == run)
        .expect("listed")
}

/// A at its gate, then C: A is cancelled, replaced by C while waiting for
/// approval, and C takes the slot and waits at its own gate.
#[tokio::test]
async fn a_newer_run_replaces_a_run_waiting_for_approval() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded); // A's plan
    exec.script_outcome(ExecState::Succeeded); // C's plan

    let a = seed(&db, "run-a", 1, ConcurrencyPolicy::ReplaceWaiting).await;
    tick_until(&db, &clock, &exec, &a, RunStatus::Suspended).await;
    let c = seed(&db, "run-c", 3, ConcurrencyPolicy::ReplaceWaiting).await;
    tick_until(&db, &clock, &exec, &c, RunStatus::Suspended).await;

    let a_row = summary(&db, &a).await;
    assert_eq!(a_row.status, RunStatus::Cancelled);
    assert_eq!(a_row.replaced_by, Some(c.clone()));
    assert_eq!(a_row.replaced_while, Some(ReplacedWhile::AwaitingApproval));
    tdb.cleanup().await;
}

/// A was approved (past its commit point), B queued behind it, then C: B is
/// replaced while queued, A is not touched, and C waits for A.
#[tokio::test]
async fn a_queued_run_is_replaced_and_an_approved_run_is_not() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded); // A's plan

    let a = seed(&db, "run-a", 1, ConcurrencyPolicy::ReplaceWaiting).await;
    tick_until(&db, &clock, &exec, &a, RunStatus::Suspended).await;
    release_gate(&db, &clock, &a, &id("approve"), None)
        .await
        .unwrap();
    let b = seed(&db, "run-b", 2, ConcurrencyPolicy::ReplaceWaiting).await;
    tick_until(&db, &clock, &exec, &b, RunStatus::Pending).await;
    let c = seed(&db, "run-c", 3, ConcurrencyPolicy::ReplaceWaiting).await;
    let sched = Scheduler::new(&db, &clock, &exec, "sched");
    sched.tick(&c).await.unwrap();

    let b_row = summary(&db, &b).await;
    assert_eq!(b_row.status, RunStatus::Cancelled);
    assert_eq!(b_row.replaced_by, Some(c.clone()));
    assert_eq!(b_row.replaced_while, Some(ReplacedWhile::Queued));
    assert_ne!(
        db.run_status(&a).await.unwrap(),
        Some(RunStatus::Cancelled),
        "an approved Run is past its commit point"
    );
    assert_eq!(db.run_status(&c).await.unwrap(), Some(RunStatus::Pending));
    tdb.cleanup().await;
}

/// An older Run whose own policy is `queue` is never replaced, whatever the
/// newer Run asks for.
#[tokio::test]
async fn an_older_run_that_did_not_opt_in_is_never_replaced() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded); // A's plan

    let a = seed(&db, "run-a", 1, ConcurrencyPolicy::Queue).await;
    tick_until(&db, &clock, &exec, &a, RunStatus::Suspended).await;
    let c = seed(&db, "run-c", 3, ConcurrencyPolicy::ReplaceWaiting).await;
    let sched = Scheduler::new(&db, &clock, &exec, "sched");
    sched.tick(&c).await.unwrap();

    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Suspended));
    assert_eq!(db.run_status(&c).await.unwrap(), Some(RunStatus::Pending));
    tdb.cleanup().await;
}

/// The approval commits between the replace's read of A and its cancel: the
/// cancel misses, the next plan finds A past its commit point, and A is not
/// cancelled, carries no replaced mark, and deploys.
#[tokio::test]
async fn an_approval_that_commits_first_wins() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded); // A's plan
    exec.script_outcome(ExecState::Succeeded); // A's apply

    let a = seed(&*db, "run-a", 1, ConcurrencyPolicy::ReplaceWaiting).await;
    tick_until(&*db, &clock, &exec, &a, RunStatus::Suspended).await;
    let c = seed(&*db, "run-c", 3, ConcurrencyPolicy::ReplaceWaiting).await;

    let (d, k, r) = (db.clone(), clock.clone(), a.clone());
    db.interleave_before_next(
        "commit_intervention",
        Box::new(move || {
            Box::pin(async move {
                release_gate(&*d, &*k, &r, &id("approve"), None)
                    .await
                    .unwrap();
            })
        }),
    );
    let sched = Scheduler::new(&*db, &*clock, &exec, "sched");
    sched.tick(&c).await.unwrap();
    assert!(
        !db.interleave_armed(),
        "the approval ran inside the replace"
    );

    let a_row = summary(&*db, &a).await;
    assert_ne!(a_row.status, RunStatus::Cancelled);
    assert_eq!(a_row.replaced_by, None);
    assert_eq!(db.run_status(&c).await.unwrap(), Some(RunStatus::Pending));
    tick_until(&*db, &clock, &exec, &a, RunStatus::Succeeded).await;
}

/// A's approvals are met while an Environment's wait timer still holds its
/// gate: A is approved, so past its commit point, and C waits for it.
#[tokio::test]
async fn an_approval_met_under_a_wait_timer_protects_the_run() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded); // A's plan

    let a = seed(&db, "run-a", 1, ConcurrencyPolicy::ReplaceWaiting).await;
    tick_until(&db, &clock, &exec, &a, RunStatus::Suspended).await;
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: a.clone(),
        kind: EventPayload::EnvironmentApprovalMet {
            step: id("approve"),
            approvers: vec!["amy".into()],
            required: None,
            release_at: 1_000_000,
        },
        at: Timestamp(2_000),
    })
    .await
    .unwrap();
    let c = seed(&db, "run-c", 3, ConcurrencyPolicy::ReplaceWaiting).await;
    let sched = Scheduler::new(&db, &clock, &exec, "sched");
    sched.tick(&c).await.unwrap();

    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Suspended));
    assert_eq!(summary(&db, &a).await.replaced_by, None);
    assert_eq!(db.run_status(&c).await.unwrap(), Some(RunStatus::Pending));
    tdb.cleanup().await;
}

/// H was approved (it holds the group), A queued behind it and C replaced A.
/// A person reruns A: it queues for the group again (it never started), and
/// C, still queued behind H, does not cancel it again.
#[tokio::test]
async fn a_rerun_of_a_replaced_run_is_not_replaced_again() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded); // H's plan

    let h = seed(&db, "run-h", 1, ConcurrencyPolicy::ReplaceWaiting).await;
    tick_until(&db, &clock, &exec, &h, RunStatus::Suspended).await;
    release_gate(&db, &clock, &h, &id("approve"), None)
        .await
        .unwrap();
    let a = seed(&db, "run-a", 2, ConcurrencyPolicy::ReplaceWaiting).await;
    let c = seed(&db, "run-c", 3, ConcurrencyPolicy::ReplaceWaiting).await;
    let sched = Scheduler::new(&db, &clock, &exec, "sched");
    sched.tick(&c).await.unwrap();
    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Cancelled));

    rerun_step(&db, &clock, &a, &id("plan"), Some("amy".into()))
        .await
        .unwrap();
    sched.tick(&c).await.unwrap();
    assert_eq!(
        db.run_status(&a).await.unwrap(),
        Some(RunStatus::Pending),
        "a Run a person reran is theirs, and, never started, it queues for the group"
    );
    assert_eq!(db.run_status(&c).await.unwrap(), Some(RunStatus::Pending));
    tdb.cleanup().await;
}

/// Newer means arrived later: a delivery handled slowly creates its Run
/// after one that arrived after it, and still counts as the older.
#[tokio::test]
async fn the_run_that_arrived_later_is_the_newer() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    // `slow` arrived first (t=1) and was created last (t=3); `quick`
    // arrived at t=2 and was created at t=2.
    let quick = seed(&db, "run-quick", 2, ConcurrencyPolicy::ReplaceWaiting).await;
    let slow = seed(&db, "run-slow", 3, ConcurrencyPolicy::ReplaceWaiting).await;
    db.set_run_commit_points(&slow, &[id("approve"), id("apply")], Some(Timestamp(1)))
        .await
        .unwrap();

    assert_eq!(db.replaceable_by(&quick).await.unwrap(), vec![slow.clone()]);
    assert!(db.replaceable_by(&slow).await.unwrap().is_empty());
    tdb.cleanup().await;
}

/// A Run that is not a deploy Run never replaces one that is: a pull
/// request's CI pipeline naming the deploy group replaces nothing of it.
#[tokio::test]
async fn a_ci_run_never_replaces_a_deploy_run() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let deploy = seed(&db, "run-deploy", 1, ConcurrencyPolicy::ReplaceWaiting).await;
    db.mark_deploy_run(&deploy, &[id("apply")]).await.unwrap();
    let ci = seed(&db, "run-ci", 2, ConcurrencyPolicy::ReplaceWaiting).await;

    assert!(db.replaceable_by(&ci).await.unwrap().is_empty());
    tdb.cleanup().await;
}
