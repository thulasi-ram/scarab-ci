//! Concurrency groups + cancellation acceptance (ADR-0011, 0020) against *real*
//! Postgres with a *fake* executor: a `queue` group serializes two runs; a
//! `cancel-in-progress` group cancels the older when a newer arrives; and a
//! cancel request drives a run to a durable terminal state. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    cancel_run_request, rerun_step, ConcurrencyPolicy, RunId, RunStatus, Scheduler, StepId,
    StepSpec, StepStatus, Timestamp,
};
use scarab_testkit::{FakeClock, FakeExecutor};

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

/// Create a single-step run `id` in concurrency group `group` with `policy`.
async fn seed_run(db: &PostgresDb, id: &str, group: &str, policy: ConcurrencyPolicy) -> RunId {
    let run = RunId(id.into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.set_run_concurrency(&run, group, policy).await.unwrap();
    db.create_step_run(
        &run,
        &StepId("build".into()),
        Some(&spec()),
        &[],
        Timestamp(0),
    )
    .await
    .unwrap();
    run
}

/// Two runs sharing a `queue` group serialize: the second waits (Pending) while
/// the first holds the slot, and only starts once the first has settled.
#[tokio::test]
async fn queue_group_serializes_runs() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let a = seed_run(&db, "run-a", "deploy", ConcurrencyPolicy::Queue).await;
    let b = seed_run(&db, "run-b", "deploy", ConcurrencyPolicy::Queue).await;

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1");

    // A takes the slot and starts; B finds the slot held and stays Pending.
    sched.admit(&a).await.unwrap();
    sched.admit(&b).await.unwrap();
    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Running));
    assert_eq!(
        db.run_status(&b).await.unwrap(),
        Some(RunStatus::Pending),
        "B queued behind A"
    );

    // Complete A: its step succeeds, the run settles and releases the slot.
    exec.script_outcome(ExecState::Succeeded);
    sched.reconcile().await.unwrap();
    sched.advance(&a).await.unwrap();
    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Succeeded));

    // Now B can take the freed slot and start.
    sched.admit(&b).await.unwrap();
    assert_eq!(
        db.run_status(&b).await.unwrap(),
        Some(RunStatus::Running),
        "B starts after A frees the slot"
    );

    tdb.cleanup().await;
}

/// A `cancel-in-progress` group cancels the older holder when a newer run wants
/// the slot; the newer run then proceeds.
#[tokio::test]
async fn cancel_in_progress_group_cancels_the_older() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let a = seed_run(&db, "run-a", "deploy", ConcurrencyPolicy::CancelInProgress).await;
    let b = seed_run(&db, "run-b", "deploy", ConcurrencyPolicy::CancelInProgress).await;

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1");

    sched.admit(&a).await.unwrap();
    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Running));

    // B arrives: the older holder A is cancelled, freeing the slot.
    sched.admit(&b).await.unwrap();
    assert_eq!(
        db.run_status(&a).await.unwrap(),
        Some(RunStatus::Cancelled),
        "older A cancelled"
    );

    // B then takes the slot.
    sched.admit(&b).await.unwrap();
    assert_eq!(
        db.run_status(&b).await.unwrap(),
        Some(RunStatus::Running),
        "newer B proceeds"
    );

    tdb.cleanup().await;
}

/// A holder that does not hold `cancel-in-progress` itself is never
/// cancelled by a Run that does: a governed or deploy Run, or one of fork
/// code, stores it as `queue`, and another Pipeline naming the same group
/// must not cut it off. B waits instead.
#[tokio::test]
async fn cancel_in_progress_never_cancels_a_holder_that_queues() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let a = seed_run(&db, "run-a", "deploy", ConcurrencyPolicy::Queue).await;
    let b = seed_run(&db, "run-b", "deploy", ConcurrencyPolicy::CancelInProgress).await;

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1");

    sched.admit(&a).await.unwrap();
    sched.admit(&b).await.unwrap();
    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Running));
    assert_eq!(db.run_status(&b).await.unwrap(), Some(RunStatus::Pending));

    tdb.cleanup().await;
}

/// B, the older Run, was cancelled before it started; C took the slot. A
/// person reruns B: it queues for the slot (it never started) and cancels
/// nothing, though both hold `cancel-in-progress`.
#[tokio::test]
async fn a_rerun_of_a_run_that_never_started_queues_and_cancels_nothing() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let b = seed_run(&db, "run-b", "deploy", ConcurrencyPolicy::CancelInProgress).await;
    let c = seed_run(&db, "run-c", "deploy", ConcurrencyPolicy::CancelInProgress).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1");

    assert!(
        cancel_run_request(&db, &clock, &b, Some("amy".into()), None)
            .await
            .unwrap()
    );
    sched.admit(&c).await.unwrap();
    assert_eq!(db.run_status(&c).await.unwrap(), Some(RunStatus::Running));

    rerun_step(&db, &clock, &b, &StepId("build".into()), Some("amy".into()))
        .await
        .unwrap();
    assert_eq!(db.run_status(&b).await.unwrap(), Some(RunStatus::Pending));
    sched.admit(&b).await.unwrap();
    assert_eq!(db.run_status(&c).await.unwrap(), Some(RunStatus::Running));
    assert_eq!(db.run_status(&b).await.unwrap(), Some(RunStatus::Pending));

    tdb.cleanup().await;
}

/// A `cancel-in-progress` auto-cancel only ASKS the holder's unit to stop
/// (best-effort, inline). It also leaves the cancel's teardown intent for
/// that unit's attempt — the same `cancel_attempt` an operator cancel
/// writes, never a supersession's (CONTEXT.md keeps Cancelled and Superseded
/// apart; review fit-F3) — which re-cancels until the backend says the unit
/// is GONE, so a Pod still in its termination grace is neither forgotten nor,
/// for a deploy Step, released from its DeploymentTarget's hold early
/// (git-bug f22056d).
#[tokio::test]
async fn an_auto_cancel_tears_the_holder_down_until_it_is_gone() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let a = seed_run(&db, "run-a", "deploy", ConcurrencyPolicy::CancelInProgress).await;
    let b = seed_run(&db, "run-b", "deploy", ConcurrencyPolicy::CancelInProgress).await;
    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1").with_outbox_visibility_ms(0);

    // A starts and its Pod launches.
    sched.admit(&a).await.unwrap();
    sched.reconcile().await.unwrap();
    let build = &db.steps_of_run(&a).await.unwrap()[0];
    let a1 = build
        .attempts
        .last()
        .expect("A's build launched")
        .id
        .clone();
    assert!(db
        .attempt_handle(&a, &build.step, &a1)
        .await
        .unwrap()
        .is_some());

    // B arrives and auto-cancels A; A's Pod lingers through one check.
    exec.linger_after_cancel(1);
    sched.admit(&b).await.unwrap();
    assert_eq!(db.run_status(&a).await.unwrap(), Some(RunStatus::Cancelled));
    assert_eq!(exec.cancelled_handles().len(), 1, "the inline cancel");
    let teardowns: Vec<String> = db
        .pending_outbox_kinds(&a)
        .await
        .unwrap()
        .into_iter()
        .filter(|k| k == scarab_engine::CANCEL_ATTEMPT || k == scarab_engine::SUPERSEDE_TEARDOWN)
        .collect();
    assert_eq!(
        teardowns,
        vec![scarab_engine::CANCEL_ATTEMPT.to_string()],
        "the cancel's own teardown intent for the unit, and no supersession"
    );

    sched.reconcile_cancellations().await.unwrap();
    assert_eq!(
        exec.cancelled_handles().len(),
        2,
        "the teardown intent re-cancels; the Pod is still terminating"
    );
    sched.reconcile_cancellations().await.unwrap();
    assert_eq!(exec.cancelled_handles().len(), 3, "gone now: retired");
    sched.reconcile_cancellations().await.unwrap();
    assert_eq!(
        exec.cancelled_handles().len(),
        3,
        "a retired intent is never redelivered"
    );

    tdb.cleanup().await;
}

/// A cancel request drives the run and its in-flight step to a durable terminal
/// state — no half-cancelled limbo.
#[tokio::test]
async fn cancel_run_reaches_terminal() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let run = RunId("run-x".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.create_step_run(
        &run,
        &StepId("build".into()),
        Some(&spec()),
        &[],
        Timestamp(0),
    )
    .await
    .unwrap();

    let clock = FakeClock::new(1_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(&db, &clock, &exec, "sched-1");

    // Start it (step goes Running, no scripted outcome → stays in flight).
    sched.admit(&run).await.unwrap();
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Running));

    // Cancel: the run and its in-flight step both reach a terminal Cancelled.
    sched.cancel_run(&run).await.unwrap();
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Cancelled)
    );
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(steps[0].status, StepStatus::Cancelled);
    assert!(db.run_status(&run).await.unwrap().unwrap().is_terminal());

    tdb.cleanup().await;
}
