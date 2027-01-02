//! Converged-wiring acceptance (ADR-0016, 0004): a run created through the API
//! is driven to completion end-to-end by the in-process background driver — no
//! manual ticking. Hermetic: real engine over InMemoryDb + a fake executor (the
//! true external, mocked at the boundary — ADR-0017).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    ClaimedLaunch, Clock, Db, Executor, LaunchSlots, OutboxId, OutboxMessage, RunId, RunStatus,
    Scheduler, StepStatus, Timestamp, RUN_STATUS_CHANGED,
};
use scarab_forge::{Event, RepoRef, StatusState};
use scarab_server::state::health::DriverHealth;
use scarab_server::{
    converged, router, trigger_run_from_event, AdmissionPorts, AppState, LogService,
};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryDb, InMemoryObjectStore};

async fn create_run(app: &axum::Router) -> String {
    create_run_of(app, 1).await
}

/// Create a Run of `steps` Steps that do not need each other.
async fn create_run_of(app: &axum::Router, steps: usize) -> String {
    let steps: Vec<_> = (0..steps)
        .map(|i| {
            serde_json::json!({
                "id": format!("build-{i}"), "image": "busybox:latest", "command": ["echo", "hi"]
            })
        })
        .collect();
    let body = serde_json::json!({ "pipeline": { "ir_version": 1, "steps": steps } }).to_string();
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    v["id"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn background_driver_runs_a_pipeline_end_to_end() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let exec: Arc<FakeExecutor> = Arc::new(FakeExecutor::new());
    exec.script_outcome(ExecState::Succeeded);

    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));
    let app = router(AppState::new(db.clone(), clock.clone(), logs));

    // Create the run through the dogfooded API.
    let id = create_run(&app).await;
    let run = RunId(id.clone());

    // Spawn the converged background driver over the same durable state.
    let db_dyn: Arc<dyn Db> = db.clone();
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let exec_dyn: Arc<dyn Executor> = exec.clone();
    let driver = Arc::new(DriverHealth::new());
    let handle = converged::spawn_driver(
        db_dyn,
        clock_dyn,
        exec_dyn,
        None,
        None,
        Arc::new(scarab_testkit::InMemoryIdentities::new()),
        None,
        "conv-1".to_string(),
        Duration::from_millis(10),
        30_000,
        3_600_000,
        None,
        scarab_engine::DEFAULT_DEPOT_OUTAGE_WAIT_MS,
        "http://scarab.test".to_string(),
        true,
        driver.clone(),
        scarab_engine::AttemptWakes::new(),
    );

    // Wait for the driver to carry the run to Succeeded.
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if db.run_status(&run).await.unwrap() == Some(RunStatus::Succeeded) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    handle.abort();
    assert!(completed.is_ok(), "driver did not complete the run in time");
    // git-bug afa9f07: the real Scheduler reported its lease asks, as the
    // holder, through the driver's pulse.
    let pulse = driver.pulse();
    assert!(pulse.held(), "the driver's scheduler holds the lease");
    assert!(pulse.asks() > 0);
    assert_eq!(driver.stalled(scarab_server::config::STALLED_AFTER), None);

    // And the API reflects it.
    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/v1/runs/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status["status"], "succeeded");
}

/// A server over one in-memory store and one scripted backend.
struct World {
    db: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    exec: Arc<FakeExecutor>,
    /// Gets the commit statuses of the Runs [`World::push`] starts.
    forge: Arc<FakeForge>,
    app: axum::Router,
}

impl World {
    fn new() -> Self {
        let db = Arc::new(InMemoryDb::new());
        let clock = Arc::new(FakeClock::new(1_000));
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        World {
            app: router(AppState::new(db.clone(), clock.clone(), logs)),
            db,
            clock,
            exec: Arc::new(FakeExecutor::new()),
            forge: Arc::new(FakeForge::new().with_file(
                ".scarab/ci.yaml",
                "on: { push: {} }\nsteps:\n  - { id: build, image: busybox, command: [\"true\"] }\n",
            )),
        }
    }

    /// The Run a push starts.
    async fn push(&self) -> String {
        let event = Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: RepoRef {
                owner: "acme".into(),
                name: "app".into(),
            },
            r#ref: "refs/heads/main".into(),
            after: "sha123".into(),
            message: "build the thing".into(),
            before: String::new(),
            changed_paths: Default::default(),
        };
        let runs = trigger_run_from_event(
            &*self.forge,
            &*self.db,
            &*self.clock,
            AdmissionPorts::governance(None),
            &event,
        )
        .await
        .unwrap();
        let [run] = &runs[..] else {
            panic!("one Run, not {runs:?}");
        };
        run.0.clone()
    }

    /// Hang the next call of `method` of the store; the answer comes once it is
    /// made.
    fn hang_next(&self, method: &'static str) -> tokio::sync::oneshot::Receiver<()> {
        let (inside, hangs) = tokio::sync::oneshot::channel();
        let hook = move || {
            let hang = async move {
                let _ = inside.send(());
                std::future::pending::<()>().await;
            };
            Box::pin(hang) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        };
        self.db.interleave_before_next(method, Box::new(hook));
        hangs
    }

    /// The states posted so far, once the last of them is `state`.
    async fn wait_posted(&self, state: StatusState, what: &str) -> Vec<StatusState> {
        let posted = async {
            loop {
                let states: Vec<_> = self.forge.statuses().iter().map(|s| s.state).collect();
                if states.last() == Some(&state) {
                    return states;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), posted)
            .await
            .unwrap_or_else(|_| panic!("{what}"))
    }

    fn spawn_driver(&self, owner: &str) -> tokio::task::JoinHandle<()> {
        self.spawn_driver_with(owner, DriverHealth::new(), 30_000)
    }

    fn spawn_driver_with(
        &self,
        owner: &str,
        health: DriverHealth,
        visibility_ms: i64,
    ) -> tokio::task::JoinHandle<()> {
        converged::spawn_driver(
            self.db.clone(),
            self.clock.clone(),
            self.exec.clone(),
            None,
            Some(self.forge.clone()),
            Arc::new(scarab_testkit::InMemoryIdentities::new()),
            None,
            owner.to_string(),
            Duration::from_millis(10),
            visibility_ms,
            3_600_000,
            None,
            scarab_engine::DEFAULT_DEPOT_OUTAGE_WAIT_MS,
            "http://scarab.test".to_string(),
            true,
            Arc::new(health),
            scarab_engine::AttemptWakes::new(),
        )
    }

    async fn status(&self, run: &str) -> Option<RunStatus> {
        self.db.run_status(&RunId(run.into())).await.unwrap()
    }

    async fn wait_succeeded(&self, run: &str, what: &str) {
        let done = async {
            while self.status(run).await != Some(RunStatus::Succeeded) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap_or_else(|_| panic!("{what}"));
    }

    async fn wait_polls_in_flight(&self, n: u32) {
        let reached = async {
            while self.exec.polls_in_flight() != n {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), reached)
            .await
            .unwrap_or_else(|_| panic!("{} polls in flight, not {n}", self.exec.polls_in_flight()));
    }
}

/// git-bug f234f79: server B is saving a finished Step's workspace (inside
/// its poll) when the leader, server A, stops. B takes the scheduler lease
/// over once it lapses and drives a new Run to its end, all while that save
/// is still going on.
#[tokio::test]
async fn a_server_saving_a_step_takes_over_the_lease_and_schedules() {
    /// Claims no launch, so A only admits.
    struct NoSlots;
    impl LaunchSlots for NoSlots {
        fn free(&self) -> u32 {
            0
        }
        fn start(&self, _: ClaimedLaunch) {
            unreachable!("no slot is free");
        }
    }

    let w = World::new();
    let saved = create_run(&w.app).await;
    Scheduler::new(&*w.db, &*w.clock, &*w.exec, "server-a")
        .with_lease_ttl_ms(300)
        .with_launch_slots(Some(&NoSlots))
        .tick_all()
        .await
        .unwrap();

    let (inside, saving) = tokio::sync::oneshot::channel::<()>();
    let (finish, finished) = tokio::sync::oneshot::channel::<()>();
    w.exec.during_next_poll(Box::new(move || {
        Box::pin(async move {
            let _ = inside.send(());
            let _ = finished.await;
        })
    }));
    let server_b = w.spawn_driver("server-b");
    tokio::time::timeout(Duration::from_secs(5), saving)
        .await
        .expect("B polls the Step A admitted")
        .unwrap();

    w.exec.script_outcome(ExecState::Succeeded);
    let new = create_run(&w.app).await;
    w.wait_succeeded(&new, "B scheduled nothing while it was saving a Step")
        .await;
    assert_eq!(w.status(&saved).await, Some(RunStatus::Running));
    let lease =
        w.db.lease(scarab_engine::ports::SCHEDULER_LEASE, "nobody", 1)
            .await
            .unwrap();
    assert_eq!(lease.owner, "server-b");

    w.exec.script_outcome(ExecState::Succeeded);
    finish.send(()).unwrap();
    w.wait_succeeded(&saved, "the saved Step's Run did not end")
        .await;
    server_b.abort();
    assert_eq!(w.exec.polls_started(), 2, "no poll was dropped or repeated");
}

/// Twenty launches that each take long: a server drives sixteen at a time,
/// and the others once those are done.
#[tokio::test]
async fn a_server_drives_at_most_sixteen_launches_at_once() {
    let w = World::new();
    w.exec.hold_polls();
    let run = create_run_of(&w.app, 20).await;
    let server = w.spawn_driver("server");
    w.wait_polls_in_flight(16).await;
    // Many cycles of the driver, none of which starts another.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(w.exec.polls_started(), 16);

    for _ in 0..20 {
        w.exec.script_outcome(ExecState::Succeeded);
    }
    w.exec.release_polls();
    w.wait_succeeded(&run, "the Run did not end").await;
    server.abort();
    assert_eq!(w.exec.polls_started(), 20);
    let steps = w.db.steps_of_run(&RunId(run)).await.unwrap();
    assert!(steps.iter().all(|s| s.status == StepStatus::Succeeded));
}

/// A launch that never returns is cut off at the driver's limit, and the Step
/// is polled again: it does not hold its slot, and its claim, for good.
#[tokio::test]
async fn a_launch_that_never_returns_is_cut_off_and_tried_again() {
    let w = World::new();
    w.exec
        .during_next_poll(Box::new(|| Box::pin(std::future::pending())));
    w.exec.script_outcome(ExecState::Succeeded);
    let run = create_run(&w.app).await;
    let health = DriverHealth::with_limits(Duration::from_millis(500), Duration::from_secs(60));
    let server = w.spawn_driver_with("server", health, 200);
    w.wait_succeeded(&run, "the launch that hung was never tried again")
        .await;
    server.abort();
    assert_eq!(w.exec.polls_started(), 2);
}

/// git-bug 31b826c: the forge does not answer the post that says the Run
/// started. The Run ends meanwhile. Once the forge answers, that post lands
/// and the verdict follows it.
#[tokio::test]
async fn a_forge_that_does_not_answer_holds_up_no_run() {
    let w = World::new();
    let mut post = w.forge.hold_next_status("scarab/ci");
    let run = w.push().await;
    let server = w.spawn_driver_with("server", DriverHealth::new(), 50);
    post.sent().await;

    w.exec.script_outcome(ExecState::Succeeded);
    w.wait_succeeded(&run, "the Run waited for the forge").await;
    assert!(w.forge.statuses().is_empty());

    post.land(true);
    let states = w
        .wait_posted(StatusState::Success, "the verdict was not posted")
        .await;
    server.abort();
    assert_eq!(states[0], StatusState::Pending);
    assert!(
        states[1..].iter().all(|s| *s == StatusState::Success),
        "{states:?}"
    );
}

/// A pass of the forge status drain that hangs, in a call with no time limit
/// of its own, is cut off at the driver's limit, and the next pass posts the
/// Run's next status. It guards the limit of the task the drain has now: when
/// the drain was part of the cycle, the cycle's limit did this. Kills: a drain
/// run without `drive`.
#[tokio::test]
async fn a_status_pass_that_never_returns_is_cut_off() {
    let w = World::new();
    let hangs = w.hang_next("newest_refusal_statuses");
    let run = w.push().await;
    let health = DriverHealth::with_limits(Duration::from_millis(500), Duration::from_secs(60));
    let server = w.spawn_driver_with("server", health, 50);
    tokio::time::timeout(Duration::from_secs(5), hangs)
        .await
        .expect("the drain reads who owns the status name")
        .unwrap();

    w.exec.script_outcome(ExecState::Succeeded);
    w.wait_succeeded(&run, "the Run waited for the drain").await;
    w.wait_posted(StatusState::Success, "the pass that hung was not cut off")
        .await;
    server.abort();
}

/// A cycle that hangs holds up no status: one written meanwhile is posted
/// long before the cycle is cut off, which is after 60 s.
#[tokio::test(start_paused = true)]
async fn a_cycle_that_hangs_holds_up_no_status() {
    let w = World::new();
    let run = w.push().await;
    let hangs = w.hang_next("run_services");
    let server = w.spawn_driver("server");
    hangs.await.expect("the cycle reads the Run's services");

    w.db.enqueue_outbox(&OutboxMessage {
        id: OutboxId(0),
        run: RunId(run),
        kind: RUN_STATUS_CHANGED.into(),
        payload: serde_json::json!({}),
        idempotency_key: "written meanwhile".into(),
        at: Timestamp(1_000),
    })
    .await
    .unwrap();
    w.wait_posted(StatusState::Pending, "the status waited for the cycle")
        .await;
    server.abort();
}

/// Stopping the driver at shutdown stops the launches beside it.
#[tokio::test]
async fn stopping_the_driver_stops_its_launches() {
    let w = World::new();
    w.exec.hold_polls();
    create_run(&w.app).await;
    let server = w.spawn_driver("server");
    w.wait_polls_in_flight(1).await;
    server.abort();
    w.wait_polls_in_flight(0).await;
}

/// A launch that panics stops the driver, which ends the process, as a panic
/// in the cycle does: it must not be lost in a task nobody looks at.
#[tokio::test]
async fn a_launch_that_panics_stops_the_driver() {
    let w = World::new();
    w.exec
        .during_next_poll(Box::new(|| Box::pin(async { panic!("a launch panicked") })));
    create_run(&w.app).await;
    tokio::time::timeout(Duration::from_secs(5), w.spawn_driver("server"))
        .await
        .expect("the driver kept running after a launch panicked")
        .unwrap();
}

/// git-bug afa9f07: `/livez` answers 503, with the reason, when this
/// replica's driver has made no progress for its stalled-after limit,
/// leader or not; `/healthz` stays a plain process check.
#[tokio::test(start_paused = true)]
async fn livez_fails_for_a_stalled_driver() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let driver = Arc::new(DriverHealth::new());
    let app = router(AppState::new(db, clock, logs).with_driver_health(driver.clone()));
    let get = |uri: &'static str| {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = resp.status();
            let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        }
    };

    // A driver that just asked for the lease: live.
    driver.pulse().record(false);
    assert_eq!(get("/livez").await.0, StatusCode::OK);
    // A replica waiting to take over whose driver made no progress since.
    tokio::time::advance(scarab_server::config::STALLED_AFTER + Duration::from_secs(1)).await;
    let (status, body) = get("/livez").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("does not hold the scheduler lease"), "{body}");
    // The lease holder: live after it asks, stalled without progress.
    driver.pulse().record(true);
    assert_eq!(get("/livez").await.0, StatusCode::OK);
    tokio::time::advance(scarab_server::config::STALLED_AFTER + Duration::from_secs(1)).await;
    let (status, body) = get("/livez").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.contains("holds the scheduler lease"), "{body}");
    // The operator's limit, not the default, decides.
    let driver = Arc::new(DriverHealth::with_limits(
        Duration::from_secs(120),
        Duration::from_secs(300),
    ));
    let app = router(
        AppState::new(
            Arc::new(InMemoryDb::new()),
            Arc::new(FakeClock::new(1_000)),
            Arc::new(LogService::new(
                Arc::new(InMemoryObjectStore::new()),
                Arc::new(InMemoryDb::new()),
            )),
        )
        .with_driver_health(driver.clone()),
    );
    tokio::time::advance(Duration::from_secs(200)).await;
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/livez")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::OK,
        "200s is under the 300s limit"
    );
    assert_eq!(get("/healthz").await.0, StatusCode::OK);
}
