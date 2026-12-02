//! When a Run's shared services are torn down, against the in-memory store
//! and the `FakeExecutor`: the address a Step reaches a service at outlives
//! the Run while a Step that uses it may still run (git-bug 4f40f09), and a
//! launch that lands after the Run ended does not leave its unit running
//! (git-bug 7f46a1a).
//!
//! The Run: `build` → `test`; `test` uses the shared service `db`.

use scarab_engine::stores::*;
use scarab_engine::{
    cancel_run_request, Clock, Db, EventKind, EventPayload, Executor, RunId, RunStatus, Scheduler,
    StepId, StepSpec, Timestamp, CANCEL_SERVICES, EVENT_VERSION,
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
    assert_eq!(w.exec.launched_services(), [take1.clone()]);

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
/// teardown found no handle on the row and passed over it. The handle
/// write finds the row torn down and records nothing, and the pass tears
/// the unit it launched down itself. No later pass brings it back.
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
    assert_eq!(w.exec.launched_services(), [take1]);
    assert!(w.live_services().is_empty(), "{:?}", w.live_services());
    let rows = w.db.run_services(&run_id()).await.unwrap();
    assert_eq!(rows[0].handle, None, "{rows:?}");

    // Nothing later launches it again.
    w.sched().tick_all().await.unwrap();
    w.sched().reconcile_cancellations().await.unwrap();
    assert_eq!(w.exec.launched_services().len(), 1);
    assert!(w.live_services().is_empty());
    assert_eq!(
        w.db.run_status(&run_id()).await.unwrap(),
        Some(RunStatus::Cancelled)
    );
}
