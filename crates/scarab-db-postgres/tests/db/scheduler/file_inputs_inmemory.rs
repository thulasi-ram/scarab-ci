//! A Run's file inputs at launch (ADR 0096 §4, §5), over the in-memory
//! store with a fake executor that records each launched spec: a Step
//! written in the Pipeline file receives the Run-level root at the declared
//! path, a Library Step only the root its own `with:` binds, a Retry gets the
//! same root, a placement with no stored row fails the Step, and a Run with a
//! file input saves no Cache.

use std::collections::BTreeMap;
use std::sync::Arc;

use scarab_engine::ports::{ExecHandle, ExecState, FailureClass, RunFileRoot};
use scarab_engine::stores::*;
use scarab_engine::{
    CacheSaves, FailureKind, FileInputRoot, RunId, RunStatus, Scheduler, StepId, StepSpec,
    StepStatus, Timestamp,
};
use scarab_pipeline::{Binding, FilePlacement, Scope, ScopeInputs};
use scarab_testkit::{FakeClock, FakeExecutor, InMemoryDb};

const PATH: &str = "notes/release.md";
/// Where a Library binds `notes` in [`library_bound`].
const LIB_PATH: &str = "docs/in.md";

fn spec(scope: Option<Scope>) -> StepSpec {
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
        scope,
        check_lane: None,
        allow_failure: None,
    }
}

fn scope(inputs: ScopeInputs) -> Scope {
    Scope {
        inputs,
        outputs: BTreeMap::new(),
        matrix: BTreeMap::new(),
        caller: None,
        run_steps: BTreeMap::new(),
        run_lists: BTreeMap::new(),
    }
}

fn exit(code: i32) -> ExecState {
    ExecState::Failed {
        exit_code: Some(code),
        class: FailureClass::Step,
        cause: None,
    }
}

/// A Library Step's scope whose input `doc` is bound to the Run's file
/// input `notes` at [`LIB_PATH`].
fn library_bound() -> Scope {
    scope(ScopeInputs::Bound(BTreeMap::from([(
        "doc".to_string(),
        Binding::file(FilePlacement::new("notes", LIB_PATH, None)),
    )])))
}

/// A Run whose Pipeline declares the file input `notes` at [`PATH`], with
/// `steps` (no needs) and, when `root` is given, its stored row at [`PATH`].
async fn seed(db: &InMemoryDb, run: &RunId, steps: &[(&str, StepSpec)], root: Option<&str>) {
    let rows: Vec<(&str, &str)> = root.map(|r| (PATH, r)).into_iter().collect();
    seed_rows(db, run, steps, &rows).await;
}

/// [`seed`], with a stored row of `notes` for each `(path, root)`.
async fn seed_rows(
    db: &InMemoryDb,
    run: &RunId,
    steps: &[(&str, StepSpec)],
    rows: &[(&str, &str)],
) {
    db.create_run(run, 2, 1, Timestamp(0)).await.unwrap();
    db.set_run_scheduling(run, "acme/web", 0).await.unwrap();
    db.store_run_ir(
        run,
        &serde_json::json!({
            "ir_version": 2,
            "interface": { "inputs": [{ "name": "notes", "type": "file", "path": PATH }] },
            "steps": [],
        }),
    )
    .await
    .unwrap();
    if !rows.is_empty() {
        let rows: Vec<RunFileRoot> = rows
            .iter()
            .map(|(path, root)| RunFileRoot {
                param: "notes".into(),
                path: (*path).into(),
                root: (*root).into(),
                upload_id: Some("up-1".into()),
                from_run: None,
            })
            .collect();
        db.insert_run_file_roots(run, &rows, Timestamp(0))
            .await
            .unwrap();
    }
    for (step, spec) in steps {
        db.create_step_run(run, &StepId((*step).into()), Some(spec), &[], Timestamp(0))
            .await
            .unwrap();
    }
}

async fn ticks(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor, run: &RunId, n: usize) {
    let sched = Scheduler::new(db, clock, exec, "sched");
    for _ in 0..n {
        sched.tick(run).await.expect("tick");
    }
}

fn launched(exec: &FakeExecutor, run: &str, step: &str, attempt: &str) -> Option<StepSpec> {
    exec.launched_spec(&ExecHandle(format!("fake://{run}/{step}/{attempt}")))
}

fn the_file(root: &str) -> Vec<FileInputRoot> {
    vec![FileInputRoot {
        path: PATH.into(),
        root: root.into(),
    }]
}

/// Each Step receives only the roots its scope places. A Step with no
/// scope and a Step whose scope reads the Run's inputs (a Pipeline-file Step
/// that reads an invoke's output has one) get the root at the declared path;
/// a Library Step whose `with:` binds `notes` gets the root at the
/// Library's path; a Library Step that binds no file gets none. The roots
/// ride `run_file_roots` only, never `workspace_inputs`.
///
/// Mutations killed: test `scope.is_none()` instead of `reads_run_inputs`
/// (the scoped Step gets nothing); fill every Step with every row (a
/// Pipeline Step finds a stray `docs/in.md`, the unbound Library Step gets a
/// file); match rows by input alone, not by input and path (the bound
/// Library Step gets the Pipeline's root); push a root into
/// `workspace_inputs`.
#[tokio::test]
async fn each_step_receives_only_the_roots_its_scope_places() {
    let db = InMemoryDb::new();
    let run = RunId("run-files".into());
    seed_rows(
        &db,
        &run,
        &[
            ("plain", spec(None)),
            ("scoped", spec(Some(scope(ScopeInputs::Run)))),
            ("lib-bound", spec(Some(library_bound()))),
            (
                "lib-unbound",
                spec(Some(scope(ScopeInputs::Bound(BTreeMap::new())))),
            ),
        ],
        &[(PATH, "root-p"), (LIB_PATH, "root-l")],
    )
    .await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    for _ in 0..4 {
        exec.script_outcome(ExecState::Succeeded);
    }
    ticks(&db, &clock, &exec, &run, 10).await;
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    for step in ["plain", "scoped"] {
        let spec = launched(&exec, "run-files", step, "a1").expect("launched");
        assert_eq!(spec.run_file_roots, the_file("root-p"), "{step}");
        assert!(spec.workspace_inputs.is_empty(), "{step}");
    }
    let bound = launched(&exec, "run-files", "lib-bound", "a1").expect("launched");
    assert_eq!(
        bound.run_file_roots,
        [FileInputRoot {
            path: LIB_PATH.into(),
            root: "root-l".into(),
        }]
    );
    assert!(bound.workspace_inputs.is_empty());
    let unbound = launched(&exec, "run-files", "lib-unbound", "a1").expect("launched");
    assert!(
        unbound.run_file_roots.is_empty(),
        "a Library Step that binds no file receives none: {:?}",
        unbound.run_file_roots
    );
}

/// A Retry launches a fresh Attempt, which re-reads the stored row and gets
/// the same root as the first; so does a Rerun after it. Neither stores the
/// file again.
/// Kills: a Rerun or Retry that makes a new Run, a new fence or a new row.
#[tokio::test]
async fn a_retry_receives_the_same_root() {
    let db = InMemoryDb::new();
    let run = RunId("run-retry".into());
    seed(&db, &run, &[("read", spec(None))], Some("root-notes")).await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    exec.script_outcome(exit(1));
    ticks(&db, &clock, &exec, &run, 6).await;
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));

    scarab_engine::retry_step(&db, &clock, &run, &StepId("read".into()), None)
        .await
        .expect("a failed step can be retried");
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 6).await;
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    scarab_engine::rerun_step(&db, &clock, &run, &StepId("read".into()), None)
        .await
        .expect("a finished step can be rerun");
    exec.script_outcome(ExecState::Succeeded);
    ticks(&db, &clock, &exec, &run, 6).await;
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    let first = launched(&exec, "run-retry", "read", "a1").expect("a1 launched");
    let retry = launched(&exec, "run-retry", "read", "a2").expect("a2 launched");
    let rerun = launched(&exec, "run-retry", "read", "a3").expect("a3 launched");
    assert_eq!(first.run_file_roots, the_file("root-notes"));
    assert_eq!(retry.run_file_roots, first.run_file_roots);
    assert_eq!(rerun.run_file_roots, first.run_file_roots);
    assert_eq!(db.run_file_roots(&run).await.unwrap().len(), 1);
}

/// A Pipeline that declares a file input whose row was never stored fails
/// the Step as `Config` before anything launches: running it without the
/// file would be a wrong answer, not an error.
#[tokio::test]
async fn a_declared_file_input_with_no_stored_row_fails_the_step() {
    let db = InMemoryDb::new();
    let run = RunId("run-missing".into());
    seed(&db, &run, &[("read", spec(None))], None).await;
    let (clock, exec) = (FakeClock::new(1_000), FakeExecutor::new());
    ticks(&db, &clock, &exec, &run, 4).await;

    assert!(launched(&exec, "run-missing", "read", "a1").is_none());
    let step = db.steps_of_run(&run).await.unwrap().remove(0);
    assert_eq!(step.status, StepStatus::Failed);
    let last = step.attempts.last().unwrap();
    assert_eq!(last.failure, Some(FailureKind::Config));
    assert!(
        last.failure_detail
            .as_deref()
            .unwrap_or_default()
            .contains("the Run's file input `notes` was not stored"),
        "{:?}",
        last.failure_detail
    );

    // A Library Step whose placement was not stored fails the same way,
    // though the Pipeline's own row is there.
    let run = RunId("run-missing-lib".into());
    seed(
        &db,
        &run,
        &[("lib-bound", spec(Some(library_bound())))],
        Some("root-p"),
    )
    .await;
    ticks(&db, &clock, &exec, &run, 4).await;

    assert!(launched(&exec, "run-missing-lib", "lib-bound", "a1").is_none());
    let step = db.steps_of_run(&run).await.unwrap().remove(0);
    assert_eq!(step.status, StepStatus::Failed);
    let last = step.attempts.last().unwrap();
    assert_eq!(last.failure, Some(FailureKind::Config));
    assert!(
        last.failure_detail
            .as_deref()
            .unwrap_or_default()
            .contains("was not stored at `docs/in.md`"),
        "{:?}",
        last.failure_detail
    );
}

/// The `build` Step reports a Cache save of `node_modules` under `key`.
fn saving(key: &str) -> FakeExecutor {
    let exec = FakeExecutor::new();
    exec.set_cache_saves(
        "build",
        CacheSaves {
            key: key.into(),
            roots: BTreeMap::from([("node_modules".to_string(), "tree-saved".to_string())]),
        },
    );
    exec.script_outcome(ExecState::Succeeded);
    exec
}

/// A Run with a file input restores Caches but saves none (ADR 0096 §5):
/// the same save reported by a Run without a file is recorded, so the
/// missing row is the rule working, not a save that never happened.
#[tokio::test]
async fn a_run_with_a_file_input_records_no_cache_save() {
    let db = InMemoryDb::new();
    let clock = FakeClock::new(1_000);

    let with_file = RunId("run-file".into());
    seed(
        &db,
        &with_file,
        &[("build", spec(None))],
        Some("root-notes"),
    )
    .await;
    let exec = saving("key-file");
    ticks(&db, &clock, &exec, &with_file, 6).await;
    assert_eq!(
        db.run_status(&with_file).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    assert!(
        db.cache_lookup("acme/web", "key-file")
            .await
            .unwrap()
            .is_empty(),
        "a Run with a file input saves no Cache"
    );

    let without = RunId("run-plain".into());
    db.create_run(&without, 1, 1, Timestamp(0)).await.unwrap();
    db.set_run_scheduling(&without, "acme/web", 0)
        .await
        .unwrap();
    db.create_step_run(
        &without,
        &StepId("build".into()),
        Some(&spec(None)),
        &[],
        Timestamp(0),
    )
    .await
    .unwrap();
    let exec = saving("key-plain");
    ticks(&db, &clock, &exec, &without, 6).await;
    assert_eq!(
        db.cache_lookup("acme/web", "key-plain").await.unwrap(),
        vec![("node_modules".to_string(), "tree-saved".to_string())],
        "the same save from a Run without a file is recorded"
    );
}

/// The no-save check fails closed: when the Run's file inputs cannot be
/// read at settle, no Cache is saved, even for a Run that has none. The
/// read fails after the launch (which reads the rows too) and before the
/// settle.
#[tokio::test]
async fn a_failed_read_of_the_runs_file_inputs_records_no_cache_save() {
    let db = Arc::new(InMemoryDb::new());
    let run = RunId("run-blip".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.set_run_scheduling(&run, "acme/web", 0).await.unwrap();
    db.create_step_run(
        &run,
        &StepId("build".into()),
        Some(&spec(None)),
        &[],
        Timestamp(0),
    )
    .await
    .unwrap();
    let exec = saving("key-blip");
    let armed = db.clone();
    exec.during_next_launch(Box::new(move || {
        Box::pin(async move { armed.fail_next_run_file_roots() })
    }));
    let clock = FakeClock::new(1_000);
    ticks(&db, &clock, &exec, &run, 6).await;

    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded),
        "a failed read never fails the Step"
    );
    assert!(
        db.cache_lookup("acme/web", "key-blip")
            .await
            .unwrap()
            .is_empty(),
        "no save when the Run's file inputs could not be read"
    );
}
