//! A gate approval needs a step-up only when the run's Environment has
//! approvers (or, fail-closed, cannot be resolved). Hermetic: in-memory
//! governance and Db, like `environments/admission.rs`.

use scarab_project::EnvironmentGovernanceChange;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{Clock, RunId, RunStatus, Scheduler, StepId, StepStatus};
use scarab_forge::RepoRef;
use scarab_identity::{ApiToken, ApiTokenStore, Role, Scope};
use scarab_project::{EnvironmentGovernanceStore, EnvironmentProjectEligibility};
use scarab_server::{dispatch_run, DispatchKind};
use scarab_testkit::{FakeExecutor, FakeForge, InMemoryEnvironmentGovernance};

use crate::step_up_harness::*;

use super::{rules, signed_in_admin, strings};

/// A deploy into `prod` with an approval gate (its `ship` uses prod's
/// authority, ADR-0078 §1), and a plain pipeline with one.
const DEPLOY_YAML: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#;

/// A "QA signs off" gate in `prod` that guards nothing of prod's: a plain
/// gate (ADR-0078 §1).
const QA_YAML: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: smoke, image: busybox, command: ["true"], needs: [approve] }
"#;

const PLAIN_YAML: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

fn forge() -> FakeForge {
    FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/plain.yaml", PLAIN_YAML)
        .with_file(".scarab/qa.yaml", QA_YAML)
        .with_commit(
            "refs/heads/main",
            "1234567890abcdef1234567890abcdef12345678",
        )
}

fn prod_governance() -> Arc<InMemoryEnvironmentGovernance> {
    Arc::new(InMemoryEnvironmentGovernance::new().with_environment(
        "acme",
        "prod",
        EnvironmentProjectEligibility::AllProjects,
    ))
}

fn gated(governance: Arc<InMemoryEnvironmentGovernance>) -> Harness {
    harness_with(move |st| st.with_environment_governance(governance))
}

/// Dispatch `pipeline` and drive it to its approval gate.
async fn at_gate(h: &Harness, governance: &InMemoryEnvironmentGovernance, pipeline: &str) -> RunId {
    let run = dispatch_run(
        &forge(),
        h.db.as_ref(),
        h.clock.as_ref(),
        scarab_server::AdmissionPorts::governance(Some(governance)),
        "bob".into(),
        RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        "refs/heads/main".into(),
        pipeline.into(),
        std::collections::BTreeMap::new(),
        DispatchKind::Manual,
        None,
    )
    .await
    .expect("admitted");
    let exec = FakeExecutor::new();
    for _ in 0..4 {
        exec.script_outcome(ExecState::Succeeded);
    }
    let sched = Scheduler::new(
        h.db.as_ref(),
        h.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    for _ in 0..6 {
        sched.tick(&run).await.unwrap();
        if h.db.run_status(&run).await.unwrap() == Some(RunStatus::Suspended) {
            break;
        }
    }
    assert_eq!(
        h.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended)
    );
    run
}

fn approve_uri(run: &RunId) -> String {
    format!("/v1/runs/{}/gates/approve/approve", run.0)
}

/// The body that approves the `approve` gate's open wait.
async fn approve_body(h: &Harness, run: &RunId) -> Value {
    crate::common::approve_body(h.db.as_ref(), run, "approve").await
}

async fn approvals(h: &Harness, run: &RunId) -> Vec<String> {
    scarab_engine::gate_approvers(&h.db.events(run).await.unwrap(), &StepId("approve".into()))
}

async fn gate_status(h: &Harness, run: &RunId) -> StepStatus {
    h.db.steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step == StepId("approve".into()))
        .unwrap()
        .status
}

async fn require_approvers(governance: &InMemoryEnvironmentGovernance, approvers: &[&str]) {
    governance
        .change_environment_governance(
            EnvironmentGovernanceChange::Baseline {
                org: "acme",
                environment: "prod",
                rules: &rules(approvers, &[]),
                expected: None,
            },
            "seed",
            0,
            None,
        )
        .await
        .unwrap();
}

/// An approval on a gate of an Environment with approvers is a crown jewel:
/// refused — and NOT recorded — until a window is open; then it releases.
#[tokio::test]
async fn approving_a_gate_of_an_environment_with_approvers_needs_a_step_up() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, mut soft) = signed_in_admin(&h).await;
    let run = at_gate(&h, &governance, "deploy").await;
    require_approvers(&governance, &["amy"]).await;

    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_step_up(st, &b, "window");
    assert_eq!(b["op"], "gate.approve");
    assert!(
        approvals(&h, &run).await.is_empty(),
        "a refused approval is never recorded"
    );

    h.open_window(&s, &mut soft).await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(b["released"], true, "{b}");
    assert_eq!(approvals(&h, &run).await, strings(&["amy"]));
}

/// Flow audit B4 (062187a): on an Environment approval gate, someone who is
/// not one of the Environment's approvers is refused with the reason,
/// before any passkey is asked of them, and nothing is recorded. The
/// refusal does not name the approvers: approving takes Write on the
/// repository, and reading the Environment's approvers takes Read on the
/// org, which a Project role or a repository's API token does not give. The
/// approvals the 202 lists are only the ones that count: an approval a
/// non-approver left on the wait (recorded by an older server) is not one.
#[tokio::test]
async fn a_non_approver_is_refused_before_a_step_up_and_not_counted() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, mut soft) = signed_in_admin(&h).await;
    let run = at_gate(&h, &governance, "deploy").await;
    require_approvers(&governance, &["carol", "dan"]).await;

    let refused = |st: StatusCode, b: &Value| {
        assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
        assert_eq!(b["code"], "not_an_approver", "{b}");
        assert_eq!(
            b["message"], "`amy` is not an approver of `prod`, so their approval would not count",
            "{b}"
        );
    };
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    refused(st, &b);
    assert!(approvals(&h, &run).await.is_empty());
    assert!(
        h.events_of("step_up.refused").is_empty(),
        "no passkey is asked of someone whose approval cannot count"
    );
    // Nor once a window is open.
    h.open_window(&s, &mut soft).await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    refused(st, &b);
    assert!(approvals(&h, &run).await.is_empty());

    // An approval amy left before this check existed stays in the journal
    // and counts for nothing: carol's 202 lists carol's alone.
    scarab_engine::record_gate_approval(
        h.db.as_ref(),
        h.clock.as_ref(),
        &run,
        &StepId("approve".into()),
        "amy",
        None,
        None,
    )
    .await
    .unwrap();
    h.grant("carol", Scope::Org("acme".into()), Role::Owner)
        .await;
    let carol = h.browser_session(owner("carol")).await;
    let mut carols = passkey();
    h.enroll(&carol, &mut carols, "Laptop").await;
    h.open_window(&carol, &mut carols).await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &carol,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(b["released"], false, "{b}");
    assert_eq!(b["approvals"], json!(["carol"]), "{b}");
}

/// A plain gate in a governed Run, and a plain gate in a Run no Environment
/// governs, take the approval of anyone with write on the repository: an
/// Environment's approvers are not asked there.
#[tokio::test]
async fn a_plain_gate_takes_a_non_approvers_approval() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, _soft) = signed_in_admin(&h).await;
    require_approvers(&governance, &["carol"]).await;
    for pipeline in ["qa", "plain"] {
        let run = at_gate(&h, &governance, pipeline).await;
        let (st, b) = h
            .cookie(
                "POST",
                &approve_uri(&run),
                Some(approve_body(&h, &run).await),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{pipeline}: {b}");
        assert_eq!(b["released"], true, "{pipeline}: {b}");
    }
}

/// An Environment with no approvers, or a plain gate: no step-up, even for
/// a caller with no passkey at all.
#[tokio::test]
async fn approving_a_gate_without_approvers_or_environment_is_exempt() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;

    let deploy = at_gate(&h, &governance, "deploy").await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&deploy),
            Some(approve_body(&h, &deploy).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(gate_status(&h, &deploy).await, StepStatus::Succeeded);

    let plain = at_gate(&h, &governance, "plain").await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&plain),
            Some(approve_body(&h, &plain).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(gate_status(&h, &plain).await, StepStatus::Succeeded);

    assert!(h.events_of("step_up.refused").is_empty());
}

/// ADR-0078 §1: in an Environment with approvers, a `manual` gate with no
/// Step after it that uses the Environment's authority is a plain gate. Its
/// approval needs no step-up and releases it at once.
#[tokio::test]
async fn approving_a_plain_gate_in_a_governed_run_is_exempt() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, _soft) = signed_in_admin(&h).await;
    require_approvers(&governance, &["carol"]).await;
    let run = at_gate(&h, &governance, "qa").await;

    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    assert_eq!(b["released"], true, "{b}");
    assert_eq!(gate_status(&h, &run).await, StepStatus::Succeeded);
    assert!(h.events_of("step_up.refused").is_empty());
}

/// A deploy whose Environment is gone cannot be judged: fail-closed, a
/// step-up — the approval would count if the Environment came back. With
/// one, the approval is recorded and the gate holds (409), as before.
#[tokio::test]
async fn approving_a_gate_of_a_deleted_environment_needs_a_step_up() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, mut soft) = signed_in_admin(&h).await;
    let run = at_gate(&h, &governance, "deploy").await;
    governance.remove_environment("acme", "prod");

    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_step_up(st, &b, "window");
    assert!(approvals(&h, &run).await.is_empty());

    h.open_window(&s, &mut soft).await;
    let (st, b) = h
        .cookie(
            "POST",
            &approve_uri(&run),
            Some(approve_body(&h, &run).await),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert_eq!(approvals(&h, &run).await, strings(&["amy"]));
    assert_ne!(gate_status(&h, &run).await, StepStatus::Succeeded);
}

/// The tightening operations never ask: reject and cancel (on a gate whose
/// Environment has approvers), plugin uninstall and kill, token revoke.
#[tokio::test]
async fn exempt_operations_never_need_a_step_up() {
    let governance = prod_governance();
    let h = gated(governance.clone());
    let (s, _soft) = signed_in_admin(&h).await;
    let rejected = at_gate(&h, &governance, "deploy").await;
    let cancelled = at_gate(&h, &governance, "deploy").await;
    require_approvers(&governance, &["amy"]).await;

    let (st, b) = h
        .cookie(
            "POST",
            &format!("/v1/runs/{}/gates/approve/reject", rejected.0),
            Some(
                crate::common::reject_body(h.db.as_ref(), &rejected, "approve", "not today").await,
            ),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");

    let (st, b) = h
        .cookie(
            "POST",
            &format!("/v1/runs/{}/cancel", cancelled.0),
            None,
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");

    let now = h.now().await;
    h.tokens
        .put(
            &ApiToken {
                id: "tok-1".into(),
                name: "ci".into(),
                owner_subject: "amy".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Member,
                expires_at: now + 86_400_000,
                created_by: "amy".into(),
                created_at: now,
                last_used_at: None,
                use_count: 0,
                revoked_at: None,
                kind: scarab_identity::PrincipalTokenKind::Issued,
                operations: None,
                audience: None,
                oauth_client: None,
            },
            "hash-1",
        )
        .await
        .unwrap();
    let (st, b) = h
        .cookie("DELETE", "/v1/orgs/acme/tokens/tok-1", None, &s)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");

    for (method, uri) in [
        ("DELETE", "/v1/orgs/acme/plugins/argocd"),
        ("POST", "/v1/orgs/acme/plugins/argocd/kill"),
    ] {
        let (st, b) = h.cookie(method, uri, None, &s).await;
        assert!(!is_step_up(st, &b), "{method} {uri}: {st} {b}");
    }

    assert!(h.events_of("step_up.refused").is_empty());
}
