//! Post-checks-back acceptance (ADR-0010, 0013): as a run transitions, commit
//! statuses are posted to the forge via the outbox — start → pending,
//! success → success, failure → failure — and redraining is idempotent. The
//! forge HTTP boundary is a FakeForge; the store is InMemoryDb (no network).

use std::sync::Arc;

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus, Scheduler, StepStatus};
use scarab_forge::{Event, RepoRef, StatusState};
use scarab_server::{drain_forge_statuses, trigger_run_from_event};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge, InMemoryDb, InMemoryIdentities};

use super::World;

const CI_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

fn push() -> Event {
    Event::Push {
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
    }
}

/// Retire the `run_finished` messages (no pipeline here follows another).
async fn drain_followups_once(
    forge: &dyn scarab_forge::ForgePort,
    db: &InMemoryDb,
    clock: &FakeClock,
) {
    let started = scarab_server::followups::drain_followups(
        forge,
        db,
        clock,
        scarab_server::AdmissionPorts::governance(None),
        "followups",
        32,
        30_000,
    )
    .await
    .unwrap();
    assert_eq!(started, 0);
}

/// Drive the run to terminal with a scripted executor outcome (bounded).
async fn drive(db: &InMemoryDb, clock: &FakeClock, exec: &FakeExecutor, run: &RunId) {
    let sched = Scheduler::new(db, clock, exec, "sched-1");
    for _ in 0..10 {
        sched.tick(run).await.expect("tick");
        if db.run_status(run).await.unwrap().unwrap().is_terminal() {
            return;
        }
    }
    panic!("run did not settle");
}

#[tokio::test]
async fn run_start_and_success_post_pending_then_success() {
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let db = InMemoryDb::new();
    let clock = FakeClock::new(1_000);

    // Trigger a run from a push; start it, drain, then drive it to success.
    let run = trigger_run_from_event(
        forge.as_ref(),
        &db,
        &clock,
        scarab_server::AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap()
    .pop()
    .expect("push starts a run");
    // Unscripted, the fake executor reports the step Running.
    let exec = FakeExecutor::new();
    Scheduler::new(&db, &clock, &exec, "sched-1")
        .with_outbox_visibility_ms(0)
        .tick(&run)
        .await
        .unwrap();
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Running));
    // Running -> pending while the run is in flight.
    let started = drain_forge_statuses(
        forge.as_ref(),
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "drainer",
        32,
        30_000,
        "http://scarab.test",
    )
    .await
    .unwrap();
    assert_eq!(started, 1);
    exec.script_outcome(ExecState::Succeeded);
    drive(&db, &clock, &exec, &run).await;
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    // Then Succeeded -> success.
    let posted = drain_forge_statuses(
        forge.as_ref(),
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "drainer",
        32,
        30_000,
        "http://scarab.test",
    )
    .await
    .unwrap();
    assert_eq!(posted, 1);
    let states: Vec<StatusState> = forge.statuses().iter().map(|s| s.state).collect();
    assert_eq!(states, vec![StatusState::Pending, StatusState::Success]);
    assert!(forge.statuses().iter().all(|s| s.context == "scarab/ci"));
    // Every status carries the REQUIRED run deep-link (ADR-0046): the web
    // UI's `/<org>/<repo>/runs/<id>` page. A bare `/runs/<id>` matched the
    // UI's `/:org/:repo` route and opened an empty repository view.
    assert!(
        forge
            .statuses()
            .iter()
            .all(|s| s.target_url == format!("http://scarab.test/acme/app/runs/{}", run.0)),
        "statuses deep-link to the run: {:?}",
        forge.statuses()
    );

    // Redraining is a no-op — dispatched messages are not re-posted (idempotent).
    let again = drain_forge_statuses(
        forge.as_ref(),
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "drainer",
        32,
        30_000,
        "http://scarab.test",
    )
    .await
    .unwrap();
    assert_eq!(again, 0);
    assert_eq!(forge.statuses().len(), 2, "no duplicate posts");
}

#[tokio::test]
async fn two_pipelines_on_one_commit_post_separate_contexts() {
    // Every Run used to post the one context `scarab`, so a failing `lint`
    // and a passing `test` on one commit overwrote each other and the commit
    // showed whichever finished last. Each pipeline now owns its context.
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/test.yaml", CI_YAML)
            .with_file(".scarab/lint.yaml", CI_YAML),
    );
    let db = InMemoryDb::new();
    let clock = FakeClock::new(1_000);
    let runs = trigger_run_from_event(
        forge.as_ref(),
        &db,
        &clock,
        scarab_server::AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap();
    assert_eq!(runs.len(), 2, "both pipelines start");
    let exec = FakeExecutor::new();
    for run in &runs {
        exec.script_outcome(ExecState::Succeeded);
        drive(&db, &clock, &exec, run).await;
    }
    drain_forge_statuses(
        forge.as_ref(),
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "drainer",
        32,
        30_000,
        "http://scarab.test",
    )
    .await
    .unwrap();
    let mut contexts: Vec<String> = forge
        .statuses()
        .iter()
        .filter(|s| s.state == StatusState::Success)
        .map(|s| s.context.clone())
        .collect();
    contexts.sort();
    assert_eq!(contexts, vec!["scarab/lint", "scarab/test"]);
}

#[tokio::test]
async fn run_failure_posts_failure_status() {
    let forge = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let db = InMemoryDb::new();
    let clock = FakeClock::new(1_000);

    let run = trigger_run_from_event(
        forge.as_ref(),
        &db,
        &clock,
        scarab_server::AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap()
    .pop()
    .expect("push starts a run");
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Failed {
        exit_code: Some(1),
        class: scarab_engine::ports::FailureClass::Step,
        cause: None,
    });
    drive(&db, &clock, &exec, &run).await;
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
    // The build step actually failed (sanity).
    let steps = db.steps_of_run(&run).await.unwrap();
    assert_eq!(steps[0].status, StepStatus::Failed);

    drain_forge_statuses(
        forge.as_ref(),
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "drainer",
        32,
        30_000,
        "http://scarab.test",
    )
    .await
    .unwrap();
    // The run settled before the drain, so its `Running` post is retired
    // unposted: the verdict's own post says it (git-bug 1074fde).
    let states: Vec<StatusState> = forge.statuses().iter().map(|s| s.state).collect();
    assert_eq!(states, vec![StatusState::Failure]);
}

#[tokio::test]
async fn rejected_status_posts_are_retried_then_dead_lettered_not_silently_dropped() {
    // ba921db: a forge that rejects the post (e.g. an App missing statuses:write
    // → HTTP 403 "Resource not accessible by integration") must not loop forever
    // silently. The message is retried, then dead-lettered as poison — so the
    // outbox stops churning and the failure is observable, while the run itself
    // is unaffected (it already succeeded).
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/ci.yaml", CI_YAML)
            .failing_status(),
    );
    let db = InMemoryDb::new();
    let clock = FakeClock::new(1_000);

    let run = trigger_run_from_event(
        forge.as_ref(),
        &db,
        &clock,
        scarab_server::AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap()
    .pop()
    .expect("push starts a run");
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded);
    drive(&db, &clock, &exec, &run).await;
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    // Counters are process-global, so measure the DELTA this drain causes.
    let failures_before = scarab_server::metrics::forge_status_failures();
    let dead_before = scarab_server::metrics::forge_status_dead_lettered();

    // visibility_ms = 0 makes each claimed-but-unposted message immediately
    // reclaimable, so repeated drains accumulate failures on the same messages.
    for _ in 0..scarab_engine::MAX_DELIVERY_ATTEMPTS {
        let posted = drain_forge_statuses(
            forge.as_ref(),
            &scarab_testkit::InMemoryIdentities::new(),
            &db,
            "drainer",
            32,
            0,
            "http://scarab.test",
        )
        .await
        .unwrap();
        assert_eq!(posted, 0, "a rejected post is never counted as posted");
    }
    assert!(
        forge.statuses().is_empty(),
        "no status ever landed on the forge"
    );

    // After MAX_DELIVERY_ATTEMPTS failed deliveries the status messages are
    // dead-lettered (poison), so they drop out of the outbox and a further drain
    // claims nothing — the loop is broken instead of retrying forever.
    let after = drain_forge_statuses(
        forge.as_ref(),
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "drainer",
        32,
        0,
        "http://scarab.test",
    )
    .await
    .unwrap();
    assert_eq!(after, 0);
    // The Run's `run_finished` (no pipeline follows `ci`) is retired by the
    // follow-up drain, as the server runs it beside this one.
    drain_followups_once(forge.as_ref(), &db, &clock).await;
    assert_eq!(
        db.outbox_depth().await.unwrap(),
        0,
        "dead-lettered status messages no longer sit in the outbox"
    );

    // …and every rejection is COUNTED, so a broken App is visible on /metrics
    // instead of only in a log line nobody is grepping (ba921db). The run
    // settled before the first drain, so its `Running` post is retired
    // unposted (git-bug 1074fde); the verdict takes MAX_DELIVERY_ATTEMPTS
    // rejections, then is retired as poison.
    let attempts = u64::from(scarab_engine::MAX_DELIVERY_ATTEMPTS);
    assert_eq!(
        scarab_server::metrics::forge_status_failures() - failures_before,
        attempts,
        "each rejected post increments the failure counter"
    );
    assert_eq!(
        scarab_server::metrics::forge_status_dead_lettered() - dead_before,
        1,
        "each poisoned status message increments the dead-letter counter"
    );
}

/// Red team R2-E5, within one generation: delivery is at-least-once, so the
/// run's `Running` post can fail at the forge, its terminal post land, and
/// the `Running` post be redelivered after its lease — leaving a finished
/// Run's required check `pending` for good. A redelivered post says what the
/// Run's status is by then (git-bug 1074fde).
#[tokio::test]
async fn a_redelivered_start_post_never_lands_after_the_runs_verdict() {
    let healthy = Arc::new(FakeForge::new().with_file(".scarab/ci.yaml", CI_YAML));
    let flaky = FakeForge::new().failing_status();
    let db = InMemoryDb::new();
    let clock = FakeClock::new(1_000);
    let run = trigger_run_from_event(
        healthy.as_ref(),
        &db,
        &clock,
        scarab_server::AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap()
    .pop()
    .expect("push starts a run");
    let exec = FakeExecutor::new();
    exec.script_outcome(ExecState::Succeeded);
    drive(&db, &clock, &exec, &run).await;
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Succeeded)
    );

    let lease = 300;
    // The oldest post (Running) hits a forge blip and stays leased…
    drain_forge_statuses(
        &flaky,
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "d",
        1,
        lease,
        "http://scarab.test",
    )
    .await
    .unwrap();
    // …while the verdict is delivered.
    let posted = drain_forge_statuses(
        healthy.as_ref(),
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "d",
        32,
        lease,
        "http://scarab.test",
    )
    .await
    .unwrap();
    assert_eq!(posted, 1);
    // The Running post's lease lapses and it is redelivered.
    tokio::time::sleep(std::time::Duration::from_millis(lease as u64 + 200)).await;
    let late = drain_forge_statuses(
        healthy.as_ref(),
        &scarab_testkit::InMemoryIdentities::new(),
        &db,
        "d",
        32,
        lease,
        "http://scarab.test",
    )
    .await
    .unwrap();
    assert_eq!(late, 1, "the start post is redelivered once");
    let states: Vec<StatusState> = healthy.statuses().iter().map(|s| s.state).collect();
    assert_eq!(states, vec![StatusState::Success; 2]);
    drain_followups_once(healthy.as_ref(), &db, &clock).await;
    assert_eq!(db.outbox_depth().await.unwrap(), 0, "and never redelivered");
}

/// A Run of each of these repositories that succeeded, with its statuses not
/// posted yet, oldest first.
async fn succeeded_runs(w: &World, repos: &[(&str, &str)]) -> Vec<RunId> {
    let mut runs = Vec::new();
    for (owner, name) in repos {
        let mut event = push();
        if let Event::Push { repo, .. } = &mut event {
            (repo.owner, repo.name) = (owner.to_string(), name.to_string());
        }
        let run = w.trigger(&event).await.pop().expect("push starts a run");
        w.exec.script_outcome(ExecState::Succeeded);
        drive(&w.db, &w.clock, &w.exec, &run).await;
        runs.push(run);
    }
    runs
}

/// git-bug 31b826c: `acme` has a repository on a Forgejo that takes no packets
/// and one on GitHub. The Forgejo's two statuses, of two owners, cost the batch
/// one post, and GitHub's goes out in the same batch. Only the post that was
/// tried counts as a failed delivery: the other status is posted once the
/// forge answers, after more batches than a message has attempts.
#[tokio::test(start_paused = true)]
async fn a_forge_that_does_not_answer_costs_a_batch_one_post() {
    let mut w = World::new(&[(".scarab/ci.yaml", CI_YAML)]);
    w.forge = w
        .forge
        .with_connection("acme/infra", "forgejo")
        .with_connection("beta/infra", "forgejo")
        .with_connection("acme/app", "github");
    let repos = [("acme", "infra"), ("beta", "infra"), ("acme", "app")];
    let runs = succeeded_runs(&w, &repos).await;
    let [tried, waits, other] = &runs[..] else {
        panic!("three Runs, not {runs:?}");
    };
    let posted = |run: &RunId| {
        let mut posted = w.forge.statuses();
        posted.retain(|s| s.target_url.ends_with(&run.0));
        posted.iter().map(|s| s.state).collect::<Vec<_>>()
    };

    w.forge.set_unanswered(Some("forgejo"));
    let start = tokio::time::Instant::now();
    w.drain_as("drainer").await;
    let took = start.elapsed();
    assert!(
        took < std::time::Duration::from_secs(30),
        "the batch waited for more than one post: {took:?}"
    );
    assert_eq!(posted(other), vec![StatusState::Success]);

    for _ in 1..scarab_engine::MAX_DELIVERY_ATTEMPTS {
        w.drain_as("drainer").await;
    }
    w.forge.set_unanswered(None);
    w.drain().await;
    assert!(posted(tried).is_empty(), "given up after its last attempt");
    assert_eq!(posted(waits), vec![StatusState::Success]);
}

/// A refusal is an answer: each status of the connection is tried and counted.
/// Kills: a connection given up after any failed post.
#[tokio::test]
async fn a_forge_that_refuses_is_asked_for_each_status() {
    let mut w = World::new(&[(".scarab/ci.yaml", CI_YAML)]);
    w.forge = w
        .forge
        .with_connection("acme/app", "github")
        .with_connection("acme/web", "github");
    succeeded_runs(&w, &[("acme", "app"), ("acme", "web")]).await;
    w.forge.set_failing_status(true);
    let before = scarab_server::metrics::forge_status_failures();
    w.drain_as("drainer").await;
    assert_eq!(scarab_server::metrics::forge_status_failures() - before, 2);
}

const GATED_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
"#;

const GATED_AND_LINT_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: lint, image: busybox, command: ["false"] }
  - { id: approve, gate: manual }
"#;

/// A push Run at its `approve` gate, its one other step ended in `other`,
/// rejected by `by` with `reason` (through `via` when an agent acted), and
/// driven to its end. Unscripted, the fake executor reports a step Running,
/// and the Run never reaches its gate.
async fn rejected_run(
    forge: &FakeForge,
    db: &InMemoryDb,
    clock: &FakeClock,
    other: ExecState,
    by: &str,
    reason: &str,
    via: Option<scarab_engine::DelegationTrail>,
) -> RunId {
    let run = trigger_run_from_event(
        forge,
        db,
        clock,
        scarab_server::AdmissionPorts::governance(None),
        &push(),
    )
    .await
    .unwrap()
    .pop()
    .expect("push starts a run");
    let exec = FakeExecutor::new();
    exec.script_outcome(other);
    let sched = Scheduler::new(db, clock, &exec, "sched-1");
    for _ in 0..10 {
        sched.tick(&run).await.expect("tick");
        if db.run_status(&run).await.unwrap() == Some(RunStatus::Suspended) {
            break;
        }
    }
    assert_eq!(
        db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended),
        "the Run waits at its gate"
    );
    scarab_engine::reject_gate(
        db,
        clock,
        &run,
        &scarab_engine::StepId("approve".into()),
        scarab_engine::GateRejection {
            by,
            reason,
            via,
            wait: None,
        },
    )
    .await
    .unwrap();
    drive(db, clock, &exec, &run).await;
    assert_eq!(db.run_status(&run).await.unwrap(), Some(RunStatus::Failed));
    run
}

/// Post the Run statuses and return the last one's description.
async fn last_description(
    forge: &FakeForge,
    db: &InMemoryDb,
    ids: &InMemoryIdentities,
) -> Option<String> {
    drain_forge_statuses(forge, ids, db, "drainer", 32, 30_000, "http://scarab.test")
        .await
        .unwrap();
    let posted = forge.statuses();
    let last = posted.last().expect("a status was posted");
    assert_eq!(last.state, StatusState::Failure);
    last.description.clone()
}

/// A Run a person stopped at a gate (ticket dfafd96): its failure status
/// names who rejected it, by handle, and why, on one line within the forge's
/// limit. A Run with another failed step says nothing more than failure.
#[tokio::test]
async fn a_rejected_runs_failure_status_names_who_rejected_it() {
    let clock = FakeClock::new(1_000);
    let ids = InMemoryIdentities::new();
    let amy = ids.seed_placeholder("amy");

    let forge = FakeForge::new().with_file(".scarab/ci.yaml", GATED_YAML);
    let db = InMemoryDb::new();
    rejected_run(
        &forge,
        &db,
        &clock,
        ExecState::Succeeded,
        &amy,
        "the change window is closed",
        None,
    )
    .await;
    assert_eq!(
        last_description(&forge, &db, &ids).await.as_deref(),
        Some("Rejected by amy: the change window is closed")
    );

    // An agent acting for amy: the status names amy, not the agent.
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", GATED_YAML);
    let db = InMemoryDb::new();
    let via = scarab_engine::DelegationTrail {
        token_id: "tok-1".into(),
        token_name: None,
        token_kind: "oauth".into(),
        oauth_client: Some("claude.ai".into()),
        plugin_installation: Some("inst-1".into()),
    };
    let long = format!("line one\n\n  line two\t{}", "x".repeat(200));
    rejected_run(
        &forge,
        &db,
        &clock,
        ExecState::Succeeded,
        &amy,
        &long,
        Some(via),
    )
    .await;
    let d = last_description(&forge, &db, &ids)
        .await
        .expect("a description");
    assert!(
        d.starts_with("Rejected by amy: line one line two xxx"),
        "{d}"
    );
    assert!(!d.contains('\n') && !d.contains('\t'), "{d}");
    assert_eq!(d.chars().count(), 140, "{d}");
    assert!(d.ends_with('…'), "{d}");

    // The gate rejected beside a step that failed on its own.
    let forge = FakeForge::new().with_file(".scarab/ci.yaml", GATED_AND_LINT_YAML);
    let db = InMemoryDb::new();
    let failed = ExecState::Failed {
        exit_code: Some(1),
        class: scarab_engine::ports::FailureClass::Step,
        cause: None,
    };
    rejected_run(&forge, &db, &clock, failed, &amy, "not today", None).await;
    assert_eq!(last_description(&forge, &db, &ids).await, None);
}

/// The failure status is public text. A rejecting Principal the identity
/// store does not know posts no name (not its id), and control and
/// bidirectional characters in a name or reason are dropped. Kills: the id
/// falling through as a handle; a reason that reorders the line after it.
#[tokio::test]
async fn a_rejected_runs_status_names_no_unknown_principal_and_drops_control_characters() {
    let clock = FakeClock::new(1_000);
    let ids = InMemoryIdentities::new();
    let amy = ids.seed_placeholder("amy");

    let forge = FakeForge::new().with_file(".scarab/ci.yaml", GATED_YAML);
    let db = InMemoryDb::new();
    rejected_run(
        &forge,
        &db,
        &clock,
        ExecState::Succeeded,
        "principal-not-in-store-42",
        "too risky",
        None,
    )
    .await;
    assert_eq!(
        last_description(&forge, &db, &ids).await.as_deref(),
        Some("Rejected: too risky")
    );

    let forge = FakeForge::new().with_file(".scarab/ci.yaml", GATED_YAML);
    let db = InMemoryDb::new();
    rejected_run(
        &forge,
        &db,
        &clock,
        ExecState::Succeeded,
        &amy,
        "no\u{202E}pe\u{7}\u{2066}!\u{200F}\nsecond\u{b}line",
        None,
    )
    .await;
    assert_eq!(
        last_description(&forge, &db, &ids).await.as_deref(),
        Some("Rejected by amy: nope! second line")
    );
}
