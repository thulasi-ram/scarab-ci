//! The dashboard's gate lists (git-bug ffedf7e): `GET /v1/gates/waiting` and
//! `GET /v1/gates/failed`, cross-org, listing only the Runs the caller may
//! read, with who rejected each gate and the DelegationTrail when a token or
//! a plugin installation acted for that person, and the gates that expired;
//! and the Run page's gate view carrying the same trail.
//!
//! The waiting list holds only the gates whose current wait the caller may
//! approve, by the rules the approve route applies.
//!
//! Hermetic: the in-memory stores, a `FakeForge` and a `FakeExecutor` (the
//! external ports), the real router, engine and authorization. bob is a
//! Member of `acme/web` and `acme/api` and a Viewer of `acme/docs`, and
//! holds nothing in `acme/secret` or in the org `globex`. amy owns `acme`.
//! dan is a Member of `acme/api`. `prod` has no approvers, except for
//! `acme/api`, whose overlay names amy and dan, both required.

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
use scarab_project::{
    EnvironmentGovernanceStore, EnvironmentProjectEligibility, EnvironmentProtectionRules,
};
use scarab_server::{dispatch_run, AdmissionPorts, DispatchKind};
use scarab_testkit::{
    FakeExecutor, FakeForge, InMemoryEnvironmentGovernance, InMemoryMemberGroups,
};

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
  - { id: approve, gate: { kind: manual, expires_after: 60 }, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

/// `lint` may fail with exit 1; the gate after it waits all the same.
const ALLOWED_YAML: &str = r#"
on:
  manual: {}
steps:
  - id: lint
    image: busybox
    command: ["true"]
    allow_failure: { exit_codes: [1] }
  - { id: approve, gate: manual, needs: [lint] }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

pub(super) struct World {
    pub(super) h: Harness,
    governance: Arc<InMemoryEnvironmentGovernance>,
    /// The member groups an approver list may name.
    groups: Arc<InMemoryMemberGroups>,
}

/// bob a Member of `acme/web` and `acme/api` and a Viewer of `acme/docs`,
/// dan a Member of `acme/api`; `prod` in both orgs, admitting every
/// Project, with amy and dan its approvers for `acme/api`.
pub(super) async fn world() -> World {
    let governance = Arc::new(
        InMemoryEnvironmentGovernance::new()
            .with_environment("acme", "prod", EnvironmentProjectEligibility::AllProjects)
            .with_environment("globex", "prod", EnvironmentProjectEligibility::AllProjects)
            .with_project_overlay(
                "acme",
                "api",
                "prod",
                EnvironmentProtectionRules {
                    approvers: vec!["amy".into(), "dan".into()],
                    ..EnvironmentProtectionRules::default()
                },
            ),
    );
    let groups = Arc::new(InMemoryMemberGroups::new(
        governance.clone(),
        Arc::new(scarab_testkit::InMemorySecurityEvents::new()),
    ));
    let (wired, named) = (governance.clone(), groups.clone());
    let h = harness_with(move |st| {
        st.with_environment_governance(wired)
            .with_member_groups(named)
    });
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
    for who in ["bob", "dan"] {
        h.grant(
            who,
            Scope::Project {
                org: "acme".into(),
                name: "api".into(),
            },
            Role::Member,
        )
        .await;
    }
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    World {
        h,
        governance,
        groups,
    }
}

/// Dispatch `pipeline` in `org/repo` with the Headline `title`, and drive it
/// to its `approve` gate.
pub(super) async fn at_gate(
    w: &World,
    org: &str,
    repo: &str,
    pipeline: &str,
    title: &str,
) -> RunId {
    at_gate_after(w, "carol", org, repo, pipeline, title, ExecState::Succeeded).await
}

/// [`at_gate`], started by `who`, the steps before the gate ending in
/// `outcome`.
async fn at_gate_after(
    w: &World,
    who: &str,
    org: &str,
    repo: &str,
    pipeline: &str,
    title: &str,
    outcome: ExecState,
) -> RunId {
    let forge = FakeForge::new()
        .with_file(".scarab/plain.yaml", PLAIN_YAML)
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/expiring.yaml", EXPIRING_YAML)
        .with_file(".scarab/allowed.yaml", ALLOWED_YAML)
        .with_commit(
            "refs/heads/main",
            "1234567890abcdef1234567890abcdef12345678",
        );
    let run = dispatch_run(
        &forge,
        w.h.db.as_ref(),
        w.h.clock.as_ref(),
        AdmissionPorts::governance(Some(w.governance.as_ref())),
        who.into(),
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
        exec.script_outcome(outcome.clone());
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
pub(super) async fn amys_token(h: &Harness) -> String {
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

pub(super) fn reject_uri(run: &RunId) -> String {
    format!("/v1/runs/{}/gates/approve/reject", run.0)
}

fn approve_uri(run: &RunId) -> String {
    format!("/v1/runs/{}/gates/approve/approve", run.0)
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

/// A gate whose need is an allowed failure waits as after a success: the
/// Run says it waits on it in the runs list, and it is in the waiting list.
#[tokio::test]
async fn a_gate_behind_an_allowed_failure_is_waited_on() {
    let w = world().await;
    let failed = ExecState::Failed {
        exit_code: Some(1),
        class: scarab_engine::ports::FailureClass::Step,
        cause: None,
    };
    let run = at_gate_after(
        &w,
        "carol",
        "acme",
        "web",
        "allowed",
        "lint is noisy",
        failed,
    )
    .await;
    let bob = w.h.browser_session(scoped("bob")).await;

    let (st, list) = w.h.cookie("GET", "/v1/runs", None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    let listed = list["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == run.0.as_str())
        .unwrap_or_else(|| panic!("{} is not listed: {list}", run.0));
    assert_eq!(
        listed["waiting_for"],
        json!({ "step": "approve", "kind": "manual" }),
        "{listed}"
    );

    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(row(&page, &run)["step"], "approve", "{page}");
}

/// bob's waiting list holds the gates he may approve, with each Run's
/// label, the gate's kind and the approvals so far: a repository he only
/// reads, a repository he cannot read and an org he is not in hold none of
/// his.
#[tokio::test]
async fn the_waiting_list_holds_the_gates_the_caller_may_approve() {
    let w = world().await;
    let web = at_gate(&w, "acme", "web", "plain", "fix the login page").await;
    w.h.clock.advance(1_000);
    let docs = at_gate(&w, "acme", "docs", "plain", "new guide").await;
    w.h.clock.advance(1_000);
    let css = at_gate(&w, "acme", "web", "plain", "tidy the css").await;
    w.h.clock.advance(1_000);
    let deploy = at_gate(&w, "acme", "web", "deploy", "ship 1.2").await;
    let secret = at_gate(&w, "acme", "secret", "plain", "rotate keys").await;
    let other = at_gate(&w, "globex", "app", "plain", "globex change").await;
    let bob = w.h.browser_session(scoped("bob")).await;

    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    // Newest wait first; acme/secret and globex are not bob's to see, and
    // he only reads acme/docs.
    assert_eq!(
        run_ids(&page),
        vec![deploy.0.clone(), css.0.clone(), web.0.clone()],
        "{page}"
    );
    assert_eq!(page["total"], 3, "{page}");
    assert!(page.get("next").is_none(), "{page}");
    for hidden in [&secret, &other, &docs] {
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
    assert!(g.get("can_act").is_none(), "{g}");
    assert_eq!(g["approvals"], json!({ "given": 0, "needed": 1 }));

    // An Environment approval gate of an Environment with no approvers:
    // any writer approves it.
    let g = row(&page, &deploy);
    assert_eq!(g["kind"], "environment_approval", "{g}");
    assert_eq!(g["environment"], "prod", "{g}");
    assert_eq!(g["approvals"]["needed"], 1, "{g}");

    // amy, who owns acme, is waited on for the docs gate.
    let amy = w.h.browser_session(scoped("amy")).await;
    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &amy).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert!(run_ids(&page).contains(&docs.0), "{page}");

    // Pages of two: the totals are the whole list's on each page.
    let (st, first) =
        w.h.cookie("GET", "/v1/gates/waiting?limit=2", None, &bob)
            .await;
    assert_eq!(st, StatusCode::OK, "{first}");
    assert_eq!(run_ids(&first), vec![deploy.0.clone(), css.0.clone()]);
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
    // A misspelt parameter is refused, not read as no filter (flow audit
    // 0.14.0 L19).
    for uri in ["/v1/gates/waiting?orgs=globex", "/v1/gates/failed?snice=0"] {
        let (st, _) = w.h.cookie("GET", uri, None, &bob).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}");
    }

    // With `prod` gone, the deploy's gate is held: no approval releases
    // it, so it waits on nobody. The gates of Runs no Environment governs
    // still wait.
    w.governance.remove_environment("acme", "prod");
    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(run_ids(&page), vec![css.0.clone(), web.0.clone()], "{page}");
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
        scarab_engine::GateRejection {
            by: "amy",
            reason: "the docs build is red",
            via: Some(DelegationTrail {
                token_id: "tok-oauth".into(),
                token_name: None,
                token_kind: "oauth".into(),
                oauth_client: Some("claude.ai".into()),
                plugin_installation: Some("inst-removed".into()),
            }),
            wait: None,
        },
    )
    .await
    .unwrap();
    w.h.clock.advance(8 * DAY);

    // Today: bob rejects the web gate in his browser, and amy's API token
    // rejects the deploy gate.
    let bob = w.h.browser_session(scoped("bob")).await;
    let reason = crate::common::reject_body(w.h.db.as_ref(), &web, "approve", "not today").await;
    let (st, b) =
        w.h.cookie("POST", &reject_uri(&web), Some(reason), &bob)
            .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    w.h.clock.advance(1_000);
    let reason = crate::common::reject_body(w.h.db.as_ref(), &deploy, "approve", "not today").await;
    let (st, b) =
        w.h.bearer("POST", &reject_uri(&deploy), Some(reason), &token)
            .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    // acme/secret's gate, rejected today too, is not bob's to see.
    scarab_engine::reject_gate(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &secret,
        &StepId("approve".into()),
        scarab_engine::GateRejection {
            by: "amy",
            reason: "no",
            via: None,
            wait: None,
        },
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

    // The record keeps the name when the sweep has deleted the expired token.
    let later = w.h.now().await + 31 * DAY;
    let deleted = w.h.tokens.delete_ended_tokens(later, 0, 10).await;
    assert_eq!(deleted.unwrap(), 1);
    let (_, page) = w.h.cookie("GET", "/v1/gates/failed", None, &bob).await;
    let g = row(&page, &deploy);
    assert_eq!(g["via"]["token_name"], "ci-bot", "{g}");
}

/// A gate nobody released within its `gate.expires_after` is listed with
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
            scarab_engine::GateRejection {
                by,
                reason: "failed by a system",
                via: None,
                wait: None,
            },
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
    // The token is a Viewer, but the gate waits on bob, who may approve it.
    assert_eq!(run_ids(&page), vec![web.0.clone()]);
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
            environment_id: None,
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
            exit_code: None,
            allowed_failure: false,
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
    assert_eq!(g["approvals"], json!({ "given": 0, "needed": 1 }));

    // Any writer of the repository releases it; a reader may not.
    w.h.grant(
        "vic",
        Scope::Project {
            org: "acme".into(),
            name: "web".into(),
        },
        Role::Viewer,
    )
    .await;
    let vic = w.h.browser_session(scoped("vic")).await;
    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &vic).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert!(!run_ids(&page).contains(&run.0), "{page}");
}

/// An Environment approval gate of an Environment with approvers waits on
/// its approvers, not on a writer who is not one; once an approver
/// approved, it no longer waits on them, and the other approver sees the
/// approval counted. A writer who is not an approver is refused (flow audit
/// B4), and the list counts nothing for them.
#[tokio::test]
async fn an_environment_approval_gate_waits_on_its_approvers_only() {
    let w = world().await;
    let run = at_gate(&w, "acme", "api", "deploy", "ship the api").await;
    let amy = w.h.browser_session(scoped("amy")).await;
    let dan = w.h.browser_session(scoped("dan")).await;
    let bob = w.h.browser_session(scoped("bob")).await;
    let waiting = |s: &Sess| {
        let s = s.clone();
        let h = &w.h;
        async move {
            let (st, page) = h.cookie("GET", "/v1/gates/waiting", None, &s).await;
            assert_eq!(st, StatusCode::OK, "{page}");
            page
        }
    };

    for s in [&amy, &dan] {
        let page = waiting(s).await;
        let g = row(&page, &run);
        assert_eq!(g["kind"], "environment_approval", "{g}");
        assert_eq!(g["approvals"], json!({ "given": 0, "needed": 2 }), "{g}");
    }
    let page = waiting(&bob).await;
    assert!(!run_ids(&page).contains(&run.0), "{page}");
    assert_eq!(page["total"], 0, "{page}");

    // amy approves after a step-up (the Environment has approvers), which
    // does not release the gate; bob, who is not an approver, is refused
    // before any step-up.
    let mut soft = passkey();
    w.h.enroll(&amy, &mut soft, "Laptop").await;
    w.h.open_window(&amy, &mut soft).await;
    let (st, b) =
        w.h.cookie(
            "POST",
            &approve_uri(&run),
            Some(crate::common::approve_body(w.h.db.as_ref(), &run, "approve").await),
            &amy,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(b["released"], false, "{b}");
    let (st, b) =
        w.h.cookie(
            "POST",
            &approve_uri(&run),
            Some(crate::common::approve_body(w.h.db.as_ref(), &run, "approve").await),
            &bob,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["code"], "not_an_approver", "{b}");

    let page = waiting(&amy).await;
    assert!(!run_ids(&page).contains(&run.0), "amy approved: {page}");
    let page = waiting(&dan).await;
    assert_eq!(
        row(&page, &run)["approvals"],
        json!({ "given": 1, "needed": 2 }),
        "bob's approval does not count: {page}"
    );
    let page = waiting(&bob).await;
    assert!(!run_ids(&page).contains(&run.0), "{page}");
}

/// amy, who started the Run, is one of its two approvers, and the Environment
/// refuses self-approval.
/// Kills: a gate on the list of someone whose approval is then refused, one
/// that is on nobody's, and a list that asks the store once for each gate.
#[tokio::test]
async fn a_gate_is_not_listed_for_the_approver_who_started_the_run() {
    let w = world().await;
    let mut baseline = EnvironmentProtectionRules::default();
    baseline.approval_gate.self_approval = scarab_project::SelfApproval::Refuse;
    w.governance
        .change_environment_governance(
            scarab_project::EnvironmentGovernanceChange::Baseline {
                org: "acme",
                environment: "prod",
                rules: &baseline,
                expected: None,
            },
            "seed",
            0,
            None,
        )
        .await
        .unwrap();
    let done = ExecState::Succeeded;
    let run = at_gate_after(
        &w,
        "amy",
        "acme",
        "api",
        "deploy",
        "ship the api",
        done.clone(),
    )
    .await;
    let next = at_gate_after(&w, "amy", "acme", "api", "deploy", "ship it again", done).await;
    for (who, waits, reads) in [("amy", false, 1), ("dan", true, 2)] {
        let s = w.h.browser_session(scoped(who)).await;
        let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &s).await;
        assert_eq!(st, StatusCode::OK, "{page}");
        for r in [&run, &next] {
            assert_eq!(run_ids(&page).contains(&r.0), waits, "{who}: {page}");
        }
        assert_eq!(w.h.db.ask_reads(), reads, "{who}");
        if waits {
            let approvals = json!({ "given": 0, "needed": 1 });
            assert_eq!(row(&page, &run)["approvals"], approvals, "{page}");
        }
    }
}

/// amy and dan both approved, but the gate was not released: the approval
/// that completed them could not count the other. It is listed for both, who
/// may approve again, and not for a writer who is no approver. Once the
/// approvals met the rules, a wait timer releases it, and nobody is asked.
/// Kills: a gate that has its approvals and is on nobody's list.
#[tokio::test]
async fn a_gate_with_its_approvals_that_nothing_releases_is_listed_for_its_approvers() {
    let w = world().await;
    let run = at_gate(&w, "acme", "api", "deploy", "ship the api").await;
    let (db, gate) = (w.h.db.as_ref(), StepId("approve".into()));
    for who in ["amy", "dan"] {
        scarab_engine::record_gate_approval(db, w.h.clock.as_ref(), &run, &gate, who, None, None)
            .await
            .unwrap();
    }
    let listed = |who: &'static str| {
        let (h, run) = (&w.h, &run);
        async move {
            let who = h.browser_session(scoped(who)).await;
            let (st, page) = h.cookie("GET", "/v1/gates/waiting", None, &who).await;
            assert_eq!(st, StatusCode::OK, "{page}");
            let listed = run_ids(&page).contains(&run.0);
            listed.then(|| row(&page, run)["approvals"].clone())
        }
    };
    let both = Some(json!({ "given": 2, "needed": 2 }));
    assert_eq!(listed("amy").await, both);
    assert_eq!(listed("dan").await, both);
    assert_eq!(listed("bob").await, None);

    db.append_event(&scarab_engine::EventKind {
        version: scarab_engine::EVENT_VERSION,
        run: run.clone(),
        kind: scarab_engine::EventPayload::EnvironmentApprovalMet {
            step: gate,
            approvers: vec!["amy".into(), "dan".into()],
            required: None,
            release_at: w.h.clock.now().await.0 + 60_000,
        },
        at: w.h.clock.now().await,
    })
    .await
    .unwrap();
    assert_eq!(listed("amy").await, None, "its wait timer runs");
}

/// A gate that waits on a member group is listed for the people in it and
/// for nobody else, and the list reads the groups once for the Environments
/// it asks about in two Projects. Someone who is not in the group is
/// refused before a passkey is asked of them.
#[tokio::test]
async fn a_gate_waiting_on_a_group_is_listed_for_its_members() {
    let w = world().await;
    let deployers = "~g_00000000000000000000000000000001";
    w.groups.seed("acme", deployers, "deployers", &["dan"]);
    for project in ["api", "web"] {
        w.governance
            .change_environment_governance(
                scarab_project::EnvironmentGovernanceChange::ProjectOverlay {
                    overlay: &scarab_project::EnvironmentProjectOverlay {
                        org: "acme".into(),
                        project: project.into(),
                        environment: "prod".into(),
                        rules: EnvironmentProtectionRules {
                            approvers: vec![deployers.into()],
                            ..EnvironmentProtectionRules::default()
                        },
                    },
                    expected: None,
                },
                "seed",
                0,
                None,
            )
            .await
            .unwrap();
    }
    w.h.grant("dan", Scope::Org("acme".into()), Role::Member)
        .await;
    let api = at_gate(&w, "acme", "api", "deploy", "ship the api").await;
    let web = at_gate(&w, "acme", "web", "deploy", "ship the web").await;
    let dan = w.h.browser_session(scoped("dan")).await;
    let bob = w.h.browser_session(scoped("bob")).await;

    let read_before = w.groups.reads();
    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &dan).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(w.groups.reads() - read_before, 1);
    for run in [&api, &web] {
        assert_eq!(
            row(&page, run)["approvals"],
            json!({ "given": 0, "needed": 1 }),
            "{page}"
        );
    }
    let (_, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(page["total"], 0, "{page}");

    let body = crate::common::approve_body(w.h.db.as_ref(), &api, "approve").await;
    let (st, b) =
        w.h.cookie("POST", &approve_uri(&api), Some(body), &bob)
            .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["code"], "not_an_approver", "{b}");
}

/// More open waits than one request reads (1000).
const OVER_THE_SCAN: usize = 1001;

/// `n` tenanted Runs of `org/project`, still going, each with one gate of
/// `kind` whose wait opened at `from`, `from + 1`, …: newer than any gate
/// `at_gate` drove to before `from`.
async fn open_waits(h: &Harness, org: &str, project: &str, kind: &str, n: usize, from: i64) {
    let db = h.db.as_ref();
    let gate = StepId("approve".into());
    for i in 0..n {
        let run = RunId(format!("r-{org}-{project}-{kind}-{i}"));
        db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
        db.set_run_tenant(&run, org, project).await.unwrap();
        db.create_step_run(&run, &gate, None, &[], Timestamp(0))
            .await
            .unwrap();
        db.set_step_gate(&run, &gate, kind, None).await.unwrap();
        db.record_attempt(
            &run,
            &gate,
            &Attempt {
                id: AttemptId("a1".into()),
                started_at: Timestamp(from + i as i64),
                failure: None,
                failure_detail: None,
                outcome: AttemptOutcome::Running,
                exit_code: None,
                allowed_failure: false,
            },
        )
        .await
        .unwrap();
        db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
            .await
            .unwrap();
    }
}

/// Another org's open waits, however many, take no part in what the caller
/// is shown: bob's gate is listed, and his list is not cut.
#[tokio::test]
async fn another_org_s_open_waits_do_not_hide_the_caller_s_gate() {
    let w = world().await;
    let web = at_gate(&w, "acme", "web", "plain", "fix the login page").await;
    let now = w.h.now().await;
    open_waits(&w.h, "globex", "app", "manual", OVER_THE_SCAN, now + 1).await;
    // A repository of bob's own org he cannot read counts no more.
    open_waits(&w.h, "acme", "secret", "manual", OVER_THE_SCAN, now + 1).await;
    let bob = w.h.browser_session(scoped("bob")).await;

    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(run_ids(&page), vec![web.0.clone()], "{}", page["total"]);
    assert_eq!(page["total"], 1);
    assert!(page.get("truncated").is_none(), "{}", page["total"]);
}

/// Timer and plugin gates never list, so their waits do not use up what one
/// request reads, even in a repository the caller may approve in.
#[tokio::test]
async fn timer_and_plugin_waits_do_not_use_up_the_scan() {
    let w = world().await;
    let web = at_gate(&w, "acme", "web", "plain", "fix the login page").await;
    let now = w.h.now().await;
    open_waits(&w.h, "acme", "web", "timer", 600, now + 1).await;
    open_waits(&w.h, "acme", "web", "plugin", 401, now + 1).await;
    let bob = w.h.browser_session(scoped("bob")).await;

    let (st, page) = w.h.cookie("GET", "/v1/gates/waiting", None, &bob).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(run_ids(&page), vec![web.0.clone()], "{}", page["total"]);
    assert!(page.get("truncated").is_none(), "{}", page["total"]);
}

/// More gates waiting on the caller than one request reads: the list holds
/// the newest of them and says it was cut.
#[tokio::test]
async fn a_waiting_list_longer_than_the_scan_says_it_was_cut() {
    let w = world().await;
    let now = w.h.now().await;
    open_waits(&w.h, "acme", "web", "manual", OVER_THE_SCAN, now).await;
    let bob = w.h.browser_session(scoped("bob")).await;

    let (st, page) =
        w.h.cookie("GET", "/v1/gates/waiting?limit=1", None, &bob)
            .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(page["truncated"], true, "{}", page["total"]);
    assert_eq!(page["total"], 1000);
    let newest = format!("r-acme-web-manual-{}", OVER_THE_SCAN - 1);
    assert_eq!(run_ids(&page), vec![newest]);
}

/// `truncated` on the failed list counts only what the caller may read: an
/// org they hold nothing in, or a repository they cannot read, with more
/// failed gates than one request reads, does not cut their list, asked for
/// across orgs or for that org.
#[tokio::test]
async fn the_failed_list_is_not_cut_by_gates_the_caller_cannot_read() {
    let w = world().await;
    let now = w.h.now().await;
    let gate = StepId("approve".into());
    for (org, project) in [("globex", "app"), ("acme", "secret")] {
        for i in 0..OVER_THE_SCAN {
            let run = RunId(format!("r-{org}-{project}-{i}"));
            w.h.db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
            w.h.db.set_run_tenant(&run, org, project).await.unwrap();
            w.h.db
                .append_event(&scarab_engine::EventKind {
                    version: scarab_engine::EVENT_VERSION,
                    run: run.clone(),
                    kind: scarab_engine::EventPayload::GateResolved {
                        step: gate.clone(),
                        attempt: AttemptId("a1".into()),
                        passed: false,
                        reason: Some("no".into()),
                        deployment: None,
                        by: Some("zed".into()),
                        via: None,
                        condition: None,
                    },
                    at: Timestamp(now),
                })
                .await
                .unwrap();
        }
    }
    let bob = w.h.browser_session(scoped("bob")).await;
    for uri in [
        "/v1/gates/failed",
        "/v1/gates/failed?org=globex",
        "/v1/gates/failed?org=acme",
    ] {
        let (st, page) = w.h.cookie("GET", uri, None, &bob).await;
        assert_eq!(st, StatusCode::OK, "{uri}");
        assert_eq!(page["total"], 0, "{uri}");
        assert!(
            page.get("truncated").is_none(),
            "{uri}: {}",
            page["truncated"]
        );
    }
}
