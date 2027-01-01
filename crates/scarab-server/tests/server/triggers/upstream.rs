//! `on: upstream:` (git-bug 149b4db): a finished Run starts the pipelines in
//! the same repository that follow it, at the same commit. The forge is a
//! FakeForge and the store InMemoryDb (no network).

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus, RunSummary, Scheduler};
use scarab_forge::{Event, RepoRef};
use scarab_server::followups::drain_followups;
use scarab_server::{trigger_run_from_event, trigger_runs_from_event, AdmissionPorts};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryDb};

const CI: &str = r#"
on:
  push: {}
  pull_request: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

const DEPLOY: &str = r#"
on:
  upstream: { pipeline: ci }
steps:
  - { id: ship, image: busybox, command: ["true"] }
"#;

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn repo() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

fn push() -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        r#ref: "refs/heads/main".into(),
        after: SHA.into(),
        message: "build the thing".into(),
        before: String::new(),
        changed_paths: Default::default(),
    }
}

struct World {
    forge: FakeForge,
    db: InMemoryDb,
    clock: FakeClock,
    exec: FakeExecutor,
}

impl World {
    fn new(files: &[(&str, &str)]) -> Self {
        let mut forge = FakeForge::new();
        for (path, yaml) in files {
            forge = forge.with_file(*path, *yaml);
        }
        Self {
            forge,
            db: InMemoryDb::new(),
            clock: FakeClock::new(1_000),
            exec: FakeExecutor::new(),
        }
    }

    async fn start(&self, event: &Event) -> Vec<RunId> {
        trigger_runs_from_event(
            &self.forge,
            &self.db,
            &self.clock,
            AdmissionPorts::governance(None),
            event,
        )
        .await
        .unwrap()
        .runs
    }

    /// Drive `run` to its end, its one Step ending in `outcome`.
    async fn finish(&self, run: &RunId, outcome: ExecState) {
        self.exec.script_outcome(outcome);
        let sched = Scheduler::new(&self.db, &self.clock, &self.exec, "sched");
        for _ in 0..10 {
            sched.tick(run).await.unwrap();
            if self
                .db
                .run_status(run)
                .await
                .unwrap()
                .unwrap()
                .is_terminal()
            {
                return;
            }
        }
        panic!("run did not settle");
    }

    async fn drain(&self) -> usize {
        drain_followups(
            &self.forge,
            &self.db,
            &self.clock,
            AdmissionPorts::governance(None),
            "followups",
            32,
            30_000,
        )
        .await
        .unwrap()
    }

    async fn runs(&self) -> Vec<RunSummary> {
        self.db.list_runs(50).await.unwrap()
    }

    async fn runs_of(&self, pipeline: &str) -> Vec<RunSummary> {
        self.runs()
            .await
            .into_iter()
            .filter(|r| r.pipeline.as_deref() == Some(pipeline))
            .collect()
    }
}

fn failed() -> ExecState {
    ExecState::Failed {
        exit_code: Some(1),
        class: FailureClass::Step,
        cause: None,
    }
}

#[tokio::test]
async fn a_finished_run_starts_its_follow_up_at_the_same_commit() {
    let w = World::new(&[(".scarab/ci.yaml", CI), (".scarab/deploy.yaml", DEPLOY)]);
    let runs = w.start(&push()).await;
    assert_eq!(runs.len(), 1, "only ci starts on the push");
    // Nothing follows a Run that has not finished.
    assert_eq!(w.drain().await, 0);
    w.finish(&runs[0], ExecState::Succeeded).await;

    assert_eq!(w.drain().await, 1);
    let deploy = w.runs_of("deploy").await;
    assert_eq!(deploy.len(), 1);
    let d = &deploy[0];
    assert_eq!(d.trigger_kind.as_deref(), Some("upstream"));
    assert_eq!(
        d.sha.as_deref(),
        Some(SHA),
        "the follow-up builds ci's commit"
    );
    assert_eq!(d.git_ref.as_deref(), Some("refs/heads/main"));
    assert_eq!(
        d.actor.as_deref(),
        Some("octocat"),
        "the chain keeps its actor"
    );

    // The message is retired: a second drain starts nothing.
    assert_eq!(w.drain().await, 0);
    assert_eq!(w.runs_of("deploy").await.len(), 1);
}

/// A tag Run and a release Run record the commit their tag was resolved
/// to, so each starts its follow-up at that commit, on the tag's ref
/// (GH 285). Every status of the chain goes under the tag's or release's
/// context, never the `scarab/<pipeline>` a push or pull request posts.
/// Before, neither kind recorded a commit and no follow-up started.
#[tokio::test]
async fn a_tag_or_release_run_starts_its_follow_up_at_the_tags_commit() {
    const ON_TAG: &str = r#"
on:
  tag: {}
  release: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;
    for kind in ["tag", "release"] {
        let w = World::new(&[(".scarab/ci.yaml", ON_TAG), (".scarab/deploy.yaml", DEPLOY)]);
        let event = match kind {
            "tag" => Event::Tag {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                tag: "v1".into(),
                sha: SHA.into(),
            },
            _ => Event::Release {
                actor: "octocat".into(),
                actor_id: String::new(),
                repo: repo(),
                tag: "v1".into(),
                sha: SHA.into(),
            },
        };
        let runs = w.start(&event).await;
        assert_eq!(runs.len(), 1, "{kind}");
        assert_eq!(w.runs_of("ci").await[0].sha.as_deref(), Some(SHA), "{kind}");
        w.finish(&runs[0], ExecState::Succeeded).await;

        assert_eq!(w.drain().await, 1, "{kind}");
        let deploy = w.runs_of("deploy").await;
        assert_eq!(deploy.len(), 1, "{kind}");
        assert_eq!(deploy[0].sha.as_deref(), Some(SHA), "{kind}");
        assert_eq!(deploy[0].git_ref.as_deref(), Some("refs/tags/v1"), "{kind}");
        w.finish(&deploy[0].run, ExecState::Succeeded).await;

        scarab_server::drain_forge_statuses(
            &w.forge,
            &scarab_testkit::InMemoryIdentities::new(),
            &w.db,
            "test",
            100,
            0,
            "https://scarab.example/",
        )
        .await
        .unwrap();
        let mut contexts: Vec<String> = w
            .forge
            .statuses_on(SHA)
            .into_iter()
            .map(|s| s.context)
            .collect();
        contexts.sort();
        contexts.dedup();
        assert_eq!(
            contexts,
            [
                format!("scarab/ci ({kind})"),
                format!("scarab/deploy ({kind})")
            ],
            "{kind}"
        );
    }
}

/// A tag pushed at a pull request's head commit runs its Pipeline under
/// `scarab/<pipeline> (tag)`: the pull request Run's failed
/// `scarab/<pipeline>` stays failed though the tag's Run succeeds, so a tag
/// cannot satisfy the status a branch protection rule requires (GH 285).
#[tokio::test]
async fn a_tag_run_leaves_a_pull_requests_status_alone() {
    const CHECK: &str = r#"
on:
  pull_request: {}
  tag: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[(".scarab/check.yaml", CHECK)]);
    let pr = Event::PullRequest {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        number: 7,
        head: SHA.into(),
        title: "feat: the widget".into(),
        base: "main".into(),
        head_branch: "widget".into(),
        fork: false,
    };
    let runs = w.start(&pr).await;
    assert_eq!(runs.len(), 1);
    w.finish(&runs[0], failed()).await;
    let tag = Event::Tag {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        tag: "v1".into(),
        sha: SHA.into(),
    };
    let runs = w.start(&tag).await;
    assert_eq!(runs.len(), 1);
    w.finish(&runs[0], ExecState::Succeeded).await;

    scarab_server::drain_forge_statuses(
        &w.forge,
        &scarab_testkit::InMemoryIdentities::new(),
        &w.db,
        "test",
        100,
        0,
        "https://scarab.example/",
    )
    .await
    .unwrap();
    let last = |context: &str| {
        w.forge
            .statuses_on(SHA)
            .into_iter()
            .rfind(|s| s.context == context)
            .map(|s| s.state)
    };
    assert_eq!(
        last("scarab/check"),
        Some(scarab_forge::StatusState::Failure)
    );
    assert_eq!(
        last("scarab/check (tag)"),
        Some(scarab_forge::StatusState::Success)
    );
}

#[tokio::test]
async fn the_same_upstream_event_twice_starts_one_run() {
    // Delivery is at-least-once; a redelivered `run_finished` must not
    // start a second deploy.
    let w = World::new(&[(".scarab/deploy.yaml", DEPLOY)]);
    let event = Event::Upstream {
        repo: repo(),
        run: "0190a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b".into(),
        generation: 0,
        pipeline: "ci".into(),
        status: "succeeded".into(),
        r#ref: "refs/heads/main".into(),
        sha: SHA.into(),
        actor: String::new(),
        chain: vec!["ci".into()],
        allowed_failures: Vec::new(),
        skipped_by_condition: Vec::new(),
        skipped_by_condition_truncated: false,
        check_lanes: Default::default(),
        rerun_by: Vec::new(),
    };
    assert_eq!(w.start(&event).await.len(), 1);
    assert!(w.start(&event).await.is_empty(), "already started");
    assert_eq!(w.runs_of("deploy").await.len(), 1);
}

#[tokio::test]
async fn a_failed_upstream_starts_only_what_follows_failures() {
    const ON_FAILURE: &str = r#"
on:
  upstream: { pipeline: ci, status: failed }
steps:
  - { id: page, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[
        (".scarab/ci.yaml", CI),
        (".scarab/deploy.yaml", DEPLOY),
        (".scarab/page.yaml", ON_FAILURE),
    ]);
    let runs = w.start(&push()).await;
    w.finish(&runs[0], failed()).await;
    assert_eq!(w.drain().await, 1);
    assert!(
        w.runs_of("deploy").await.is_empty(),
        "deploy follows successes"
    );
    assert_eq!(w.runs_of("page").await.len(), 1);
}

#[tokio::test]
async fn a_fork_pull_request_starts_no_follow_up() {
    let w = World::new(&[(".scarab/ci.yaml", CI), (".scarab/deploy.yaml", DEPLOY)]);
    let pr = Event::PullRequest {
        actor: "stranger".into(),
        actor_id: String::new(),
        repo: repo(),
        number: 7,
        head: SHA.into(),
        title: "a change".into(),
        base: "main".into(),
        head_branch: "feature".into(),
        fork: true,
    };
    let runs = w.start(&pr).await;
    assert_eq!(runs.len(), 1);
    w.finish(&runs[0], ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 0);
    assert!(w.runs_of("deploy").await.is_empty());
}

#[tokio::test]
async fn a_loop_of_follow_ups_is_refused() {
    // a follows b and b follows a: push → a → b → (a refused).
    const A: &str = r#"
on:
  push: {}
  upstream: { pipeline: b }
steps:
  - { id: one, image: busybox, command: ["true"] }
"#;
    const B: &str = r#"
on:
  upstream: { pipeline: a }
steps:
  - { id: two, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[(".scarab/a.yaml", A), (".scarab/b.yaml", B)]);
    let runs = w.start(&push()).await;
    assert_eq!(runs.len(), 1);
    w.finish(&runs[0], ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 1, "b follows a");
    let b = w.runs_of("b").await;
    assert_eq!(b.len(), 1);
    w.finish(&b[0].run, ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 0, "a is already in the chain");
    assert_eq!(w.runs_of("a").await.len(), 1);
    let refused =
        w.db.refused_runs_for_tenant("acme", "app", 10)
            .await
            .unwrap();
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].reason_kind, "upstream");
    assert!(
        refused[0].message.contains("a → b"),
        "the refusal names the chain: {}",
        refused[0].message
    );
}

#[tokio::test]
async fn a_rerun_that_finishes_again_starts_the_follow_up_again() {
    let w = World::new(&[(".scarab/ci.yaml", CI), (".scarab/deploy.yaml", DEPLOY)]);
    let ci = trigger_run_from_event(
        &w.forge,
        &w.db,
        &w.clock,
        AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap()
    .pop()
    .unwrap();
    w.finish(&ci, ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 1);
    scarab_engine::rerun_step(
        &w.db,
        &w.clock,
        &ci,
        &scarab_engine::StepId("build".into()),
        None,
    )
    .await
    .unwrap();
    w.finish(&ci, ExecState::Succeeded).await;
    assert_eq!(
        w.db.run_status(&ci).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    assert_eq!(w.drain().await, 1, "the Rerun's success is new news");
    assert_eq!(w.runs_of("deploy").await.len(), 2);
}

#[tokio::test]
async fn a_newer_follow_up_on_the_same_branch_supersedes_the_older() {
    // The follow-up keeps newest-wins: two `ci` Runs on main finish, and the
    // second one's deploy replaces the first one's while it is in flight.
    const TEST: &str = r#"
on:
  upstream: { pipeline: ci }
steps:
  - { id: slow, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[(".scarab/test.yaml", TEST)]);
    let event = |run: &str| Event::Upstream {
        repo: repo(),
        run: run.into(),
        generation: 0,
        pipeline: "ci".into(),
        status: "succeeded".into(),
        r#ref: "refs/heads/main".into(),
        sha: SHA.into(),
        actor: String::new(),
        chain: vec!["ci".into()],
        allowed_failures: Vec::new(),
        skipped_by_condition: Vec::new(),
        skipped_by_condition_truncated: false,
        check_lanes: Default::default(),
        rerun_by: Vec::new(),
    };
    let older = w
        .start(&event("0190a1b2-c3d4-7e5f-8a9b-000000000001"))
        .await;
    w.clock.advance(1_000);
    let newer = w
        .start(&event("0190a1b2-c3d4-7e5f-8a9b-000000000002"))
        .await;
    assert_eq!((older.len(), newer.len()), (1, 1));
    assert_eq!(w.db.superseded_by(&newer[0]).await.unwrap(), older);
}

// ---------------------------------------------------------------------------
// A dispatch of fork code starts no follow-up (git-bug d910337)
// ---------------------------------------------------------------------------

/// `ci` as a dispatchable pipeline.
const CI_MANUAL: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

const OTHER: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";

impl World {
    /// Dispatch `ci` at `git_ref` by hand.
    async fn dispatch(&self, git_ref: &str) -> RunId {
        scarab_server::dispatch_run(
            &self.forge,
            &self.db,
            &self.clock,
            AdmissionPorts::governance(None),
            "alice".into(),
            repo(),
            git_ref.into(),
            "ci".into(),
            Default::default(),
            scarab_server::DispatchKind::Manual,
            None,
        )
        .await
        .expect("dispatch")
    }
}

/// A dispatch of a commit no branch or tag names is fork code: its Run
/// starts no follow-up, though the follow-up reads the same commit.
#[tokio::test]
async fn a_fork_code_dispatch_starts_no_follow_up() {
    let mut w = World::new(&[
        (".scarab/ci.yaml", CI_MANUAL),
        (".scarab/deploy.yaml", DEPLOY),
    ]);
    w.forge = std::mem::take(&mut w.forge).with_branch("main", OTHER);
    let run = w.dispatch(SHA).await;
    w.finish(&run, ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 0);
    assert!(w.runs_of("deploy").await.is_empty());
}

/// A dispatch of the repository's own code starts its follow-up as before.
#[tokio::test]
async fn an_own_code_dispatch_starts_its_follow_up() {
    let mut w = World::new(&[
        (".scarab/ci.yaml", CI_MANUAL),
        (".scarab/deploy.yaml", DEPLOY),
    ]);
    w.forge = std::mem::take(&mut w.forge).with_branch("main", SHA);
    let run = w.dispatch("main").await;
    w.finish(&run, ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 1);
    assert_eq!(w.runs_of("deploy").await.len(), 1);
}

/// Record `trigger` as Run `run`'s trigger.
async fn record_trigger(db: &InMemoryDb, run: &str, trigger: serde_json::Value) {
    use scarab_engine::{EventKind, EventPayload, Timestamp, EVENT_VERSION};
    let id = RunId(run.into());
    db.create_run(&id, 1, 1, Timestamp(0)).await.unwrap();
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: id,
        kind: EventPayload::Raw(serde_json::json!({ "trigger": { "event": trigger } })),
        at: Timestamp(0),
    })
    .await
    .unwrap();
}

/// What a recorded trigger says about fork code, failing closed: a dispatch
/// recorded before 0.8.4 has no `fork` and counts as fork code; a follow-up
/// is what the Run its chain started from is; a chain with a missing Run or
/// a cycle is fork code.
#[tokio::test]
async fn a_recorded_trigger_is_fork_code_unless_it_says_otherwise() {
    use scarab_server::trigger_is_fork_code;
    use serde_json::json;
    let db = InMemoryDb::new();
    let fork = |t: serde_json::Value| {
        let db = &db;
        async move { trigger_is_fork_code(db, &t).await.unwrap() }
    };

    assert!(
        fork(json!({ "kind": "manual", "sha": SHA })).await,
        "pre-0.8.4 dispatch"
    );
    assert!(
        fork(json!({ "kind": "api", "sha": SHA })).await,
        "pre-0.8.4 dispatch"
    );
    assert!(!fork(json!({ "kind": "manual", "fork": false })).await);
    assert!(fork(json!({ "kind": "api", "fork": true })).await);
    assert!(!fork(json!({ "kind": "push" })).await);
    assert!(fork(json!({ "kind": "pull_request", "fork": true })).await);

    record_trigger(&db, "own", json!({ "kind": "manual", "fork": false })).await;
    record_trigger(&db, "old", json!({ "kind": "manual" })).await;
    record_trigger(&db, "own-1", json!({ "kind": "upstream", "run": "own" })).await;
    record_trigger(&db, "old-1", json!({ "kind": "upstream", "run": "old" })).await;
    record_trigger(
        &db,
        "loop-a",
        json!({ "kind": "upstream", "run": "loop-b" }),
    )
    .await;
    record_trigger(
        &db,
        "loop-b",
        json!({ "kind": "upstream", "run": "loop-a" }),
    )
    .await;

    let upstream = |run: &str| json!({ "kind": "upstream", "run": run });
    assert!(!fork(upstream("own")).await, "a follow-up of own code");
    assert!(
        !fork(upstream("own-1")).await,
        "a follow-up of a follow-up of own code"
    );
    assert!(
        fork(upstream("old")).await,
        "a follow-up of a pre-0.8.4 dispatch"
    );
    assert!(
        fork(upstream("old-1")).await,
        "two links from a pre-0.8.4 dispatch"
    );
    assert!(
        fork(upstream("gone")).await,
        "an upstream Run that is not there"
    );
    assert!(
        fork(json!({ "kind": "upstream" })).await,
        "no upstream Run id"
    );
    assert!(fork(upstream("loop-a")).await, "a cycle");
}

#[tokio::test]
async fn a_follow_up_event_lists_the_upstream_allowed_failures() {
    // `lint` fails with an allowed exit code: `ci` succeeds, and its
    // followers see the step in `event.allowed_failures`.
    const CI_LINT: &str = r#"
on:
  push: {}
steps:
  - id: lint
    image: busybox
    command: ["true"]
    allow_failure: { exit_codes: [1] }
"#;
    const CLEAN: &str = r#"
on:
  upstream: { pipeline: ci, when: "size(event.allowed_failures) == 0" }
steps:
  - { id: ship, image: busybox, command: ["true"] }
"#;
    const NOISY: &str = r#"
on:
  upstream: { pipeline: ci, when: "'lint' in event.allowed_failures" }
steps:
  - { id: report, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[
        (".scarab/ci.yaml", CI_LINT),
        (".scarab/clean.yaml", CLEAN),
        (".scarab/noisy.yaml", NOISY),
    ]);
    let runs = w.start(&push()).await;
    assert_eq!(runs.len(), 1);
    w.finish(&runs[0], failed()).await;
    assert_eq!(
        w.db.run_status(&runs[0]).await.unwrap(),
        Some(RunStatus::Succeeded),
        "an allowed failure does not fail the Run"
    );

    assert_eq!(w.drain().await, 1);
    assert!(
        w.runs_of("clean").await.is_empty(),
        "size(event.allowed_failures) == 0 is false"
    );
    assert_eq!(w.runs_of("noisy").await.len(), 1);
}

/// A follower reads the verdict of each Check lane, whether the Run
/// succeeded or not.
#[tokio::test]
async fn a_follow_up_event_has_the_verdict_of_each_check_lane() {
    const CI_LANE: &str = r#"
on:
  push: {}
steps:
  - { id: scan, image: busybox, command: ["true"], check_lane: security }
"#;
    const REPORT: &str = r#"
on:
  upstream:
    pipeline: ci
    when: "event.status == 'succeeded' && event.check_lanes['security'] == 'failed'"
steps:
  - { id: report, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[
        (".scarab/ci.yaml", CI_LANE),
        (".scarab/report.yaml", REPORT),
    ]);
    let runs = w.start(&push()).await;
    assert_eq!(runs.len(), 1);
    w.finish(&runs[0], failed()).await;
    assert_eq!(w.drain().await, 1);
    assert_eq!(w.runs_of("report").await.len(), 1);
}

/// A follower tests for its deploy Step: the Steps skipped behind a Step
/// a `skip_when` skipped are listed after it.
#[tokio::test]
async fn a_follow_up_event_lists_the_steps_skipped_behind_a_skip_when() {
    const CI_SKIP: &str = r#"
on:
  push: {}
steps:
  - { id: plan, image: busybox, command: ["true"] }
  - id: approve
    needs: [plan]
    gate: manual
    skip_when: "run.steps.plan.status == 'succeeded'"
  - { id: apply, image: busybox, command: ["true"], needs: [approve] }
"#;
    const SKIPPED: &str = r#"
on:
  upstream:
    pipeline: ci
    when: "event.skipped_by_condition == ['approve', 'apply'] && !event.skipped_by_condition_truncated"
steps:
  - { id: report, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[
        (".scarab/ci.yaml", CI_SKIP),
        (".scarab/skipped.yaml", SKIPPED),
    ]);
    let runs = w.start(&push()).await;
    assert_eq!(runs.len(), 1);
    w.finish(&runs[0], ExecState::Succeeded).await;
    assert_eq!(
        w.db.run_status(&runs[0]).await.unwrap(),
        Some(RunStatus::Succeeded)
    );
    assert_eq!(w.drain().await, 1);
    assert_eq!(w.runs_of("skipped").await.len(), 1);
}

#[tokio::test]
async fn a_follow_up_event_lists_the_allowed_failures_of_the_generation_it_follows() {
    // `lint` fails with an allowed exit code, and before the follow-ups are
    // drained a Rerun of `lint` succeeds. The first ending is old news; the
    // second one's event lists no allowed failure, since `lint` passed.
    const CI_LINT: &str = r#"
on:
  push: {}
steps:
  - id: lint
    image: busybox
    command: ["true"]
    allow_failure: { exit_codes: [1] }
"#;
    const CLEAN: &str = r#"
on:
  upstream: { pipeline: ci, when: "size(event.allowed_failures) == 0" }
steps:
  - { id: ship, image: busybox, command: ["true"] }
"#;
    const NOISY: &str = r#"
on:
  upstream: { pipeline: ci, when: "'lint' in event.allowed_failures" }
steps:
  - { id: report, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[
        (".scarab/ci.yaml", CI_LINT),
        (".scarab/clean.yaml", CLEAN),
        (".scarab/noisy.yaml", NOISY),
    ]);
    let runs = w.start(&push()).await;
    assert_eq!(runs.len(), 1);
    w.finish(&runs[0], failed()).await;
    scarab_engine::rerun_step(
        &w.db,
        &w.clock,
        &runs[0],
        &scarab_engine::StepId("lint".into()),
        None,
    )
    .await
    .unwrap();
    w.finish(&runs[0], ExecState::Succeeded).await;
    assert_eq!(
        w.db.run_status(&runs[0]).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    w.drain().await;
    assert!(
        w.runs_of("noisy").await.is_empty(),
        "the allowed failure belongs to the reopened generation"
    );
    assert_eq!(w.runs_of("clean").await.len(), 1);
}

#[tokio::test]
async fn a_follow_up_event_lists_at_most_the_first_hundred_allowed_failures() {
    // 101 steps fail with an allowed exit code. The event carries the first
    // 100 ids in step id order: `s100` is cut.
    let mut ci = String::from("on:\n  push: {}\nsteps:\n");
    for i in 0..=scarab_forge::ALLOWED_FAILURES_MAX {
        ci.push_str(&format!(
            "  - {{ id: s{i:03}, image: busybox, command: [\"true\"], allow_failure: {{ exit_codes: [1] }} }}\n"
        ));
    }
    const ALL: &str = r#"
on:
  upstream: { pipeline: ci, when: "size(event.allowed_failures) == 100" }
steps:
  - { id: count, image: busybox, command: ["true"] }
"#;
    const FIRST: &str = r#"
on:
  upstream: { pipeline: ci, when: "'s099' in event.allowed_failures" }
steps:
  - { id: first, image: busybox, command: ["true"] }
"#;
    const CUT: &str = r#"
on:
  upstream: { pipeline: ci, when: "'s100' in event.allowed_failures" }
steps:
  - { id: cut, image: busybox, command: ["true"] }
"#;
    let w = World::new(&[
        (".scarab/ci.yaml", ci.as_str()),
        (".scarab/all.yaml", ALL),
        (".scarab/first.yaml", FIRST),
        (".scarab/cut.yaml", CUT),
    ]);
    let runs = w.start(&push()).await;
    assert_eq!(runs.len(), 1);
    for _ in 0..=scarab_forge::ALLOWED_FAILURES_MAX {
        w.exec.script_outcome(failed());
    }
    let sched = Scheduler::new(&w.db, &w.clock, &w.exec, "sched");
    for _ in 0..200 {
        sched.tick(&runs[0]).await.unwrap();
        if w.db
            .run_status(&runs[0])
            .await
            .unwrap()
            .unwrap()
            .is_terminal()
        {
            break;
        }
    }
    assert_eq!(
        w.db.run_status(&runs[0]).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    assert_eq!(w.drain().await, 2);
    assert_eq!(w.runs_of("all").await.len(), 1, "the list holds 100 ids");
    assert_eq!(w.runs_of("first").await.len(), 1);
    assert!(w.runs_of("cut").await.is_empty(), "s100 is past the cap");
}

#[tokio::test]
async fn a_retry_that_reopens_the_run_before_its_steps_are_read_starts_no_follow_up() {
    // The follow-up checks the Run's generation, then reads its allowed
    // failures. A Retry of `lint` lands between the two: the read sees `lint`
    // re-armed and no allowed failure, so an event of the old generation
    // would start `clean`. The generation is checked again after the read.
    const CI_LINT: &str = r#"
on:
  push: {}
steps:
  - id: lint
    image: busybox
    command: ["true"]
    allow_failure: { exit_codes: [1] }
"#;
    const CLEAN: &str = r#"
on:
  upstream: { pipeline: ci, when: "size(event.allowed_failures) == 0" }
steps:
  - { id: ship, image: busybox, command: ["true"] }
"#;
    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", CI_LINT)
        .with_file(".scarab/clean.yaml", CLEAN);
    let db = std::sync::Arc::new(InMemoryDb::new());
    let clock = std::sync::Arc::new(FakeClock::new(1_000));
    let exec = FakeExecutor::new();
    let run = trigger_runs_from_event(
        &forge,
        &*db,
        &*clock,
        AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap()
    .runs
    .pop()
    .expect("the push starts ci");
    exec.script_outcome(failed());
    let sched = Scheduler::new(&*db, &*clock, &exec, "sched");
    for _ in 0..10 {
        sched.tick(&run).await.unwrap();
        if db.run_status(&run).await.unwrap().unwrap().is_terminal() {
            break;
        }
    }
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    let (d, c, r) = (db.clone(), clock.clone(), run.clone());
    db.interleave_before_next(
        "steps_of_run",
        Box::new(move || {
            Box::pin(async move {
                scarab_engine::retry_step(
                    &*d,
                    &*c,
                    &r,
                    &scarab_engine::StepId("lint".into()),
                    None,
                )
                .await
                .unwrap();
            })
        }),
    );
    let started = drain_followups(
        &forge,
        &*db,
        &*clock,
        AdmissionPorts::governance(None),
        "followups",
        32,
        30_000,
    )
    .await
    .unwrap();
    assert!(!db.interleave_armed(), "the Retry ran before the read");
    assert_eq!(started, 0, "the ending the Retry reopened starts nothing");
}

/// A follow-up keeps who started its chain (flow audit 0.21.0 L3): alice
/// dispatches ci, and the deploy Run ci's ending starts records alice as
/// its starter, where a `gate.resolve` Policy reads it. Kills: a follow-up
/// with no starter, on whose gates a rule against self-approval never
/// matches. Who asked for it also holds bob, who reran ci (ADR 0112), and is
/// unknown where ci's own starter is.
/// Kills: a second pipeline as the way to release one's own Rerun, and an
/// unknown starter that is forgotten one Run later.
#[tokio::test]
async fn a_follow_up_keeps_the_starter_of_its_chain() {
    const ON_MANUAL: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;
    let mut w = World::new(&[
        (".scarab/ci.yaml", ON_MANUAL),
        (".scarab/deploy.yaml", DEPLOY),
    ]);
    w.forge = w.forge.with_commit("refs/heads/main", SHA);
    let ci = scarab_server::dispatch_run(
        &w.forge,
        &w.db,
        &w.clock,
        AdmissionPorts::governance(None),
        "alice".into(),
        repo(),
        "refs/heads/main".into(),
        "ci".into(),
        Default::default(),
        scarab_server::DispatchKind::Manual,
        None,
    )
    .await
    .expect("dispatched");
    w.finish(&ci, ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 1);

    let deploy = w.runs_of("deploy").await.remove(0).run;
    let record = w.db.run_trigger_record(&deploy).await.unwrap().unwrap();
    assert_eq!(
        record["started_by"],
        serde_json::json!({ "id": "alice", "handle": "alice" }),
        "{record}"
    );
    let asked = |people: &[&str], unknown: bool| serde_json::json!({ "people": people, "unknown": unknown });
    assert_eq!(record["asked_by"], asked(&["alice"], false), "{record}");

    let build = scarab_engine::StepId("build".into());
    scarab_engine::rerun_step(&w.db, &w.clock, &ci, &build, Some("bob".into()))
        .await
        .unwrap();
    w.finish(&ci, ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 1);
    let again = w.runs_of("deploy").await;
    let again = again.iter().find(|r| r.run != deploy).expect("a second");
    let record = w.db.run_trigger_record(&again.run).await.unwrap().unwrap();
    assert_eq!(
        record["asked_by"],
        asked(&["alice", "bob"], false),
        "{record}"
    );

    let w = World::new(&[(".scarab/ci.yaml", CI), (".scarab/deploy.yaml", DEPLOY)]);
    let ci = w.start(&push()).await.remove(0);
    w.finish(&ci, ExecState::Succeeded).await;
    assert_eq!(w.drain().await, 1);
    let deploy = w.runs_of("deploy").await.remove(0).run;
    let record = w.db.run_trigger_record(&deploy).await.unwrap().unwrap();
    assert_eq!(record["asked_by"], asked(&[], true), "{record}");
}
