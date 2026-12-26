//! When a Run's shared services are torn down, against the in-memory store
//! and the `FakeExecutor`: the address a Step reaches a service at outlives
//! the Run while a Step that uses it may still run (git-bug 4f40f09), and a
//! launch that lands after the Run ended does not leave its unit running
//! (git-bug 7f46a1a).
//!
//! The Run: `build` → `test`; `test` uses the shared service `db`.

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    cancel_run_request, rerun_step, Clock, Db, EventKind, EventPayload, Executor, RunId, RunStatus,
    Scheduler, StepId, StepRun, StepSpec, StepStatus, Timestamp, CANCEL_SERVICES, EVENT_VERSION,
    MAX_DELIVERY_ATTEMPTS, SERVICE_HOLD_LIMIT_MS, UNRECORDED_HANDLE_WAIT_MS,
};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};
use serde_json::json;
use std::sync::Arc;

fn id(s: &str) -> StepId {
    StepId(s.into())
}

fn run_id() -> RunId {
    RunId("run-1".into())
}

fn spec_using(uses: &[&str]) -> StepSpec {
    serde_json::from_value(json!({
        "image": "busybox", "command": ["true"], "env": [], "uses": uses
    }))
    .unwrap()
}

struct World {
    db: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    exec: Arc<FakeExecutor>,
}

impl World {
    fn new() -> Self {
        Self {
            db: Arc::new(InMemoryDb::new()),
            clock: Arc::new(FakeClock::new(1_000)),
            exec: Arc::new(FakeExecutor::new()),
        }
    }

    fn sched(&self) -> Scheduler<'_> {
        Scheduler::new(
            &*self.db as &dyn Db,
            &*self.clock as &dyn Clock,
            &*self.exec as &dyn Executor,
            "drv",
        )
        .with_outbox_visibility_ms(0)
    }

    /// The Run created with its IR, started in the journal and Running;
    /// nothing launched yet.
    async fn create(&self) {
        let run = run_id();
        self.db.create_run(&run, 2, 1, Timestamp(0)).await.unwrap();
        self.db
            .store_run_ir(
                &run,
                &json!({
                    "ir_version": 2,
                    "services": [{ "name": "db", "image": "postgres:16" }],
                    "steps": [
                        { "id": "build", "image": "busybox" },
                        { "id": "test", "image": "busybox", "needs": ["build"], "uses": ["db"] }
                    ],
                }),
            )
            .await
            .unwrap();
        self.db
            .create_step_run(
                &run,
                &id("build"),
                Some(&spec_using(&[])),
                &[],
                Timestamp(0),
            )
            .await
            .unwrap();
        self.db
            .create_step_run(
                &run,
                &id("test"),
                Some(&spec_using(&["db"])),
                &[id("build")],
                Timestamp(0),
            )
            .await
            .unwrap();
        self.db
            .append_event(&EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind: EventPayload::RunTransitioned {
                    from: RunStatus::Pending,
                    to: RunStatus::Running,
                },
                at: Timestamp(0),
            })
            .await
            .unwrap();
        self.db.seed_run(&run, RunStatus::Running);
    }

    /// The shared services launched and not torn down since.
    fn live_services(&self) -> Vec<String> {
        let gone = self.exec.torn_down_services();
        self.exec
            .launched_services()
            .into_iter()
            .filter(|h| !gone.contains(h))
            .collect()
    }

    async fn step(&self, step: &str) -> StepRun {
        self.db
            .steps_of_run(&run_id())
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step.0 == step)
            .unwrap()
    }

    /// Tick the Run until `done` holds, at most 20 times.
    async fn tick_until<F, Fut>(&self, done: F)
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        for _ in 0..20 {
            if done().await {
                return;
            }
            self.sched().tick(&run_id()).await.unwrap();
        }
        assert!(done().await, "never reached");
    }

    /// The services teardown intents still pending.
    async fn pending_teardowns(&self) -> usize {
        self.db
            .claim_outbox("peek", Some(CANCEL_SERVICES), 100, 0)
            .await
            .unwrap()
            .len()
    }
}

/// A Run cancelled while a Step that uses `db` may still run (a cancelled
/// step Pod in its termination grace) has `db` stopped at once but keeps
/// the address the Step reaches it at: the teardown stays pending, and a
/// later pass removes the address once that Step is gone.
/// Kills: a teardown retired on its first pass. In the k8s executor that
/// deleted the Service while the Step, with its ClusterIP in its hosts
/// file, could still connect to whatever Service got that address next
/// (git-bug 4f40f09); with the address kept and the teardown retired, the
/// Service would never be removed.
#[tokio::test]
async fn a_cancelled_runs_service_address_outlives_its_running_steps() {
    let w = World::new();
    w.create().await;
    w.sched().reconcile_services(&run_id()).await.unwrap();
    let take1 = FakeExecutor::service_handle("run-1", 1, "db").0;
    assert_eq!(w.exec.launched_services(), std::slice::from_ref(&take1));

    w.exec.hold_service_consumer("run-1", "db");
    assert!(cancel_run_request(&*w.db, &*w.clock, &run_id(), None, None)
        .await
        .unwrap());
    w.sched().reconcile_cancellations().await.unwrap();
    assert!(w.live_services().is_empty(), "the service is stopped");
    assert_eq!(
        w.exec.service_dns_owner("run-1", "db"),
        Some(1),
        "its address is kept while the Step may still reach it"
    );
    assert_eq!(w.pending_teardowns().await, 1, "the teardown is retried");

    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.exec.service_dns_owner("run-1", "db"), Some(1));

    w.exec.release_service_consumer("run-1", "db");
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(
        w.exec.service_dns_owner("run-1", "db"),
        None,
        "removed once no Step can reach it"
    );
    assert_eq!(w.pending_teardowns().await, 0, "the teardown is done");
}

/// The Run is cancelled, and the cancel's services teardown drained,
/// between the launch of `db`'s unit and the write of its handle: the
/// teardown found no handle on the row. It tears the unit down by the
/// handle the backend derives for it, the handle write records the handle
/// and owes the unit's own teardown, and no later pass brings it back.
/// Kills: a handle written onto the `TornDown` row after the teardown had
/// passed it, which left the service Pod running with nothing to delete
/// it but the sweep or the namespace (git-bug 7f46a1a).
#[tokio::test]
async fn a_launch_that_lands_after_the_run_ended_leaves_no_unit() {
    let w = World::new();
    w.create().await;
    let (d, c, e) = (w.db.clone(), w.clock.clone(), w.exec.clone());
    w.db.interleave_before_next(
        "record_service_handle",
        Box::new(move || {
            Box::pin(async move {
                assert!(cancel_run_request(&*d, &*c, &run_id(), None, None)
                    .await
                    .unwrap());
                Scheduler::new(&*d, &*c, &*e, "drv")
                    .with_outbox_visibility_ms(0)
                    .reconcile_cancellations()
                    .await
                    .unwrap();
            })
        }),
    );
    w.sched().reconcile_services(&run_id()).await.unwrap();
    assert!(!w.db.interleave_armed(), "the cancel ran inside the launch");
    let take1 = FakeExecutor::service_handle("run-1", 1, "db").0;
    assert_eq!(w.exec.launched_services(), std::slice::from_ref(&take1));
    assert!(w.live_services().is_empty(), "{:?}", w.live_services());
    let rows = w.db.run_services(&run_id()).await.unwrap();
    assert_eq!(rows[0].handle.as_deref(), Some(take1.as_str()), "{rows:?}");

    // Nothing later launches it again.
    w.sched().tick_all().await.unwrap();
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.exec.launched_services().len(), 1);
    assert!(w.live_services().is_empty());
    assert_eq!(w.pending_teardowns().await, 0);
    assert_eq!(
        w.db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Cancelled)
    );
}

/// The Run is cancelled, and its services teardown drained, after the
/// service pass read the Run as running but before it created `db`'s row:
/// the row is born `Starting` on an ended Run, which the drain never saw.
/// The handle write owes the unit's teardown, and when the pass's own try
/// fails the drain tears the unit down.
/// Kills: a unit launched for a row born after the Run ended, its handle
/// recorded as if the Run were live, and a first teardown try that failed
/// with nothing to retry it (git-bug 7f46a1a).
#[tokio::test]
async fn a_unit_launched_after_the_run_ended_is_torn_down_by_the_drain() {
    let w = World::new();
    w.create().await;
    let (d, c, e) = (w.db.clone(), w.clock.clone(), w.exec.clone());
    w.db.interleave_before_next(
        "create_run_service",
        Box::new(move || {
            Box::pin(async move {
                assert!(cancel_run_request(&*d, &*c, &run_id(), None, None)
                    .await
                    .unwrap());
                Scheduler::new(&*d, &*c, &*e, "drv")
                    .with_outbox_visibility_ms(0)
                    .reconcile_cancellations()
                    .await
                    .unwrap();
            })
        }),
    );
    w.exec.fail_service_teardowns(1);
    w.sched().reconcile_services(&run_id()).await.unwrap();
    assert!(!w.db.interleave_armed(), "the cancel ran inside the pass");
    let take1 = FakeExecutor::service_handle("run-1", 1, "db").0;
    assert_eq!(w.exec.launched_services(), std::slice::from_ref(&take1));
    assert_eq!(
        w.exec.torn_down_services(),
        std::slice::from_ref(&take1),
        "the failed try"
    );
    assert_eq!(
        w.pending_teardowns().await,
        1,
        "the unit's teardown is owed"
    );

    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.exec.torn_down_services(), [take1.clone(), take1]);
    assert_eq!(w.pending_teardowns().await, 0, "the unit is gone");
}

/// A server that crashed between launching `db`'s unit and writing its
/// handle left the row with no handle. When the Run then ends, its
/// teardown reaches the unit by the handle the backend derives from
/// `{run, take, name}`.
/// Kills: a teardown that acted only on recorded handles, which left that
/// unit to the step Pod sweep an hour later (git-bug 7f46a1a).
#[tokio::test]
async fn an_ended_runs_teardown_reaches_a_unit_whose_handle_was_never_recorded() {
    let w = World::new();
    w.create().await;
    w.db.create_run_service(None, &run_id(), 1, "db", Timestamp(0))
        .await
        .unwrap();
    // The launch the crash cut short: the unit exists, no handle recorded.
    let unit = w
        .exec
        .launch_service(&run_id(), 1, "db", &Default::default(), None)
        .await
        .unwrap();
    assert!(cancel_run_request(&*w.db, &*w.clock, &run_id(), None, None)
        .await
        .unwrap());
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.exec.torn_down_services(), [unit.0]);
    assert!(w.live_services().is_empty());
}

/// A Rerun of `test` while its first Attempt still runs (its Pod in its
/// termination grace, so `db`'s Take 1 address is held): each Attempt was
/// launched against its own Take's `db`, Take 1's address stays while the
/// superseded Attempt may run, and Take 2 has its own.
/// Kills: one address per Run, which the Rerun's launch took over in place
/// (git-bug 4f40f09): the superseded Attempt, still running, reached the
/// Rerun's fresh instance of `db`.
#[tokio::test]
async fn each_takes_steps_reach_their_own_takes_service() {
    let w = World::new();
    w.create().await;
    w.exec
        .mark_service_ready(&FakeExecutor::service_handle("run-1", 1, "db"));
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_until(|| async { w.step("test").await.status == StepStatus::Running })
        .await;
    let first = FakeExecutor::handle_for(&w.step("test").await);
    let spec = w.exec.launched_spec(&first).expect("test launched");
    assert_eq!(spec.service_take, Some(1));

    w.exec.hold_service_consumer("run-1", "db");
    rerun_step(&*w.db, &*w.clock, &run_id(), &id("test"), None)
        .await
        .unwrap();
    w.exec
        .mark_service_ready(&FakeExecutor::service_handle("run-1", 2, "db"));
    w.tick_until(|| async {
        let h = FakeExecutor::handle_for(&w.step("test").await);
        h != first && w.exec.launched_spec(&h).is_some()
    })
    .await;
    let second = FakeExecutor::handle_for(&w.step("test").await);
    assert_eq!(w.exec.launched_spec(&second).unwrap().service_take, Some(2));
    assert_eq!(
        w.exec.service_addresses("run-1", "db"),
        [1, 2],
        "Take 1's address is held for the superseded Attempt; Take 2 has its own"
    );
}

/// A teardown held for a Step that may still run is retried past the
/// delivery ceiling: it counts no failed delivery, and is abandoned only
/// once the longest step grace has passed since the Run ended, with a
/// reason that says the sweep removes the address.
/// Kills: a held teardown counted as a failed delivery, which abandoned it
/// with a `TeardownAbandoned` event after about five minutes (10 checks 30
/// s apart), inside a 600 s step grace (git-bug 4f40f09).
#[tokio::test]
async fn a_held_teardown_outlasts_the_delivery_ceiling_until_the_grace_ends() {
    let w = World::new();
    w.create().await;
    w.sched().reconcile_services(&run_id()).await.unwrap();
    w.exec.hold_service_consumer("run-1", "db");
    assert!(cancel_run_request(&*w.db, &*w.clock, &run_id(), None, None)
        .await
        .unwrap());
    let abandoned = || async {
        w.db.events(&run_id())
            .await
            .unwrap()
            .iter()
            .filter(
                |e| matches!(&e.kind, EventPayload::Raw(v) if v["event"] == "TeardownAbandoned"),
            )
            .map(|e| match &e.kind {
                EventPayload::Raw(v) => v["reason"].as_str().unwrap_or_default().to_string(),
                _ => String::new(),
            })
            .collect::<Vec<String>>()
    };
    let checks = MAX_DELIVERY_ATTEMPTS as i64 + 2;
    let step = SERVICE_HOLD_LIMIT_MS / checks;
    for _ in 0..checks {
        w.sched().reconcile_cancellations().await.unwrap();
        w.clock.advance(step);
    }
    assert!(abandoned().await.is_empty(), "{:?}", abandoned().await);
    assert_eq!(w.pending_teardowns().await, 1, "still retried");

    w.clock.advance(SERVICE_HOLD_LIMIT_MS);
    w.sched().reconcile_cancellations().await.unwrap();
    let reasons = abandoned().await;
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(reasons[0].contains("step Pod sweep"), "{}", reasons[0]);
    assert_eq!(w.pending_teardowns().await, 0);
}

/// A Run ends while `db`'s row has no handle recorded: its launch read the
/// Run live and is still creating the unit (or created it and failed to
/// record it). The teardown keeps retrying by the derived handle for a
/// short while, so it reaches the unit created after its first pass, and
/// then retires.
/// Kills: a teardown that tore down the derived handle once, found no
/// unit, and retired, leaving the unit the launch then created to run on
/// (git-bug 7f46a1a).
#[tokio::test]
async fn a_teardown_waits_for_a_unit_whose_handle_is_not_recorded_yet() {
    let w = World::new();
    w.create().await;
    w.db.create_run_service(None, &run_id(), 1, "db", Timestamp(0))
        .await
        .unwrap();
    assert!(cancel_run_request(&*w.db, &*w.clock, &run_id(), None, None)
        .await
        .unwrap());
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.exec.torn_down_services().len(), 1, "a first try");
    assert_eq!(w.pending_teardowns().await, 1, "kept for the launch");

    // The launch lands now, and its handle write fails.
    w.exec
        .launch_service(&run_id(), 1, "db", &Default::default(), None)
        .await
        .unwrap();
    w.clock.advance(UNRECORDED_HANDLE_WAIT_MS / 2);
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(
        w.exec.torn_down_services().len(),
        2,
        "the unit created after the first pass is torn down"
    );
    assert_eq!(w.pending_teardowns().await, 1);

    w.clock.advance(UNRECORDED_HANDLE_WAIT_MS);
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.pending_teardowns().await, 0, "retired after the wait");
}

/// A Rerun's pass tears down the earlier Take's `db` while a superseded
/// Step of that Take may still run: the address is kept, and the pass owes
/// a retry, which the drain makes once the Step is gone.
/// Kills: a pass that ignored the kept address and marked the row torn
/// down, so nothing removed Take 1's Service once its Step was gone.
#[tokio::test]
async fn a_reruns_kept_teardown_of_the_earlier_take_is_retried() {
    let w = World::new();
    w.create().await;
    w.exec
        .mark_service_ready(&FakeExecutor::service_handle("run-1", 1, "db"));
    w.exec.script_outcome(ExecState::Succeeded);
    w.tick_until(|| async { w.step("test").await.status == StepStatus::Running })
        .await;
    w.exec.hold_service_consumer("run-1", "db");
    rerun_step(&*w.db, &*w.clock, &run_id(), &id("test"), None)
        .await
        .unwrap();
    w.sched().reconcile_services(&run_id()).await.unwrap();
    assert_eq!(w.exec.service_addresses("run-1", "db"), [1, 2]);
    assert_eq!(w.pending_teardowns().await, 1, "Take 1's teardown is owed");

    w.exec.release_service_consumer("run-1", "db");
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.exec.service_addresses("run-1", "db"), [2]);
    assert_eq!(w.pending_teardowns().await, 0);
}
