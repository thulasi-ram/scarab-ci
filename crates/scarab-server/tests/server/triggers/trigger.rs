//! In-repo config → run-on-trigger acceptance (ADR-0009, 0010): "commit a file,
//! done." A push whose `.scarab` `on:push` matches starts a run; a push to a ref
//! the trigger filters out does not; no config means no run. Hermetic — a
//! FakeForge serves the in-repo file, InMemoryDb is the store (no network).

use std::sync::Arc;

use scarab_engine::stores::*;
use scarab_engine::{ConcurrencyPolicy, StepStatus};
use scarab_forge::{Event, RepoRef};
use scarab_server::{trigger_run_from_event, trigger_runs_from_event};
use scarab_testkit::{FakeClock, FakeForge, InMemoryDb};

/// Runs one step, but only on a push to `main`.
const CI_YAML: &str = r#"
on:
  push:
    when: "event.branch == 'main'"
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

fn repo() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

fn push(branch: &str) -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        r#ref: format!("refs/heads/{branch}"),
        after: "sha123".into(),
        // A subject + body — the Headline extractor keeps only the first line.
        message: "fix: the login redirect\n\nA longer body explaining the fix.".into(),
        before: String::new(),
        changed_paths: Default::default(),
    }
}

async fn setup() -> (FakeForge, Arc<InMemoryDb>, Arc<FakeClock>) {
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML);
    (
        forge,
        Arc::new(InMemoryDb::new()),
        Arc::new(FakeClock::new(1_000)),
    )
}

#[tokio::test]
async fn push_matching_on_push_starts_a_run() {
    let (forge, db, clock) = setup().await;

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger");
    assert_eq!(runs.len(), 1, "one pipeline matched");
    let run = runs.into_iter().next().unwrap();

    // The run exists and was populated from the compiled config.
    assert!(db.run_status(&run).await.unwrap().is_some());
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].step.0, "build");
    assert_eq!(steps[0].status, StepStatus::Pending);
    // The IR was stored on the run (self-describing).
    assert!(db.run_ir(&run).await.unwrap().is_some());

    // The Headline (ADR-0057) is stamped at creation: a push run's trigger_title
    // is the commit SUBJECT (first line only — the body is dropped), surfaced on
    // the runs list + run detail beside origin/pipeline.
    assert_eq!(
        db.run_trigger_title(&run).await.unwrap().as_deref(),
        Some("fix: the login redirect"),
        "a push run stamps trigger_title = the commit subject, body dropped"
    );
}

#[tokio::test]
async fn run_number_is_per_repo_sequential() {
    let (forge, db, clock) = setup().await;

    // Two matching pushes to acme/app → #1 then #2 (per-repo, monotonic).
    let r1 = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .unwrap()
    .into_iter()
    .next()
    .unwrap();
    let r2 = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .unwrap()
    .into_iter()
    .next()
    .unwrap();
    assert_eq!(db.run_number(&r1).await.unwrap(), Some(1));
    assert_eq!(
        db.run_number(&r2).await.unwrap(),
        Some(2),
        "the same repo numbers runs monotonically"
    );

    // A different repo starts its own sequence at #1 (numbers are per-repo, not
    // global — no cross-tenant volume leak).
    let other = Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "other".into(),
        },
        r#ref: "refs/heads/main".into(),
        after: "sha999".into(),
        message: "init".into(),
        before: String::new(),
        changed_paths: Default::default(),
    };
    let r3 = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &other,
    )
    .await
    .unwrap()
    .into_iter()
    .next()
    .unwrap();
    assert_eq!(
        db.run_number(&r3).await.unwrap(),
        Some(1),
        "a different repo starts its own #1"
    );

    // The number rides the run summary (what the runs-list DTO is built from).
    let summ = db
        .list_runs_for_tenant("acme", "app", &Default::default(), 10)
        .await
        .unwrap();
    assert_eq!(
        summ.iter().find(|s| s.run == r1).unwrap().run_number,
        Some(1),
        "run_number surfaces on the run summary"
    );
}

/// Runs one step on any pull_request (no predicate → always fires).
const CI_YAML_PR: &str = r#"
on:
  pull_request: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

fn pr() -> Event {
    Event::PullRequest {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        number: 42,
        head: "prsha456".into(),
        title: "feat: add the dashboard widget".into(),
        base: "main".into(),
        head_branch: "feat/dashboard-widget".into(),
        fork: false,
    }
}

#[tokio::test]
async fn pull_request_run_stamps_pr_title_headline_and_base() {
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML_PR);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &pr(),
    )
    .await
    .expect("trigger");
    assert_eq!(runs.len(), 1, "the pull_request trigger matched");
    let run = runs.into_iter().next().unwrap();

    // The Headline (ADR-0057): a PR run's trigger_title is the PR TITLE verbatim.
    assert_eq!(
        db.run_trigger_title(&run).await.unwrap().as_deref(),
        Some("feat: add the dashboard widget"),
        "a PR run stamps trigger_title = the PR title"
    );
    // The base branch is a discrete origin fact (origin_pr_base), rendered
    // `base ← head` — NOT folded into the Headline.
    assert_eq!(
        db.run_pr_base(&run).await.unwrap().as_deref(),
        Some("main"),
        "a PR run stamps origin_pr_base = the base ref"
    );
    assert_eq!(
        db.run_pr_head(&run).await.unwrap().as_deref(),
        Some("feat/dashboard-widget"),
        "a PR run stamps origin_pr_head = the head branch"
    );
}

/// A committed `.scarab` authoring slice-4 engine features: a concurrency group
/// and an image-less gate between two executed steps.
const CI_YAML_CONCURRENCY_GATE: &str = r#"
on:
  push: {}
concurrency:
  group: deploy-prod
  policy: cancel-in-progress
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: deploy, image: busybox, command: ["true"], needs: [approve] }
"#;

#[tokio::test]
async fn committed_scarab_authors_concurrency_and_gate() {
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML_CONCURRENCY_GATE);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger");
    assert_eq!(runs.len(), 1, "one pipeline matched");
    let run = runs.into_iter().next().unwrap();

    // Concurrency reached the engine: group + policy are set on the run.
    let (group, policy) = db
        .run_concurrency(&run)
        .await
        .unwrap()
        .expect("run is in a concurrency group");
    // Scoped to the owning repo since 5120335 — a literal author-chosen group
    // name must never collide across tenants.
    assert_eq!(group, "acme/app:deploy-prod");
    assert_eq!(policy, ConcurrencyPolicy::CancelInProgress);

    // The gate reached the engine: `approve` is a durable suspend point, the
    // other two are ordinary executed steps.
    let steps = db.steps_of_run(&run).await.unwrap();
    let approve = steps.iter().find(|s| s.step.0 == "approve").unwrap();
    assert!(approve.is_gate(), "approve should be a gate step");
    assert_eq!(approve.gate_kind.as_deref(), Some("manual"));
    assert!(
        steps
            .iter()
            .find(|s| s.step.0 == "build")
            .unwrap()
            .gate_kind
            .is_none(),
        "build is an ordinary step"
    );
}

/// A deploy pipeline (one with an `environment:` target) opts out of newest-wins
/// auto-cancel: a second run on the same ref does not supersede the first. A
/// plain CI pipeline on the same ref does supersede its predecessor.
#[tokio::test]
async fn deploy_pipeline_opts_out_of_supersede() {
    let deploy_forge = FakeForge::new().with_file(
        ".scarab/deploy.yaml",
        "on: { push: {} }\nenvironment: prod\nsteps: [{ id: ship, image: busybox }]",
    );
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let first = trigger_run_from_event(
        &deploy_forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger")
    .pop()
    .expect("first deploy run");
    clock.advance(1_000); // a strictly-later creation time for the second run
    let second = trigger_run_from_event(
        &deploy_forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger")
    .pop()
    .expect("second deploy run");
    assert!(
        db.superseded_by(&second).await.unwrap().is_empty(),
        "a newer deploy must not supersede the older one"
    );
    assert!(db.superseded_by(&first).await.unwrap().is_empty());

    // Contrast: a plain CI pipeline does supersede its predecessor on the ref.
    let ci_forge = FakeForge::new().with_file(
        ".scarab/ci.yaml",
        "on: { push: {} }\nsteps: [{ id: build, image: busybox }]",
    );
    let cdb = Arc::new(InMemoryDb::new());
    let cclock = Arc::new(FakeClock::new(1_000));
    let older = trigger_run_from_event(
        &ci_forge,
        cdb.as_ref(),
        cclock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger")
    .pop()
    .unwrap();
    cclock.advance(1_000);
    let newer = trigger_run_from_event(
        &ci_forge,
        cdb.as_ref(),
        cclock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger")
    .pop()
    .unwrap();
    assert_eq!(
        cdb.superseded_by(&newer).await.unwrap(),
        vec![older],
        "a newer CI run supersedes the older on the same ref"
    );
}

/// Step-level `when:` guards are applied at run creation (ADR-0009, 0033): a
/// guarded-off step is kept in the DAG but marked Skipped (not removed), so the
/// full graph — and thus transitive skip — is preserved.
#[tokio::test]
async fn step_when_guards_are_applied_when_the_run_is_created() {
    use scarab_engine::StepStatus;
    const CI: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox }
  - { id: deploy, image: busybox, needs: [build], when: "event.branch == 'main'" }
"#;
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    // Push to main: the guarded deploy step is included and Pending.
    let run = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger")
    .pop()
    .unwrap();
    let deploy = db
        .steps_of_run(&run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == "deploy");
    assert_eq!(
        deploy.map(|s| s.status),
        Some(StepStatus::Pending),
        "deploy runs on main"
    );

    // Push to a feature branch: the guard fails, so deploy is present but Skipped.
    let run = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("feature"),
    )
    .await
    .expect("trigger")
    .pop()
    .unwrap();
    let deploy = db
        .steps_of_run(&run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == "deploy");
    assert_eq!(
        deploy.map(|s| s.status),
        Some(StepStatus::Skipped),
        "deploy skipped off main"
    );
}

/// A push Run takes its inputs' defaults, as a dispatch and a cron Run do
/// (flow audit 0.14.0 M4): they are stored as the Run's launch parameters,
/// and a library Step's `when:` and `registry_auth:` reading an input the
/// caller binds to one are decided with the default. Before the fix this
/// push started no Run. An input with no default stays unset.
#[tokio::test]
async fn a_push_run_takes_its_inputs_defaults() {
    use scarab_engine::StepStatus;
    const CI: &str = r#"
on:
  push: {}
  manual: {}
interface:
  inputs:
    - { name: ship, type: boolean, required: false, default: "false" }
    - { name: replicas, type: number, required: false, default: 2 }
    - { name: version, type: string }
steps:
  - { id: build, image: busybox }
  - id: release
    invoke: file:.scarab/lib/ship.yaml
    needs: [build]
    with: { push: "${{ inputs.ship }}" }
"#;
    const SHIP: &str = r#"
kind: library
interface:
  inputs:
    - { name: push, type: boolean, required: false, default: true }
steps:
  - { id: push, image: busybox, command: ["true"], when: inputs.push }
  - { id: image, image: busybox, command: ["true"], registry_auth: "${{ inputs.push }}" }
"#;
    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", CI)
        .with_file(".scarab/lib/ship.yaml", SHIP);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let run = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger")
    .pop()
    .expect("the push starts a Run");
    let params = db.run_params(&run).await.unwrap();
    assert_eq!(
        serde_json::to_value(&params).unwrap(),
        serde_json::json!({ "ship": false, "replicas": 2 }),
        "the defaults, typed; `version` has none"
    );
    let steps = db.steps_of_run(&run).await.unwrap();
    let pushed: Vec<_> = steps
        .iter()
        .filter(|s| s.step.0.ends_with("/push"))
        .map(|s| (s.step.0.clone(), s.status))
        .collect();
    assert_eq!(pushed.len(), 1, "{pushed:?}");
    assert_eq!(pushed[0].1, StepStatus::Skipped, "{pushed:?}");
    // `registry_auth: ${{ inputs.push }}` is decided with the default:
    // the Step does not ask for the registry credential.
    let ir: scarab_pipeline::PipelineIr =
        serde_json::from_value(db.run_ir(&run).await.unwrap().expect("stored IR")).unwrap();
    let image = ir
        .steps
        .iter()
        .find(|s| s.id.ends_with("/image"))
        .expect("the library's image Step");
    assert_eq!(
        image.registry_auth,
        scarab_pipeline::RegistryAuth::Fixed(false),
        "{image:?}"
    );
}

/// A push Run's inputs are their defaults, and a Step's `when:` in the
/// Pipeline file reads them. Before, `inputs` was not bound there and the
/// push started no Run.
#[tokio::test]
async fn a_push_runs_top_level_when_reads_the_inputs_defaults() {
    use scarab_engine::StepStatus;
    const CI: &str = r#"
on: { push: {} }
interface:
  inputs:
    - { name: extra_version, type: string, required: false, default: "" }
steps:
  - { id: build, image: busybox }
  - { id: extra, image: busybox, needs: [build], when: "inputs.extra_version != ''" }
  - { id: plain, image: busybox, needs: [build], when: "inputs.extra_version == ''" }
"#;
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let run = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger")
    .pop()
    .expect("the push starts a Run");
    let steps = db.steps_of_run(&run).await.unwrap();
    let status = |id: &str| steps.iter().find(|s| s.step.0 == id).unwrap().status;
    assert_eq!(status("extra"), StepStatus::Skipped);
    assert_ne!(status("plain"), StepStatus::Skipped);
}

/// A `when:`-excluded step's `Pending → Skipped` at run creation and its
/// journal entry are ONE commit (git-bug 586187a; review fit-F10). They were
/// a CAS then a separate append: a crash between left a Skipped step no
/// `StepTransitioned` explains. The crash is constructed by refusing that
/// journal write.
#[tokio::test]
async fn a_when_excluded_skip_and_its_journal_entry_are_one_commit() {
    use scarab_engine::{EventPayload, StepStatus};
    const CI: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox }
  - { id: deploy, image: busybox, needs: [build], when: "event.branch == 'main'" }
"#;
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    db.fail_next_event_append(|p| {
        matches!(
            p,
            EventPayload::StepTransitioned {
                to: StepStatus::Skipped,
                ..
            }
        )
    });
    let created = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("feature"),
    )
    .await;
    assert!(created.is_err(), "the crash was injected");
    assert!(!db.event_append_failure_armed());
    for run in db.list_runs(100).await.unwrap() {
        let events = db.events(&run.run).await.unwrap();
        for s in db.steps_of_run(&run.run).await.unwrap() {
            if s.status != StepStatus::Skipped {
                continue;
            }
            assert!(
                events.iter().any(|e| matches!(&e.kind,
                    EventPayload::StepTransitioned { step, to: StepStatus::Skipped, .. }
                        if *step == s.step)),
                "step `{}` is Skipped with no journal entry explaining it",
                s.step.0
            );
        }
    }
}

/// Transitive skip (ADR-0033): a `when:`-guarded-off step and every descendant
/// that (only) depended on it are skipped, and the run still succeeds.
#[tokio::test]
async fn when_false_step_transitively_skips_descendants_and_run_succeeds() {
    use scarab_engine::{Clock, Scheduler, StepStatus};
    use scarab_testkit::FakeExecutor;
    const CI: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: deploy, image: busybox, command: ["true"], needs: [build], when: "event.branch == 'main'" }
  - { id: notify, image: busybox, command: ["true"], needs: [deploy] }
"#;
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", CI);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let run = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("feature"),
    )
    .await
    .expect("trigger")
    .pop()
    .unwrap();

    // Drive to terminal.
    let exec = FakeExecutor::new();
    for _ in 0..10 {
        exec.script_outcome(scarab_engine::ports::ExecState::Succeeded);
    }
    let sched = Scheduler::new(db.as_ref(), clock.as_ref() as &dyn Clock, &exec, "sched");
    for _ in 0..10 {
        sched.tick(&run).await.unwrap();
        if db.run_status(&run).await.unwrap().unwrap().is_terminal() {
            break;
        }
    }

    assert_eq!(
        db_steps_status(&db, &run, "build").await,
        StepStatus::Succeeded,
        "build ran"
    );
    assert_eq!(
        db_steps_status(&db, &run, "deploy").await,
        StepStatus::Skipped,
        "deploy guarded off"
    );
    assert_eq!(
        db_steps_status(&db, &run, "notify").await,
        StepStatus::Skipped,
        "notify transitively skipped"
    );
    assert_eq!(
        db.run_status(&run).await.unwrap().unwrap(),
        scarab_engine::RunStatus::Succeeded,
        "a run with only skips (no failures) succeeds"
    );
}

async fn db_steps_status(
    db: &InMemoryDb,
    run: &scarab_engine::RunId,
    id: &str,
) -> scarab_engine::StepStatus {
    db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == id)
        .unwrap()
        .status
}

#[tokio::test]
async fn push_to_non_matching_ref_starts_no_run() {
    let (forge, db, clock) = setup().await;

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("dev"),
    )
    .await
    .expect("trigger");
    assert!(
        runs.is_empty(),
        "push to dev is filtered out by the on:push when"
    );
    assert!(db.active_runs().await.unwrap().is_empty());
}

#[tokio::test]
async fn no_in_repo_config_starts_no_run() {
    // FakeForge with no seeded file → empty `.scarab/` listing → no run.
    let forge = FakeForge::new();
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger");
    assert!(runs.is_empty(), "no .scarab config → nothing to run");
}

/// Multiple pipelines under `.scarab/` each start their own run on a matching
/// trigger; a pipeline whose `on:` doesn't match is skipped.
#[tokio::test]
async fn multiple_pipelines_each_start_a_run() {
    let forge = FakeForge::new()
        .with_file(
            ".scarab/ci.yaml",
            "on: { push: {} }\nsteps: [{ id: build, image: busybox }]",
        )
        .with_file(
            ".scarab/nightly.yaml",
            "on: { push: {} }\nsteps: [{ id: bench, image: busybox }]",
        )
        // A deploy pipeline gated to tags — a push must NOT start it.
        .with_file(
            ".scarab/deploy.yaml",
            "on: { tag: {} }\nsteps: [{ id: ship, image: busybox }]",
        )
        // A non-YAML file in the directory is ignored, not compiled.
        .with_file(".scarab/README.md", "# pipelines");
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger");
    assert_eq!(
        runs.len(),
        2,
        "ci + nightly match the push; deploy (tag) does not"
    );

    // Collect the single step id of each started run to confirm which pipelines ran.
    let mut ran: Vec<String> = Vec::new();
    for run in &runs {
        let steps = db.steps_of_run(run).await.unwrap();
        ran.push(steps[0].step.0.clone());
    }
    ran.sort();
    assert_eq!(ran, vec!["bench".to_string(), "build".to_string()]);
}

/// ADR-0038: a top-level pipeline that `invoke:`s a library under `.scarab/lib/`
/// has the library's steps inlined into its persisted DAG — id-namespaced by the
/// invoke-step id, with `needs` rewritten across the seam. The server pre-fetches
/// the library source at the caller's ref and hands it to the pure compiler.
#[tokio::test]
async fn invoke_inlines_library_into_the_persisted_dag() {
    let caller = r#"
on: { push: {} }
steps:
  - { id: checkout, image: busybox }
  - { id: ci, invoke: file:.scarab/lib/ci.yaml, needs: [checkout] }
  - { id: publish, image: busybox, needs: [ci] }
"#;
    let library = r#"
kind: library
steps:
  - { id: build, image: rust }
  - { id: test, image: rust, needs: [build] }
"#;
    let forge = FakeForge::new()
        .with_file(".scarab/main.yaml", caller)
        .with_file(".scarab/lib/ci.yaml", library);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger");
    assert_eq!(runs.len(), 1, "only the top-level pipeline is triggered");
    let run = runs.into_iter().next().unwrap();

    let mut ids: Vec<String> = db
        .steps_of_run(&run)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.step.0)
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec![
            "checkout".to_string(),
            "ci/build".to_string(),
            "ci/test".to_string(),
            "publish".to_string(),
        ],
        "the library's steps are inlined and namespaced; no `ci` invoke step survives"
    );

    // The persisted IR (self-describing) carries the flattened DAG with a valid
    // seam: `ci/build` inherits `checkout`, `publish` depends on the leaf `ci/test`.
    let ir: scarab_pipeline::PipelineIr =
        serde_json::from_value(db.run_ir(&run).await.unwrap().expect("ir persisted")).unwrap();
    let build = ir.steps.iter().find(|s| s.id == "ci/build").unwrap();
    assert_eq!(build.needs.0, vec!["checkout".to_string()]);
    let publish = ir.steps.iter().find(|s| s.id == "publish").unwrap();
    assert_eq!(publish.needs.0, vec!["ci/test".to_string()]);
}

/// ADR-0038: a Library pipeline lives under `.scarab/lib/` — referenced, never
/// triggered. Even carrying a matching `on:`, a file below `.scarab/` is not a
/// top-level pipeline: trigger discovery is flat (direct children of `.scarab/`).
#[tokio::test]
async fn a_library_under_scarab_lib_is_not_triggered() {
    let library_with_trigger = r#"
on: { push: {} }
steps:
  - { id: build, image: busybox }
"#;
    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", CI_YAML)
        .with_file(".scarab/lib/deploy.yaml", library_with_trigger);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger");
    assert_eq!(
        runs.len(),
        1,
        "only `.scarab/ci.yaml` triggers; the lib file does not"
    );
    let run = runs.into_iter().next().unwrap();
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(
        steps[0].step.0, "build",
        "the run is ci.yaml's, not the lib's"
    );
}

/// ADR-0076 §2: a file marked `kind: library` is never triggered, even directly
/// under `.scarab/`; discovery skips it instead of failing the delivery on it.
#[tokio::test]
async fn a_file_marked_as_a_library_is_not_triggered() {
    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", CI_YAML)
        .with_file(
            ".scarab/shared.yaml",
            "kind: library\nsteps:\n  - { id: lib, image: busybox }\n",
        );
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("a library file does not fail the delivery");
    assert_eq!(runs.len(), 1, "only `.scarab/ci.yaml` triggers");
    let steps = db.steps_of_run(&runs[0]).await.unwrap();
    assert_eq!(steps[0].step.0, "build", "the run is ci.yaml's");
}

/// ADR-0038 (nesting): a library that itself `invoke:`s another library is
/// fetched *transitively* by the trigger path and inlined to full depth, ids
/// namespacing at each level (`deploy/db/migrate`).
#[tokio::test]
async fn nested_invoke_is_fetched_transitively_and_inlined() {
    let caller = r#"
on: { push: {} }
steps:
  - { id: deploy, invoke: file:.scarab/lib/deploy.yaml }
"#;
    let deploy_lib = r#"
kind: library
steps:
  - { id: db, invoke: file:.scarab/lib/db.yaml }
  - { id: app, image: busybox, needs: [db] }
"#;
    let db_lib = r#"
kind: library
steps:
  - { id: migrate, image: postgres }
"#;
    let forge = FakeForge::new()
        .with_file(".scarab/main.yaml", caller)
        .with_file(".scarab/lib/deploy.yaml", deploy_lib)
        .with_file(".scarab/lib/db.yaml", db_lib);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));

    let runs = trigger_run_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        scarab_server::AdmissionPorts::governance(None),
        &push("main"),
    )
    .await
    .expect("trigger");
    assert_eq!(runs.len(), 1);
    let run = runs.into_iter().next().unwrap();

    let mut ids: Vec<String> = db
        .steps_of_run(&run)
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.step.0)
        .collect();
    ids.sort();
    assert_eq!(
        ids,
        vec!["deploy/app".to_string(), "deploy/db/migrate".to_string()],
        "the two-level nesting is inlined and deeply namespaced"
    );
}

/// A Check lane whose status another Pipeline file posts too is refused,
/// whatever the other file's state: its name has a space around it, which
/// the status does not, or it does not compile and its refusal posts there.
/// A library posts nothing, so its name takes no status.
#[tokio::test]
async fn a_lane_another_file_posts_the_status_of_is_refused() {
    let named = |name: &str| {
        format!(
            "name: \"{name}\"\non: {{ push: {{}} }}\nsteps:\n  - {{ id: lint, image: busybox }}\n"
        )
    };
    for (case, twin, refused) in [
        ("a trailing space", named("ci/advisory "), true),
        (
            "does not compile",
            named("ci/advisory").replace("image:", "needs: [nowhere], image:"),
            true,
        ),
        (
            "a library",
            named("ci/advisory").replace("on: { push: {} }", "kind: library"),
            false,
        ),
        ("another name", named("ci/other"), false),
    ] {
        let forge = FakeForge::new()
            .with_file(
                ".scarab/ci.yaml",
                "on: { push: {} }\nsteps:\n  \
                 - { id: scan, image: busybox, check_lane: advisory }\n",
            )
            .with_file(".scarab/twin.yaml", twin);
        let outcome = trigger_runs_from_event(
            &forge,
            &InMemoryDb::new(),
            &FakeClock::new(1_000),
            scarab_server::AdmissionPorts::governance(None),
            &push("main"),
        )
        .await
        .expect(case);
        let taken = outcome
            .refused
            .iter()
            .any(|r| r.pipeline == ".scarab/ci.yaml" && r.reason.contains("`scarab/ci/advisory`"));
        assert_eq!(taken, refused, "{case}: {:?}", outcome.refused);
    }
}
