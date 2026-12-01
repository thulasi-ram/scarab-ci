//! The dashboard's gate lists (git-bug ffedf7e): `GET /v1/gates/waiting` and
//! `GET /v1/gates/failed`, cross-org, listing only the Runs the caller may
//! read, with who rejected each gate and the DelegationTrail when a token or
//! a plugin installation acted for that person, and the gates that expired;
//! and the Run page's gate view carrying the same trail.
//!
//! Hermetic: the in-memory stores, a `FakeForge` and a `FakeExecutor` (the
//! external ports), the real router, engine and authorization. bob is a
//! Member of `acme/web` and a Viewer of `acme/docs`, and holds nothing in
//! `acme/secret` or in the org `globex`. amy owns `acme`.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Clock, DelegationTrail, DeployContext, RunId, RunStatus,
    Scheduler, StepId, Timestamp,
};
use scarab_forge::RepoRef;
use scarab_identity::{ApiTokenStore, PrincipalToken, PrincipalTokenKind, Role, Scope};
use scarab_project::EnvironmentProjectEligibility;
use scarab_server::{dispatch_run, AdmissionPorts, DispatchKind};
use scarab_testkit::{FakeExecutor, FakeForge, InMemoryEnvironmentGovernance};

use crate::step_up_harness::*;

const DAY: i64 = 24 * 60 * 60 * 1000;

const PLAIN_YAML: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

/// A deploy into `prod`: its `approve` gate is an Environment approval gate.
const DEPLOY_YAML: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#;

/// A gate that expires a minute after its needs finish.
const EXPIRING_YAML: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build], gate_expires_after: 60 }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

struct World {
    h: Harness,
    governance: Arc<InMemoryEnvironmentGovernance>,
}

/// bob a Member of `acme/web` and a Viewer of `acme/docs`; `prod` in both
/// orgs, admitting every Project.
async fn world() -> World {
    let governance = Arc::new(
        InMemoryEnvironmentGovernance::new()
            .with_environment("acme", "prod", EnvironmentProjectEligibility::AllProjects)
            .with_environment("globex", "prod", EnvironmentProjectEligibility::AllProjects),
    );
    let wired = governance.clone();
    let h = harness_with(move |st| st.with_environment_governance(wired));
    h.grant(
        "bob",
        Scope::Project {
            org: "acme".into(),
            name: "web".into(),
        },
        Role::Member,
    )
    .await;
    h.grant(
        "bob",
        Scope::Project {
            org: "acme".into(),
            name: "docs".into(),
        },
        Role::Viewer,
    )
    .await;
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    World { h, governance }
}

/// Dispatch `pipeline` in `org/repo` with the Headline `title`, and drive it
/// to its `approve` gate.
async fn at_gate(w: &World, org: &str, repo: &str, pipeline: &str, title: &str) -> RunId {
    let forge = FakeForge::new()
        .with_file(".scarab/plain.yaml", PLAIN_YAML)
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/expiring.yaml", EXPIRING_YAML)
        .with_commit(
            "refs/heads/main",
            "1234567890abcdef1234567890abcdef12345678",
        );
    let run = dispatch_run(
        &forge,
        w.h.db.as_ref(),
        w.h.clock.as_ref(),
        AdmissionPorts::governance(Some(w.governance.as_ref())),
        "carol".into(),
        RepoRef {
            owner: org.into(),
            name: repo.into(),
        },
        "refs/heads/main".into(),
        pipeline.into(),
        std::collections::BTreeMap::new(),
        DispatchKind::Manual,
        Some(title.into()),
    )
    .await
    .expect("admitted");
    let exec = FakeExecutor::new();
    for _ in 0..4 {
        exec.script_outcome(ExecState::Succeeded);
    }
    let sched = Scheduler::new(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    for _ in 0..6 {
        sched.tick(&run).await.unwrap();
        if w.h.db.run_status(&run).await.unwrap() == Some(RunStatus::Suspended) {
            break;
        }
    }
    assert_eq!(
        w.h.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended)
    );
    run
}

/// An API token of amy's at `acme`, named `ci-bot`. Returns its plaintext.
async fn amys_token(h: &Harness) -> String {
    let plaintext = "scarab_pat_ci_0123456789abcdef0123456789abcdef".to_string();
    let now = h.now().await;
    let record = PrincipalToken {
        id: "tok-ci".into(),
        name: "ci-bot".into(),
        owner_subject: "amy".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Admin,
        expires_at: now + 30 * DAY,
        created_by: "amy".into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    };
    h.tokens
        .put(&record, &record.stored_hash(&plaintext))
        .await
        .unwrap();
    plaintext
}

fn reject_uri(run: &RunId) -> String {
    format!("/v1/runs/{}/gates/approve/reject", run.0)
}

fn rows(page: &Value) -> Vec<Value> {
    page["gates"].as_array().cloned().unwrap_or_default()
}

fn run_ids(page: &Value) -> Vec<String> {
    rows(page)
        .iter()
        .map(|g| g["run_id"].as_str().unwrap().to_string())
        .collect()
}

fn row<'a>(page: &'a Value, run: &RunId) -> &'a Value {
    page["gates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["run_id"] == run.0.as_str())
        .unwrap_or_else(|| panic!("{} is not listed: {page}", run.0))
}

/// bob's waiting list holds the gates of the repositories he may read, with
/// each Run's label, the gate's kind and whether he may decide it; a
/// repository he cannot read and an org he is not in hold none of his.
#[tokio::test]
async fn the_waiting_list_holds_the_gates_of_the_repositories_the_caller_may_read() {
    let w = world().await;
    let web = at_gate(&w, "acme", "web", "plain", "fix the login page").await;
    w.h.clock.advance(1_000);
    let docs = at_gate(&w, "acme", "docs", "plain", "new guide").await;
    w.h.clock.advance(1_000);
    let deploy = at_gate(&w, "acme", "web", "deploy", "ship 1.2").await;
    let secret = at_gate(&w, "acme", "secret", "plain", "rotate keys").await;
    let other = at_gate(&w, "globex", "app", "plain", "globex change").await;
    let bob = w.h.browser_session(scoped("bob")).await;

    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    // Newest wait first; acme/secret and globex are not bob's to see.
    assert_eq!(
        run_ids(&page),
        vec![deploy.0.clone(), docs.0.clone(), web.0.clone()],
        "{page}"
    );
    assert_eq!(page["total"], 3, "{page}");
    assert!(page.get("next").is_none(), "{page}");
    for hidden in [&secret, &other] {
        assert!(!run_ids(&page).contains(&hidden.0), "{page}");
    }

    let g = row(&page, &web);
    assert_eq!(g["org"], "acme");
    assert_eq!(g["project"], "web");
    assert_eq!(g["pipeline"], "plain");
    assert_eq!(g["run_title"], "fix the login page");
    assert!(g["run_number"].as_i64().is_some(), "{g}");
    assert_eq!(g["step"], "approve");
    assert!(g["key"].as_str().is_some_and(|k| !k.is_empty()), "{g}");
    assert_eq!(g["kind"], "manual");
    assert!(g["reached_at"].as_i64().is_some(), "{g}");
    assert!(g.get("environment").is_none(), "{g}");
    assert_eq!(g["can_act"], true, "a Member of acme/web decides its gates");
    assert_eq!(
        g["approvals"],
        json!({ "given": 0, "needed": 1, "by_viewer": false })
    );

    assert_eq!(
        row(&page, &docs)["can_act"],
        false,
        "a Viewer of acme/docs reads its gates but decides none"
    );

    let g = row(&page, &deploy);
    assert_eq!(g["kind"], "environment_approval", "{g}");
    assert_eq!(g["environment"], "prod", "{g}");
    assert_eq!(g["approvals"]["needed"], 1, "{g}");

    // Pages of two: the totals are the whole list's on each page.
    let (st, first) =
        w.h.cookie("GET", "/v1/gates/waiting?limit=2", None, &bob)
            .await;
    assert_eq!(st, StatusCode::OK, "{first}");
    assert_eq!(run_ids(&first), vec![deploy.0.clone(), docs.0.clone()]);
    assert_eq!(first["total"], 3);
    let next = first["next"].as_str().expect("a next page").to_string();
    let (st, second) =
        w.h.cookie(
            "GET",
            &format!("/v1/gates/waiting?limit=2&after={next}"),
            None,
            &bob,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{second}");
    assert_eq!(run_ids(&second), vec![web.0.clone()]);
    assert!(second.get("next").is_none(), "{second}");

    // Another org: an empty list, not another org's gates.
    let (st, page) =
        w.h.cookie("GET", "/v1/gates/waiting?org=globex", None, &bob)
            .await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 0, "{page}");
    assert!(rows(&page).is_empty(), "{page}");
    let (st, _) =
        w.h.cookie("GET", "/v1/gates/waiting?org=", None, &bob)
            .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

/// The failed list holds the rejections of the window (7 days unless
/// `since` says otherwise, at most 30), who made each, and the trail when a
/// token or a plugin installation acted for that person, with the window's
/// totals. The Run page's gate view carries the same trail.
#[tokio::test]
async fn the_failed_list_says_who_rejected_each_gate_and_through_what() {
    let w = world().await;
    let web = at_gate(&w, "acme", "web", "plain", "fix the login page").await;
    let docs = at_gate(&w, "acme", "docs", "plain", "new guide").await;
    let deploy = at_gate(&w, "acme", "web", "deploy", "ship 1.2").await;
    let secret = at_gate(&w, "acme", "secret", "plain", "rotate keys").await;
    let token = amys_token(&w.h).await;

    // Eight days ago: a plugin installation, since removed, rejected the
    // docs gate for amy.
    scarab_engine::reject_gate(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &docs,
        &StepId("approve".into()),
        "amy",
        "the docs build is red",
        Some(DelegationTrail {
            token_id: "tok-oauth".into(),
            token_kind: "oauth".into(),
            oauth_client: Some("claude.ai".into()),
            plugin_installation: Some("inst-removed".into()),
        }),
    )
    .await
    .unwrap();
    w.h.clock.advance(8 * DAY);

    // Today: bob rejects the web gate in his browser, and amy's API token
    // rejects the deploy gate.
    let bob = w.h.browser_session(scoped("bob")).await;
    let reason = json!({ "reason": "not today" });
    let (st, b) =
        w.h.cookie("POST", &reject_uri(&web), Some(reason.clone()), &bob)
            .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    w.h.clock.advance(1_000);
    let (st, b) =
        w.h.bearer("POST", &reject_uri(&deploy), Some(reason.clone()), &token)
            .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    // acme/secret's gate, rejected today too, is not bob's to see.
    scarab_engine::reject_gate(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &secret,
        &StepId("approve".into()),
        "amy",
        "no",
        None,
    )
    .await
    .unwrap();

    // The default window: the last 7 days.
    let (st, page) = w.h.cookie("GET", "/v1/gates/failed", None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(run_ids(&page), vec![deploy.0.clone(), web.0.clone()]);
    assert_eq!(page["total"], 2, "{page}");
    assert_eq!(page["expired_total"], 0, "{page}");
    assert_eq!(page["agent_total"], 1, "{page}");
    assert_eq!(page["latest_agent"]["run_id"], deploy.0.as_str(), "{page}");

    let g = row(&page, &web);
    assert_eq!(g["by"], "bob", "{g}");
    assert_eq!(g["reason"], "not today", "{g}");
    assert_eq!(g["kind"], "manual", "{g}");
    assert_eq!(g["project"], "web", "{g}");
    assert_eq!(g["run_title"], "fix the login page", "{g}");
    assert_eq!(g["outcome"], "rejected", "{g}");
    assert!(g["failed_at"].as_i64().is_some(), "{g}");
    assert!(
        g.get("via").is_none(),
        "a session's rejection has no trail: {g}"
    );

    let g = row(&page, &deploy);
    assert_eq!(g["by"], "amy", "{g}");
    assert_eq!(g["kind"], "environment_approval", "{g}");
    assert_eq!(g["environment"], "prod", "{g}");
    assert_eq!(g["via"]["token_kind"], "issued", "{g}");
    assert_eq!(g["via"]["token_id"], "tok-ci", "{g}");
    assert_eq!(g["via"]["token_name"], "ci-bot", "{g}");
    assert!(g["via"].get("plugin_installation").is_none(), "{g}");
    assert!(g["via"]["plugin_name"].is_null(), "{g}");

    // Nine days back: the plugin's rejection too, the newest agent one
    // still the token's.
    let since = w.h.now().await - 9 * DAY;
    let (st, page) =
        w.h.cookie(
            "GET",
            &format!("/v1/gates/failed?since={since}"),
            None,
            &bob,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(
        run_ids(&page),
        vec![deploy.0.clone(), web.0.clone(), docs.0.clone()]
    );
    assert_eq!(page["since"], since);
    assert_eq!(page["total"], 3, "{page}");
    assert_eq!(page["agent_total"], 2, "{page}");
    assert_eq!(page["latest_agent"]["run_id"], deploy.0.as_str(), "{page}");
    let g = row(&page, &docs);
    assert_eq!(g["by"], "amy", "{g}");
    assert_eq!(g["via"]["plugin_installation"], "inst-removed", "{g}");
    assert_eq!(g["via"]["oauth_client"], "claude.ai", "{g}");
    assert!(
        g["via"]["plugin_name"].is_null(),
        "a removed plugin has no name: {g}"
    );
    assert!(!run_ids(&page).contains(&secret.0), "{page}");

    // More than 30 days back is refused; another org is empty.
    let too_far = w.h.now().await - 31 * DAY;
    let (st, b) =
        w.h.cookie(
            "GET",
            &format!("/v1/gates/failed?since={too_far}"),
            None,
            &bob,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    let (st, page) =
        w.h.cookie("GET", "/v1/gates/failed?org=globex", None, &bob)
            .await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 0, "{page}");
    assert!(page["latest_agent"].is_null(), "{page}");

    // The rejected gates no longer wait.
    let (_, waiting) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(waiting["total"], 0, "{waiting}");

    // The Run page shows the token behind the deploy gate's rejection.
    let (st, run) =
        w.h.cookie("GET", &format!("/v1/runs/{}", deploy.0), None, &bob)
            .await;
    assert_eq!(st, StatusCode::OK, "{run}");
    let gate = run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "approve")
        .unwrap();
    let resolution = &gate["gate_resolution"];
    assert_eq!(resolution["passed"], false, "{resolution}");
    assert_eq!(resolution["by"], "amy", "{resolution}");
    assert_eq!(resolution["via"]["token_name"], "ci-bot", "{resolution}");
}

/// A gate nobody released within its `gate_expires_after` is listed with
/// the outcome `expired`, no `by` and the reason the expiry records, and
/// counts in `total` and `expired_total`. A plugin failing its own gate and
/// an external gate's token failing it are not a person's rejection and are
/// not listed.
#[tokio::test]
async fn the_failed_list_holds_expired_gates_but_not_a_system_s_fail() {
    let w = world().await;
    let expiring = at_gate(&w, "acme", "web", "expiring", "slow review").await;
    let by_plugin = at_gate(&w, "acme", "web", "plain", "plugin says no").await;
    let by_external = at_gate(&w, "acme", "web", "plain", "ticket closed").await;
    for (run, by) in [
        (&by_plugin, "plugin:inst-1"),
        (&by_external, "external:approve"),
    ] {
        scarab_engine::reject_gate(
            w.h.db.as_ref(),
            w.h.clock.as_ref() as &dyn Clock,
            run,
            &StepId("approve".into()),
            by,
            "failed by a system",
            None,
        )
        .await
        .unwrap();
    }

    // A minute and a second on, the scheduler expires the waiting gate.
    w.h.clock.advance(61_000);
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    for _ in 0..4 {
        sched.tick(&expiring).await.unwrap();
    }
    assert_eq!(
        w.h.db.run_status(&expiring).await.unwrap(),
        Some(RunStatus::Failed)
    );

    let bob = w.h.browser_session(scoped("bob")).await;
    let (st, page) = w.h.cookie("GET", "/v1/gates/failed", None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(run_ids(&page), vec![expiring.0.clone()], "{page}");
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["expired_total"], 1, "{page}");
    assert_eq!(page["agent_total"], 0, "{page}");
    assert!(page["latest_agent"].is_null(), "{page}");

    let g = row(&page, &expiring);
    assert_eq!(g["outcome"], "expired", "{g}");
    assert_eq!(g["kind"], "manual", "{g}");
    assert_eq!(g["step"], "approve", "{g}");
    assert_eq!(g["run_title"], "slow review", "{g}");
    assert_eq!(
        g["reason"], "not released within 60s of its needs finishing",
        "{g}"
    );
    assert!(g["failed_at"].as_i64().is_some(), "{g}");
    assert!(g.get("by").is_none_or(Value::is_null), "{g}");
    assert!(g.get("via").is_none_or(Value::is_null), "{g}");
}

/// An agent reading for bob with an API token limited to `run.read` sees
/// the same lists: the routes are `run.read`.
#[tokio::test]
async fn a_token_limited_to_run_read_reads_both_lists() {
    let w = world().await;
    let web = at_gate(&w, "acme", "web", "plain", "fix the login page").await;
    let plaintext = "scarab_pat_bob_0123456789abcdef0123456789abcdef".to_string();
    let now = w.h.now().await;
    let record = PrincipalToken {
        id: "tok-bob".into(),
        name: "bob's agent".into(),
        owner_subject: "bob".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Viewer,
        expires_at: now + 30 * DAY,
        created_by: "bob".into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: Some(vec!["run.read".into()]),
        audience: None,
        oauth_client: None,
    };
    w.h.tokens
        .put(&record, &record.stored_hash(&plaintext))
        .await
        .unwrap();

    let (st, page) =
        w.h.bearer("GET", "/v1/gates/waiting", None, &plaintext)
            .await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(run_ids(&page), vec![web.0.clone()]);
    // The token is a Viewer, but the gate waits on bob, who may decide it.
    assert_eq!(row(&page, &web)["can_act"], true, "{page}");
    let (st, page) =
        w.h.bearer("GET", "/v1/gates/failed", None, &plaintext)
            .await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(page["total"], 0, "{page}");
}

/// A Fork Run approval gate lists as `fork_approval` with the pull
/// request's author, even in a Run an Environment governs: it is never an
/// Environment approval gate.
#[tokio::test]
async fn a_fork_run_approval_gate_lists_with_the_fork_s_author() {
    let w = world().await;
    let db = w.h.db.as_ref();
    let run = RunId("r-fork".into());
    let gate = StepId("fork-approval".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.set_run_tenant(&run, "acme", "web").await.unwrap();
    db.allocate_run_number(&run, "acme", "web").await.unwrap();
    db.set_run_pipeline(&run, "ci").await.unwrap();
    db.set_run_trigger_title(&run, "Add a feature")
        .await
        .unwrap();
    db.set_run_origin(
        &run,
        "pull_request",
        Some("mallory"),
        Some("refs/pull/7/head"),
        None,
        Some(7),
        Some("main"),
        Some("feature"),
    )
    .await
    .unwrap();
    db.set_run_deploy_context(
        &run,
        &DeployContext {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
            git_ref: "refs/pull/7/head".into(),
            locked_out: false,
        },
    )
    .await
    .unwrap();
    db.store_run_ir(
        &run,
        &json!({ "ir_version": 1, "steps": [
            { "id": "fork-approval", "gate": "manual",
              "origin": [{ "kind": "fork_run_approval_gate", "name": "all", "content_hash": "" }] },
        ]}),
    )
    .await
    .unwrap();
    db.create_step_run(&run, &gate, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.set_step_gate(&run, &gate, "manual", None).await.unwrap();
    let now = w.h.now().await;
    db.record_attempt(
        &run,
        &gate,
        &Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(now),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
        },
    )
    .await
    .unwrap();
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    db.record_transition(&run, RunStatus::Running, RunStatus::Suspended)
        .await
        .unwrap();

    let bob = w.h.browser_session(scoped("bob")).await;
    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    let g = row(&page, &run);
    assert_eq!(g["kind"], "fork_approval", "{g}");
    assert_eq!(g["fork_author"], "mallory", "{g}");
    assert_eq!(g["run_title"], "Add a feature", "{g}");
    assert_eq!(g["pipeline"], "ci", "{g}");
    assert_eq!(g["reached_at"], now, "{g}");
    assert_eq!(g["can_act"], true, "{g}");
    assert_eq!(
        g["approvals"],
        json!({ "given": 0, "needed": 1, "by_viewer": false })
    );
}
