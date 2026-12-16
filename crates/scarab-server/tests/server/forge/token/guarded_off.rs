//! ADR 0093, git-bug bb19af6: a Step its own `when:` leaves out of a Run
//! (guarded off) is not checked for the event fields it reads. Run creation
//! refuses only for what a Step that can run, or the concurrency group,
//! reads.
//!
//! Real admission; in-memory Db and forge.

use scarab_engine::stores::*;
use scarab_engine::{RunId, StepStatus};
use scarab_forge::{Event, RepoRef};
use scarab_server::{trigger_runs_from_event, AdmissionPorts, TriggerOutcome};
use scarab_testkit::{FakeClock, FakeForge, InMemoryDb};

const SHA: &str = "1234567890abcdef1234567890abcdef12345678";

fn repo() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    }
}

fn push() -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        r#ref: "refs/heads/main".into(),
        after: SHA.into(),
        message: "ship it".into(),
        before: String::new(),
        changed_paths: Default::default(),
    }
}

/// A pull request from the repository itself: its event has no `branch`.
fn pull_request() -> Event {
    Event::PullRequest {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        number: 7,
        head: SHA.into(),
        title: "fix".into(),
        base: "main".into(),
        head_branch: "feature".into(),
        fork: false,
    }
}

async fn trigger(files: &[(&str, &str)], event: &Event) -> (InMemoryDb, TriggerOutcome) {
    let forge = files
        .iter()
        .fold(FakeForge::new(), |f, (path, yaml)| {
            f.with_file(*path, *yaml)
        })
        .with_commit("refs/heads/main", SHA);
    let db = InMemoryDb::new();
    let out = trigger_runs_from_event(
        &forge,
        &db,
        &FakeClock::new(1_000),
        AdmissionPorts::default(),
        event,
    )
    .await
    .unwrap();
    (db, out)
}

fn refused_reason(out: &TriggerOutcome) -> String {
    assert!(out.runs.is_empty(), "expected no Run: {:?}", out.runs);
    assert_eq!(out.refused.len(), 1, "{:?}", out.refused);
    out.refused[0].reason.clone()
}

fn the_run(out: &TriggerOutcome) -> RunId {
    assert_eq!(out.runs.len(), 1, "{:?}", out.refused);
    out.runs[0].clone()
}

async fn status(db: &InMemoryDb, run: &RunId, step: &str) -> StepStatus {
    db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == step)
        .unwrap_or_else(|| panic!("no step `{step}`"))
        .status
}

const MISSING_BRANCH: &str = "the Pipeline reads `${{ event.branch }}`, which a `pull_request` \
                              trigger does not have";

/// The report of bb19af6.
const REPRO: &str = r#"
name: image
on: { push: {}, pull_request: {}, manual: {} }
steps:
  - id: meta
    when: "event.kind != 'pull_request'"
    image: alpine:3.20
    env: [[BRANCH, "${{ event.branch }}"]]
    command: [sh, -c, "echo $BRANCH"]
  - id: check
    when: "event.kind == 'pull_request'"
    image: alpine:3.20
    command: [sh, -c, "echo build only"]
  - id: publish
    needs: [meta]
    when: "event.kind != 'pull_request'"
    image: alpine:3.20
    command: [sh, -c, "echo push"]
"#;

/// On a pull request `meta` is guarded off, so its read of `event.branch`
/// refuses nothing and it starts Skipped; on a push `check` is.
/// Kills: the event field check counting a Step that never runs.
#[tokio::test]
async fn the_report_admits_on_pull_request_and_on_push() {
    let (db, out) = trigger(&[(".scarab/image.yaml", REPRO)], &pull_request()).await;
    let run = the_run(&out);
    assert_eq!(status(&db, &run, "meta").await, StepStatus::Skipped);
    assert_eq!(status(&db, &run, "check").await, StepStatus::Pending);
    let facts = db.run_event_facts(&run).await.unwrap();
    assert!(facts.get("branch").is_none(), "{facts:?}");

    let (db, out) = trigger(&[(".scarab/image.yaml", REPRO)], &push()).await;
    let run = the_run(&out);
    assert_eq!(status(&db, &run, "meta").await, StepStatus::Pending);
    assert_eq!(status(&db, &run, "check").await, StepStatus::Skipped);
    assert_eq!(db.run_event_facts(&run).await.unwrap()["branch"], "main");
}

/// Without the `when:` on `meta` it runs on a pull request, so the Run is
/// refused as before.
#[tokio::test]
async fn without_the_when_the_read_refuses_the_pull_request() {
    let yaml = REPRO.replacen(
        "    when: \"event.kind != 'pull_request'\"\n    image: alpine:3.20\n    env:",
        "    image: alpine:3.20\n    env:",
        1,
    );
    assert_ne!(yaml, REPRO);
    let (_, out) = trigger(&[(".scarab/image.yaml", &yaml)], &pull_request()).await;
    let reason = refused_reason(&out);
    assert!(reason.contains(MISSING_BRANCH), "{reason}");
}

/// The concurrency group is not a Step: it renders for every Run, so its
/// read of `event.branch` refuses a pull request whatever is guarded off.
#[tokio::test]
async fn a_concurrency_group_read_refuses_whatever_is_guarded_off() {
    let yaml = format!("concurrency: {{ group: \"ci-${{{{ event.branch }}}}\" }}\n{REPRO}");
    let (_, out) = trigger(&[(".scarab/image.yaml", &yaml)], &pull_request()).await;
    let reason = refused_reason(&out);
    assert!(reason.contains(MISSING_BRANCH), "{reason}");
}

/// An invoke Step guarded off takes every Step of its library with it, so
/// its `with:` read of `event.branch` refuses nothing.
#[tokio::test]
async fn a_guarded_off_invoke_steps_with_is_not_checked() {
    const CI: &str = r#"
on: { push: {}, pull_request: {} }
steps:
  - { id: test, image: busybox, command: ["true"] }
  - id: release
    when: "event.kind != 'pull_request'"
    invoke: file:.scarab/lib/tag.yaml
    with: { branch: "${{ event.branch }}" }
"#;
    const LIB: &str = r#"
kind: library
interface:
  inputs:
    - { name: branch, type: string }
steps:
  - { id: tag, image: busybox, command: ["true"], env: [[BRANCH, "${{ inputs.branch }}"]] }
"#;
    let files = [(".scarab/ci.yaml", CI), (".scarab/lib/tag.yaml", LIB)];
    let (db, out) = trigger(&files, &pull_request()).await;
    let run = the_run(&out);
    assert_eq!(status(&db, &run, "release/tag").await, StepStatus::Skipped);
    assert_eq!(status(&db, &run, "test").await, StepStatus::Pending);
}

/// Every instance of a guarded-off matrix Step is guarded off.
#[tokio::test]
async fn a_guarded_off_matrix_step_is_not_checked() {
    const CI: &str = r#"
on: { push: {}, pull_request: {} }
steps:
  - { id: test, image: busybox, command: ["true"] }
  - id: image
    when: "event.kind != 'pull_request'"
    matrix: { dimensions: { arch: [amd64, arm64] } }
    image: busybox
    command: ["true"]
    env: [[BRANCH, "${{ event.branch }}"]]
"#;
    let (db, out) = trigger(&[(".scarab/ci.yaml", CI)], &pull_request()).await;
    let run = the_run(&out);
    for arch in ["amd64", "arm64"] {
        let id = format!("image[arch={arch}]");
        assert_eq!(status(&db, &run, &id).await, StepStatus::Skipped, "{id}");
    }
}

/// A Step with no `when:` of its own is not guarded off, even when a Step
/// it needs is: it is checked, and its read refuses the Run.
/// Kills: leaving out the Steps the cascade will skip as well.
#[tokio::test]
async fn a_dependent_of_a_guarded_off_step_is_still_checked() {
    const CI: &str = r#"
on: { push: {}, pull_request: {} }
steps:
  - { id: meta, when: "event.kind != 'pull_request'", image: busybox, command: ["true"] }
  - { id: publish, needs: [meta], image: busybox, command: ["true"], env: [[BRANCH, "${{ event.branch }}"]] }
"#;
    let (_, out) = trigger(&[(".scarab/ci.yaml", CI)], &pull_request()).await;
    let reason = refused_reason(&out);
    assert!(reason.contains(MISSING_BRANCH), "{reason}");
}

/// A `when:` that reads a field the Event does not have cannot be decided,
/// so the Run is refused rather than its Step guarded off on a guess.
#[tokio::test]
async fn a_when_reading_a_missing_field_refuses_the_run() {
    const CI: &str = r#"
on: { push: {}, pull_request: {} }
steps:
  - { id: deploy, when: "event.branch == 'main'", image: busybox, command: ["true"] }
"#;
    let (_, out) = trigger(&[(".scarab/ci.yaml", CI)], &pull_request()).await;
    let reason = refused_reason(&out);
    assert!(
        reason.contains("a Step's `when:` could not be decided"),
        "{reason}"
    );
}

/// A check about running a Step other than the event field check: on a
/// Forgejo or PAT connection the repository's own Step never receives the
/// forge token, so asking for it refuses the Run, unless the Step is
/// guarded off for the Event.
#[tokio::test]
async fn a_guarded_off_step_is_not_checked_for_its_forge_token() {
    const OFF: &str = r#"
on: { push: {}, pull_request: {} }
steps:
  - { id: test, image: busybox, command: ["true"] }
  - { id: tag, when: "event.kind != 'pull_request'", image: alpine/git, forge_token: write }
"#;
    let (db, out) = trigger(&[(".scarab/ci.yaml", OFF)], &pull_request()).await;
    let run = the_run(&out);
    assert_eq!(status(&db, &run, "tag").await, StepStatus::Skipped);
    let spec = db
        .step_spec(&run, &scarab_engine::StepId("tag".into()))
        .await
        .unwrap()
        .unwrap();
    assert!(spec.forge_token.is_none(), "stored with no forge token");

    let on = OFF.replace("when: \"event.kind != 'pull_request'\", ", "");
    let (_, out) = trigger(&[(".scarab/ci.yaml", &on)], &pull_request()).await;
    let reason = refused_reason(&out);
    assert!(reason.contains("step `tag`"), "{reason}");
}

/// GET /v1/runs/{id}: a Step its `when:` skipped is `guarded_off`; a Step
/// skipped behind it is not, and names it in `guarded_off_need`; a Step
/// that ran has neither.
#[tokio::test]
async fn the_run_detail_marks_guarded_off_steps_and_the_steps_behind_them() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use scarab_engine::ports::ExecState;
    use scarab_engine::{Clock, Db, Scheduler};
    use std::sync::Arc;
    use tower::ServiceExt;

    const CI: &str = r#"
on: { pull_request: {} }
steps:
  - { id: meta, when: "event.kind != 'pull_request'", image: busybox, command: ["true"] }
  - { id: publish, needs: [meta], image: busybox, command: ["true"] }
  - { id: check, image: busybox, command: ["true"] }
"#;
    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", CI)
        .with_commit("refs/heads/main", SHA);
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let out = trigger_runs_from_event(
        &forge,
        db.as_ref(),
        clock.as_ref(),
        AdmissionPorts::default(),
        &pull_request(),
    )
    .await
    .unwrap();
    let run = the_run(&out);
    let exec = scarab_testkit::FakeExecutor::new();
    let sched = Scheduler::new(db.as_ref(), clock.as_ref() as &dyn Clock, &exec, "sched");
    for _ in 0..4 {
        exec.script_outcome(ExecState::Succeeded);
        sched.tick(&run).await.unwrap();
    }
    assert_eq!(status(&db, &run, "publish").await, StepStatus::Skipped);
    assert_eq!(status(&db, &run, "check").await, StepStatus::Succeeded);

    let logs = Arc::new(scarab_server::LogService::new(
        Arc::new(scarab_testkit::InMemoryObjectStore::new()),
        db.clone() as Arc<dyn Db>,
    ));
    let app = scarab_server::router(scarab_server::AppState::new(
        db.clone() as Arc<dyn Db>,
        clock.clone(),
        logs,
    ));
    let resp = app
        .oneshot(
            Request::builder()
                .uri(format!("/v1/runs/{}", run.0))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let detail: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let step = |id: &str| {
        detail["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == id)
            .unwrap_or_else(|| panic!("no step `{id}` in {detail}"))
            .clone()
    };
    assert_eq!(step("meta")["guarded_off"], true);
    assert!(step("meta").get("guarded_off_need").is_none());
    assert!(step("publish").get("guarded_off").is_none());
    assert_eq!(step("publish")["guarded_off_need"], "meta");
    assert!(step("check").get("guarded_off").is_none());
    assert!(step("check").get("guarded_off_need").is_none());
}

/// The journal of a Run just created holds only `RunCreated`, notes (`Raw`,
/// the `StepGuardedOff` records among them) and the guarded-off Steps'
/// `Pending → Skipped` transitions: the invariant
/// `scarab_engine::guarded_off_steps` reads a Run created before the
/// records existed by (ADR 0093). Each guarded-off Step has its record.
/// Kills: Run creation journalling anything else before its skips, which
/// would hide a guarded-off Step from a later Rerun or Retry.
#[tokio::test]
async fn a_created_runs_journal_holds_only_what_creation_writes() {
    use scarab_engine::EventPayload;
    let (db, out) = trigger(&[(".scarab/image.yaml", REPRO)], &pull_request()).await;
    let run = the_run(&out);
    let events = db.events(&run).await.unwrap();
    for e in &events {
        assert!(
            matches!(
                e.kind,
                EventPayload::RunCreated
                    | EventPayload::Raw(_)
                    | EventPayload::StepTransitioned {
                        from: StepStatus::Pending,
                        to: StepStatus::Skipped,
                        ..
                    }
            ),
            "{:?}",
            e.kind
        );
    }
    let mut marked: Vec<String> = events
        .iter()
        .filter_map(|e| scarab_engine::StepGuardedOff::from_payload(&e.kind))
        .map(|m| m.step.0)
        .collect();
    marked.sort();
    assert_eq!(marked, vec!["meta", "publish"]);
    let mut off: Vec<String> = scarab_engine::guarded_off_steps(&events)
        .into_iter()
        .map(|s| s.0)
        .collect();
    off.sort();
    assert_eq!(off, vec!["meta", "publish"]);
}
