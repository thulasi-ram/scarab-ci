//! Typed launch parameters (ADR-0043) end-to-end over in-memory fakes.
//!
//! Two surfaces:
//!   * the **engine** binding — a run's frozen params interpolate `${{ inputs.x }}`
//!     into a launched step, a numeric guard compares numerically (not
//!     lexicographically), unreferenced params still reach the step as
//!     `SCARAB_PARAM_*` env, and a re-launched attempt re-derives byte-identical
//!     interpolation (rerun determinism);
//!   * the **supply path** — `POST /v1/runs` resolves supplied params against the
//!     declared interface, rejecting a missing required param *before* creating a
//!     run and persisting the resolved blob on a valid one.
//!
//! No Postgres/cluster — hermetic.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

use scarab_engine::ports::{ExecHandle, ExecState, Executor};
use scarab_engine::stores::*;
use scarab_engine::{Clock, Db, RunId, Scheduler, StepId, StepRun, StepSpec, Timestamp};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

/// A recorded launch: its (already-interpolated) command and env.
type Launch = (Vec<String>, Vec<(String, String)>);

/// An executor that records the command + env of every launch, and reports each
/// launch as an immediate success.
#[derive(Default)]
struct RecordingExec {
    launches: Mutex<Vec<Launch>>,
}
#[async_trait]
impl Executor for RecordingExec {
    async fn results_delivery_failure(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError> {
        Ok(None)
    }

    async fn gate_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    async fn plugin_wait_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    async fn check_condition(
        &self,

        _gate: &scarab_engine::StepRun,

        _condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        Ok(Default::default())
    }

    async fn infra_condition(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        Ok(None)
    }

    async fn delete_unit_secrets(&self, _handle: &ExecHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn refresh_identity_tokens(
        &self,
        _step: &scarab_engine::StepRun,
        _spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, scarab_engine::ExecError> {
        Ok(scarab_engine::IdentityRefresh::Gone)
    }

    async fn log_source_state(
        &self,
        _src: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, ExecError> {
        Ok(scarab_engine::LogSourceState::Gone)
    }

    async fn workspace_provisioning(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        // No fan-in sensor here; the method is REQUIRED (not defaulted) so
        // this "none" is a visible decision, not a decorator-shaped evidence
        // drop (56220d7).
        Ok(None)
    }

    async fn launch(&self, _step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        self.launches
            .lock()
            .unwrap()
            .push((spec.command.clone(), spec.env.clone()));
        Ok(ExecHandle("h".into()))
    }
    async fn poll(&self, _h: &ExecHandle) -> Result<ExecState, ExecError> {
        Ok(ExecState::Succeeded)
    }
    async fn cancel(&self, _h: &ExecHandle) -> Result<(), ExecError> {
        Ok(())
    }
    fn unit_handle(
        &self,
        _step: &scarab_engine::StepRun,
    ) -> Option<scarab_engine::ports::ExecHandle> {
        None // nothing is created behind this stub's launches
    }

    async fn torn_down(&self, _h: &ExecHandle) -> Result<bool, ExecError> {
        Ok(true) // nothing runs behind this stub's handles
    }
    // ADR-0064 s2: required (never defaulted) so the compiler makes every impl —
    // wrappers included — decide; this stub snapshots nothing, so no stamp.
}
use scarab_engine::ExecError;

/// Store the Run's IR with the interface `interp_spec` reads: the declared
/// types decide which parameters may be in a command (ADR-0076, 2026-10-30).
async fn declare(db: &InMemoryDb, run: &RunId) {
    db.store_run_ir(
        run,
        &json!({
            "ir_version": 2,
            "interface": { "inputs": [
                { "name": "region", "type": "choice", "options": ["us-east-1", "eu-west-1"] },
                { "name": "n", "type": "number" },
                { "name": "zone", "type": "string", "required": false, "default": "a" },
                { "name": "note", "type": "string", "required": false, "default": "" }
            ] },
            "steps": []
        }),
    )
    .await
    .unwrap();
}

fn interp_spec() -> StepSpec {
    StepSpec {
        image: "busybox".into(),
        // `region` is a choice param; `inputs.n > 80` is a *numeric* guard — it
        // only evaluates because `n` is stored as a JSON number (a string would
        // make CEL error comparing string > number, failing the step).
        command: vec![
            "deploy".into(),
            "${{ inputs.region }}".into(),
            "big=${{ inputs.n > 80 }}".into(),
        ],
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

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn params_interpolate_inputs_and_rerun_re_derives_identically() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let run = RunId("r1".into());
    let step = StepId("deploy".into());

    // A run with frozen, already-resolved (typed) launch params. `zone` is
    // *unreferenced* — it must still reach the step as env.
    db.create_run(&run, 2, 1, Timestamp(1_000)).await.unwrap();
    let params = std::collections::BTreeMap::from([
        ("region".to_string(), json!("us-east-1")),
        ("n".to_string(), json!(90)),
        ("zone".to_string(), json!("a")),
    ]);
    db.set_run_params(&run, &params).await.unwrap();
    declare(&db, &run).await;
    db.create_step_run(&run, &step, Some(&interp_spec()), &[], Timestamp(1_000))
        .await
        .unwrap();

    let exec = Arc::new(RecordingExec::default());

    // First launch.
    {
        let sched = Scheduler::new(&*db as &dyn Db, &*clock as &dyn Clock, &*exec, "sched-1");
        sched.tick(&run).await.unwrap();
    }

    // Rerun the step (a new Attempt) and drive again.
    scarab_engine::rerun_step(&*db as &dyn Db, &*clock as &dyn Clock, &run, &step, None)
        .await
        .unwrap();
    {
        let sched = Scheduler::new(&*db as &dyn Db, &*clock as &dyn Clock, &*exec, "sched-1");
        sched.tick(&run).await.unwrap();
    }

    let launches = exec.launches.lock().unwrap().clone();
    assert_eq!(launches.len(), 2, "launched once, then again after rerun");

    // `${{ inputs.region }}` interpolated; the numeric guard resolved numerically.
    let (cmd, env) = &launches[0];
    assert_eq!(
        cmd,
        &vec![
            "deploy".to_string(),
            "us-east-1".to_string(),
            "big=true".to_string()
        ]
    );

    // Every param — including the unreferenced `zone` — reaches the step as env.
    assert!(
        env.contains(&("SCARAB_PARAM_REGION".into(), "us-east-1".into())),
        "{env:?}"
    );
    assert!(
        env.contains(&("SCARAB_PARAM_N".into(), "90".into())),
        "{env:?}"
    );
    assert!(
        env.contains(&("SCARAB_PARAM_ZONE".into(), "a".into())),
        "{env:?}"
    );

    // Rerun determinism (ADR-0027): the re-launched attempt re-derives the
    // exact same interpolation + env from the frozen params.
    assert_eq!(launches[0], launches[1], "re-launch is byte-identical");
}

/// A launch parameter is data. One whose value holds `${{ … }}` reaches the
/// step as that text in `SCARAB_PARAM_*` and in `inputs`; it is never
/// evaluated. Before the fix the param env was added before the interpolation
/// pass, so `${{ inputs.region }}` in a param value was rendered.
#[tokio::test]
async fn a_param_holding_an_expression_reaches_the_step_as_text() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let run = RunId("r1".into());
    let step = StepId("deploy".into());

    db.create_run(&run, 2, 1, Timestamp(1_000)).await.unwrap();
    let params = std::collections::BTreeMap::from([
        ("region".to_string(), json!("us-east-1")),
        ("n".to_string(), json!(90)),
        ("note".to_string(), json!("${{ inputs.region }}")),
    ]);
    db.set_run_params(&run, &params).await.unwrap();
    declare(&db, &run).await;
    // The step interpolates (so the slow path runs) and also reads `note`,
    // free text, in its env.
    let mut spec = interp_spec();
    spec.env.push(("NOTE".into(), "${{ inputs.note }}".into()));
    db.create_step_run(&run, &step, Some(&spec), &[], Timestamp(1_000))
        .await
        .unwrap();

    let exec = Arc::new(RecordingExec::default());
    Scheduler::new(&*db as &dyn Db, &*clock as &dyn Clock, &*exec, "sched-1")
        .tick(&run)
        .await
        .unwrap();

    let launches = exec.launches.lock().unwrap().clone();
    let (cmd, env) = &launches[0];
    assert_eq!(cmd[1], "us-east-1", "{cmd:?}");
    assert!(
        env.contains(&("NOTE".into(), "${{ inputs.region }}".into())),
        "{env:?}"
    );
    assert!(
        env.contains(&("SCARAB_PARAM_NOTE".into(), "${{ inputs.region }}".into())),
        "{env:?}"
    );
}

// --- supply path (POST /v1/runs) ---------------------------------------------

fn app(db: Arc<InMemoryDb>, clock: Arc<FakeClock>) -> axum::Router {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    router(AppState::new(db, clock, logs))
}

async fn post_run(app: &axum::Router, body: serde_json::Value) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn post_run_with_valid_params_persists_the_resolved_blob() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let app = app(db.clone(), clock);

    let resp = post_run(
        &app,
        json!({
            "pipeline": {
                "ir_version": 2,
                "interface": {
                    "inputs": [
                        { "name": "region", "type": "string" },
                        { "name": "replicas", "type": "number", "required": false, "default": 2 }
                    ]
                },
                "steps": [{ "id": "build", "image": "busybox", "env": { "REGION": "${{ inputs.region }}" } }]
            },
            "params": { "region": "us-east-1", "replicas": "5" }
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["id"].as_str().unwrap().to_string();

    // The resolved (coerced, defaults-aware) params are frozen on the run.
    let stored = db.run_params(&RunId(id)).await.unwrap();
    assert_eq!(stored["region"], json!("us-east-1"));
    assert_eq!(stored["replicas"], json!(5), "string '5' coerced to number");
}

/// An inline pipeline skips the compile checks, so a file input there was
/// never checked (its path, its triggers): it is refused whatever
/// `ir_version` the caller wrote, and no run is created.
#[tokio::test]
async fn post_run_declaring_a_file_input_is_refused_and_creates_no_run() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let app = app(db.clone(), clock);

    let resp = post_run(
        &app,
        json!({
            "pipeline": {
                "ir_version": 2,
                "interface": { "inputs": [{ "name": "notes", "type": "file", "path": "../../etc/x" }] },
                "steps": [{ "id": "build", "image": "busybox" }]
            },
            "params": {}
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("`notes`: an inline run cannot declare a `type: file` input"),
        "{text}"
    );
    assert!(db.list_runs(100).await.unwrap().is_empty());
}

/// A dispatch of a Pipeline with a file input is refused, creating no run,
/// when it names no Upload (nothing, or text), and when it names one with
/// no person behind the call (`dispatch_run` has no request, so no
/// claimant): that is refused before the Upload is looked up.
/// Kills: a launch path without a caller that claims a person's Upload; a
/// text value taken as a file.
#[tokio::test]
async fn dispatch_of_a_pipeline_with_a_file_input_needs_a_persons_upload() {
    let yaml = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md }\nsteps: [{ id: b, image: busybox }]\n";
    let forge = scarab_testkit::FakeForge::new().with_file(".scarab/notes.yaml", yaml);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let repo = scarab_forge::RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    };
    for (supplied, want) in [
        (
            std::collections::BTreeMap::new(),
            "`notes`: required parameter not supplied",
        ),
        (
            std::collections::BTreeMap::from([("notes".to_string(), json!("release.md"))]),
            "`notes`: a file input takes an uploaded file, not text",
        ),
        (
            std::collections::BTreeMap::from([("notes".to_string(), json!({ "upload": "u1" }))]),
            "`notes`: only a person's dispatch can give a Run a file",
        ),
    ] {
        let err = scarab_server::dispatch_run(
            &forge,
            db.as_ref(),
            clock.as_ref(),
            scarab_server::AdmissionPorts::governance(None),
            "alice".into(),
            repo.clone(),
            "refs/heads/main".into(),
            "notes".into(),
            supplied,
            scarab_server::DispatchKind::Manual,
            None,
        )
        .await
        .expect_err("a file input must refuse the dispatch");
        match err {
            scarab_server::DispatchError::Params(e) => {
                assert!(e.to_string().contains(want), "{e}");
            }
            scarab_server::DispatchError::File(e) => {
                assert!(e.to_string().contains(want), "{e}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
    assert!(db.list_runs(100).await.unwrap().is_empty());
}

/// A Run whose IR declares `inputs` and holds `steps`, with `notes`
/// stored as a dispatch pins a file, its root recorded when `stored_row`,
/// and one Step of `spec`.
async fn file_run(
    db: &InMemoryDb,
    run: &RunId,
    step: &StepId,
    inputs: serde_json::Value,
    steps: serde_json::Value,
    spec: StepSpec,
    stored_row: bool,
) {
    db.create_run(run, 2, 1, Timestamp(1_000)).await.unwrap();
    if stored_row {
        db.insert_run_file_roots(
            run,
            &[scarab_engine::ports::RunFileRoot {
                param: "notes".into(),
                path: "notes/release.md".into(),
                root: "cd".repeat(32),
                upload_id: None,
                from_run: None,
            }],
            Timestamp(1_000),
        )
        .await
        .unwrap();
    }
    db.set_run_params(
        run,
        &std::collections::BTreeMap::from([(
            "notes".to_string(),
            json!({ "filename": "evil $(rm -rf).md", "size": 5, "sha256": "ab".repeat(32) }),
        )]),
    )
    .await
    .unwrap();
    db.store_run_ir(
        run,
        &json!({
            "ir_version": scarab_pipeline::IR_VERSION_FILE_PARAMS,
            "interface": { "inputs": inputs },
            "steps": steps
        }),
    )
    .await
    .unwrap();
    db.create_step_run(run, step, Some(&spec), &[], Timestamp(1_000))
        .await
        .unwrap();
}

/// A file input reads as its declared path wherever a Step reads it: in a
/// command (`${{ inputs.notes }}`) and in `SCARAB_PARAM_NOTES`. Never the
/// stored object, and never the uploader's filename.
/// Kills: render reading the pinned object (JSON in a command), or the
/// filename an uploader chose reaching a shell.
#[tokio::test]
async fn a_file_input_renders_as_its_declared_path() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let run = RunId("r-file".into());
    let step = StepId("read".into());
    let spec = StepSpec {
        command: vec!["cat".into(), "${{ inputs.notes }}".into()],
        ..interp_spec()
    };
    file_run(
        &db,
        &run,
        &step,
        json!([{ "name": "notes", "type": "file", "path": "notes/release.md" }]),
        json!([]),
        spec,
        true,
    )
    .await;

    let exec = Arc::new(RecordingExec::default());
    let sched = Scheduler::new(&*db as &dyn Db, &*clock as &dyn Clock, &*exec, "sched");
    sched.tick(&run).await.unwrap();

    let launches = exec.launches.lock().unwrap().clone();
    let events = format!("{:?}", db.events(&run).await.unwrap());
    assert_eq!(launches.len(), 1, "launched once: {events}");
    let (cmd, env) = &launches[0];
    assert_eq!(
        cmd,
        &vec!["cat".to_string(), "notes/release.md".to_string()]
    );
    assert!(
        env.contains(&("SCARAB_PARAM_NOTES".into(), "notes/release.md".into())),
        "{env:?}"
    );
    let text = format!("{cmd:?} {env:?}");
    assert!(!text.contains("sha256") && !text.contains("evil"), "{text}");
}

/// A stored file value whose Run's declared inputs do not read: with no
/// file row, render fails the Step (the object never renders as JSON);
/// with a row, the launch cannot place the file and fails the Step first.
/// Nothing is launched either way.
/// Kills: a render that drops an unreadable interface and passes the
/// stored object through; a launch that places a file it cannot match to
/// a declared input.
#[tokio::test]
async fn a_stored_file_with_no_readable_declared_input_fails_the_launch() {
    for (stored_row, want) in [
        (false, "launch parameter `notes` holds a file"),
        (true, "the Run's declared inputs could not be read"),
    ] {
        let db = Arc::new(InMemoryDb::new());
        let clock = Arc::new(FakeClock::new(1_000));
        let run = RunId("r-corrupt".into());
        let step = StepId("read".into());
        file_run(
            &db,
            &run,
            &step,
            json!("not a list"),
            json!([]),
            interp_spec(),
            stored_row,
        )
        .await;

        let exec = Arc::new(RecordingExec::default());
        let sched = Scheduler::new(&*db as &dyn Db, &*clock as &dyn Clock, &*exec, "sched");
        for _ in 0..3 {
            sched.tick(&run).await.unwrap();
        }
        assert!(
            exec.launches.lock().unwrap().is_empty(),
            "stored_row={stored_row}: nothing launched"
        );
        let events = format!("{:?}", db.events(&run).await.unwrap());
        assert!(events.contains(want), "stored_row={stored_row}: {events}");
    }
}

/// A `skip_when` reads a file input as its declared path: the Step whose
/// condition compares it to the path is skipped, and never launched.
/// Kills: a `skip_when` that reads the stored object and so never matches
/// the path an author wrote.
#[tokio::test]
async fn a_skip_when_reads_a_file_input_as_its_path() {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let run = RunId("r-skip".into());
    let step = StepId("read".into());
    file_run(
        &db,
        &run,
        &step,
        json!([{ "name": "notes", "type": "file", "path": "notes/release.md" }]),
        json!([{
            "id": "read",
            "image": "busybox",
            "skip_when": "inputs.notes == 'notes/release.md'"
        }]),
        interp_spec(),
        true,
    )
    .await;

    let exec = Arc::new(RecordingExec::default());
    let sched = Scheduler::new(&*db as &dyn Db, &*clock as &dyn Clock, &*exec, "sched");
    for _ in 0..3 {
        sched.tick(&run).await.unwrap();
    }
    let events = format!("{:?}", db.events(&run).await.unwrap());
    assert!(exec.launches.lock().unwrap().is_empty(), "{events}");
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(
        steps[0].status,
        scarab_engine::StepStatus::Skipped,
        "{events}"
    );
}

#[tokio::test]
async fn post_run_missing_required_param_is_rejected_and_creates_no_run() {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock: Arc<FakeClock> = Arc::new(FakeClock::new(1_000));
    let app = app(db.clone(), clock);

    let resp = post_run(
        &app,
        json!({
            "pipeline": {
                "ir_version": 2,
                "interface": { "inputs": [{ "name": "region", "type": "string" }] },
                "steps": [{ "id": "build", "image": "busybox" }]
            },
            "params": {}
        }),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // No run was created (rejected pre-persist).
    let runs = db.list_runs(100).await.unwrap();
    assert!(runs.is_empty(), "a rejected launch creates no run");
}
