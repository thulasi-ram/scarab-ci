//! The Environment approval gate (ADR-0078; git-bug cd43bf3, 2b94989,
//! 220917f), end to end over the dispatch path, the scheduler and the API:
//!
//! - an Environment with approvers adds one `manual` gate in front of the
//!   Steps that use its authority when the pipeline has none, and nothing
//!   that uses the authority runs before an approver releases it;
//! - in missing-gate mode `refuse` the Run is refused instead, naming the
//!   YAML to add;
//! - only a `manual` gate with an authority Step after it needs the
//!   approvers; any other is released by the first approval;
//! - the wait timer holds the gate after the approvals are in, and the
//!   scheduler releases it when the timer runs out;
//! - every launch of an authority Step checks the approval again: the ref,
//!   the approver set and the approval's age, and that an approval gate is
//!   upstream at all (an external gate never is one).
//!
//! Hermetic: in-memory Db, governance and forge, a fake clock and executor.

mod forge_teams;
mod groups;
mod self_approval;

use scarab_project::EnvironmentGovernanceChange;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{Clock, Db, FailureKind, RunId, RunStatus, Scheduler, StepId, StepStatus};
use scarab_forge::RepoRef;
use scarab_project::{
    ApprovalGateRules, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProtectionRules, MissingGateMode,
};
use scarab_server::{
    dispatch_run, router, AppState, DispatchError, DispatchKind, LogService,
    SecretInjectingExecutor,
};
use scarab_testkit::{
    FakeClock, FakeExecutor, FakeForge, FakeSecrets, InMemoryDb, InMemoryEnvironmentGovernance,
    InMemoryObjectStore,
};

/// The principal an API call is made as with auth off.
const ME: &str = "anonymous";

/// A deploy with no gate: the Environment must add one.
const UNGATED: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [build] }
"#;

/// A "QA signs off" gate in front of a smoke test that holds nothing of
/// prod's, and an approval gate in front of the deploy.
const TWO_GATES: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: qa, gate: manual, needs: [build] }
  - { id: smoke, image: busybox, command: ["true"], needs: [qa] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#;

/// A deploy behind an approval gate the author wrote.
const GATED: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#;

/// A deploy behind an external gate only.
const EXTERNAL: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: change, gate: external, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [change] }
"#;

fn rules(approvers: &[&str]) -> EnvironmentProtectionRules {
    EnvironmentProtectionRules {
        approvers: approvers.iter().map(|a| a.to_string()).collect(),
        ..Default::default()
    }
}

struct Stack {
    db: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    governance: Arc<InMemoryEnvironmentGovernance>,
    exec: Arc<FakeExecutor>,
    /// Where the launch records its `step.admit` decisions.
    policies: Arc<scarab_testkit::InMemoryPolicies>,
    app: axum::Router,
    /// Who the people are, for a test that links accounts; `None` compares
    /// the names as they are.
    identities: Option<Arc<dyn scarab_identity::IdentityStore>>,
    /// The snapshot oracle the scheduler resolves cache key files through;
    /// `None` turns every Cache off.
    snapshots: Option<Arc<FilesOracle>>,
    /// Role bindings, owners entries and the org security log a timer
    /// release reads whether an approval still counts from; `None` counts
    /// every approval of an approver on the list (authentication off).
    standing: Option<Standing>,
}

/// What [`Stack::standing`] reads.
struct Standing {
    rbac: Arc<scarab_testkit::InMemoryRbac>,
    owners: Vec<String>,
    security_events: Arc<scarab_testkit::InMemorySecurityEvents>,
    /// The member groups the approvers may name; none unless a test seeds
    /// one.
    groups: Arc<scarab_testkit::InMemoryMemberGroups>,
    /// The forge teams the approvers may name, when a test has some.
    teams: Option<forge_teams::Teams>,
}

/// A snapshot oracle over fixed `(root, path) → blob hash` entries.
struct FilesOracle(std::collections::HashMap<(String, String), String>);

#[async_trait::async_trait]
impl scarab_engine::ports::WorkspaceSnapshots for FilesOracle {
    async fn snapshot_present(&self, _root: &str) -> bool {
        true
    }
    async fn file_blob_hash(&self, root: &str, path: &str) -> Result<Option<String>, String> {
        Ok(self.0.get(&(root.to_string(), path.to_string())).cloned())
    }
}

impl Stack {
    /// `prod` in `acme`, every Project eligible, with `protection` as its
    /// baseline.
    async fn new(protection: EnvironmentProtectionRules) -> Self {
        let governance = Arc::new(InMemoryEnvironmentGovernance::new().with_environment(
            "acme",
            "prod",
            EnvironmentProjectEligibility::AllProjects,
        ));
        governance
            .change_environment_governance(
                EnvironmentGovernanceChange::Baseline {
                    org: "acme",
                    environment: "prod",
                    rules: &protection,
                    expected: None,
                },
                "seed",
                0,
                None,
            )
            .await
            .unwrap();
        let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
        let clock = Arc::new(FakeClock::new(1_000));
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        let state = AppState::new(db.clone(), clock.clone(), logs)
            .with_environment_governance(governance.clone());
        let app = router(state);
        Self {
            db,
            clock,
            governance,
            exec: Arc::new(FakeExecutor::new()),
            policies: Arc::new(scarab_testkit::InMemoryPolicies::new()),
            app,
            identities: None,
            snapshots: None,
            standing: None,
        }
    }

    async fn set_protection(&self, protection: EnvironmentProtectionRules) {
        self.governance
            .change_environment_governance(
                EnvironmentGovernanceChange::Baseline {
                    org: "acme",
                    environment: "prod",
                    rules: &protection,
                    expected: None,
                },
                "seed",
                0,
                None,
            )
            .await
            .unwrap();
    }

    async fn dispatch(&self, yaml: &str) -> Result<RunId, DispatchError> {
        self.dispatch_as("bob", yaml).await
    }

    /// [`dispatch`](Self::dispatch), started by `who`.
    async fn dispatch_as(&self, who: &str, yaml: &str) -> Result<RunId, DispatchError> {
        dispatch_run(
            &FakeForge::new()
                .with_file(".scarab/deploy.yaml", yaml)
                .with_commit(
                    "refs/heads/main",
                    "1234567890abcdef1234567890abcdef12345678",
                ),
            self.db.as_ref(),
            self.clock.as_ref(),
            scarab_server::AdmissionPorts::governance(Some(self.governance.as_ref())),
            who.into(),
            RepoRef {
                owner: "acme".into(),
                name: "web".into(),
            },
            "refs/heads/main".into(),
            "deploy".into(),
            std::collections::BTreeMap::new(),
            DispatchKind::Manual,
            None,
        )
        .await
    }

    /// Tick the run `n` times through the launch re-check
    /// (`SecretInjectingExecutor` with the governance and this clock), every
    /// launched step succeeding.
    async fn tick(&self, run: &RunId, n: usize) {
        self.tick_claiming(run, n, 30_000).await;
    }

    /// [`tick`](Self::tick), a launch that errs being delivered again on the
    /// next tick. The scheduler's own claim hides it for 30 s of the
    /// database's time, which `clock` does not move.
    async fn tick_redelivering(&self, run: &RunId, n: usize) {
        self.tick_claiming(run, n, 0).await;
    }

    async fn tick_claiming(&self, run: &RunId, n: usize, claim_ms: i64) {
        let exec = self.launcher();
        let sched = Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            &exec,
            "sched",
        )
        .with_outbox_visibility_ms(claim_ms)
        .with_snapshots(
            self.snapshots
                .as_deref()
                .map(|o| o as &dyn scarab_engine::ports::WorkspaceSnapshots),
        );
        for _ in 0..n {
            self.exec.script_outcome(ExecState::Succeeded);
            sched.tick(run).await.unwrap();
        }
    }

    /// The launch path: `SecretInjectingExecutor` with the governance, the
    /// decision store and this clock.
    fn launcher(&self) -> SecretInjectingExecutor {
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            self.db.clone(),
        ));
        let exec = SecretInjectingExecutor::new(
            self.exec.clone(),
            self.db.clone() as Arc<dyn Db>,
            Arc::new(FakeSecrets::new()),
            logs,
        )
        .with_environment_governance(self.governance.clone())
        .with_policies(self.policies.clone())
        .with_clock(self.clock.clone());
        let exec = match &self.identities {
            Some(identities) => exec.with_identities(identities.clone()),
            None => exec,
        };
        match &self.standing {
            Some(st) => {
                let exec = exec
                    .with_approver_standing(
                        st.rbac.clone(),
                        st.owners.clone(),
                        st.security_events.clone(),
                    )
                    .with_member_groups(st.groups.clone(), st.security_events.clone());
                match &st.teams {
                    Some(teams) => exec.with_forge_teams(teams.reads.clone()),
                    None => exec,
                }
            }
            None => exec,
        }
    }

    async fn status(&self, run: &RunId, step: &str) -> StepStatus {
        self.db
            .steps_of_run(run)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step.0 == step)
            .unwrap_or_else(|| panic!("no step `{step}`"))
            .status
    }

    async fn call(&self, method: &str, uri: &str) -> (StatusCode, Value) {
        let body = if method == "POST" { "{}" } else { "" };
        self.send(method, uri, body.to_string()).await
    }

    async fn send(&self, method: &str, uri: &str, body: String) -> (StatusCode, Value) {
        let resp = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            // A plain-text error (a 409's reason) is kept as a string.
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into())),
        )
    }

    async fn approve(&self, run: &RunId, gate: &str) -> (StatusCode, Value) {
        let body = crate::common::approve_body(self.db.as_ref(), run, gate).await;
        self.send(
            "POST",
            &format!("/v1/runs/{}/gates/{gate}/approve", run.0),
            body.to_string(),
        )
        .await
    }

    async fn step_dto(&self, run: &RunId, step: &str) -> Value {
        let (status, body) = self.call("GET", &format!("/v1/runs/{}", run.0)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == step)
            .cloned()
            .unwrap_or_else(|| panic!("no step `{step}` in {body}"))
    }

    /// `step` of `run` as the Run page shows it to `who`, signed in by
    /// [`sign_in_approvers`].
    async fn step_dto_as(&self, run: &RunId, step: &str, who: &str) -> Value {
        let session = session_of(self, who).await;
        let req = Request::get(format!("/v1/runs/{}", run.0))
            .header("authorization", format!("Bearer {session}"))
            .body(Body::empty())
            .unwrap();
        let resp = self.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX);
        let body: Value = serde_json::from_slice(&bytes.await.unwrap()).unwrap();
        let steps = body["steps"].as_array().unwrap();
        let found = steps.iter().find(|s| s["id"] == step);
        found.expect("the step").clone()
    }

    /// The Config refusal of `step`'s only attempt.
    async fn refusal(&self, run: &RunId, step: &str) -> String {
        let attempts = self
            .db
            .attempts_of_step(run, &StepId(step.into()))
            .await
            .unwrap();
        assert_eq!(attempts.len(), 1, "{attempts:?}");
        assert_eq!(
            attempts[0].failure,
            Some(FailureKind::Config),
            "{attempts:?}"
        );
        attempts[0].failure_detail.clone().unwrap_or_default()
    }
}

/// cd43bf3: a deploy into an Environment with approvers and no gate in its
/// YAML gets one, from the Environment, and the deploy Step does not run
/// until an approver releases it.
#[tokio::test]
async fn the_environment_adds_its_gate_and_the_deploy_waits_for_it() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(UNGATED).await.expect("admitted");

    let steps = s.db.steps_of_run(&run).await.unwrap();
    let gate = steps
        .iter()
        .find(|st| st.step.0 == "environment-approval")
        .expect("the Environment added its gate");
    assert_eq!(gate.gate_kind.as_deref(), Some("manual"));
    assert_eq!(gate.needs, vec![StepId("build".into())]);
    let ship = steps.iter().find(|st| st.step.0 == "ship").unwrap();
    assert_eq!(
        ship.needs,
        vec![
            StepId("build".into()),
            StepId("environment-approval".into())
        ]
    );

    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "build").await, StepStatus::Succeeded);
    assert_eq!(s.status(&run, "ship").await, StepStatus::Pending);
    assert_eq!(
        s.db.run_status(&run).await.unwrap(),
        Some(RunStatus::Suspended)
    );

    let dto = s.step_dto(&run, "environment-approval").await;
    assert_eq!(dto["environment_approval_gate"], true, "{dto}");
    assert_eq!(dto["origin"][0]["kind"], "environment", "{dto}");
    assert_eq!(dto["origin"][0]["name"], "prod", "{dto}");

    let (status, body) = s.approve(&run, "environment-approval").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// A waiting Environment approval gate says whether it waits on the
/// Environment's approvers (flow audit 0.14.0 M10): it does while `prod`
/// has approvers. Once they are removed it does not, and the first approval
/// releases it, so the Run page says "waiting for a decision".
/// Kills: "waiting for the environment's approvers" where there are none.
#[tokio::test]
async fn a_waiting_approval_gate_says_whether_it_waits_on_approvers() {
    let s = Stack::new(rules(&["carol"])).await;
    let run = s.dispatch(UNGATED).await.expect("admitted");
    s.tick(&run, 6).await;
    let dto = s.step_dto(&run, "environment-approval").await;
    assert_eq!(dto["approvers_needed"], true, "{dto}");

    s.set_protection(rules(&[])).await;
    let dto = s.step_dto(&run, "environment-approval").await;
    assert_eq!(dto["environment_approval_gate"], true, "{dto}");
    assert!(dto.get("approvers_needed").is_none(), "{dto}");
    let (status, body) = s.approve(&run, "environment-approval").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
}

/// cd43bf3: with no approvers the Environment adds nothing.
#[tokio::test]
async fn an_environment_without_approvers_adds_no_gate() {
    let s = Stack::new(rules(&[])).await;
    let run = s.dispatch(UNGATED).await.expect("admitted");
    let ids: Vec<String> =
        s.db.steps_of_run(&run)
            .await
            .unwrap()
            .into_iter()
            .map(|st| st.step.0)
            .collect();
    assert_eq!(ids, vec!["build".to_string(), "ship".to_string()]);
}

/// Missing-gate mode `refuse`: no Run, and the refusal names the Step and
/// the YAML to add.
#[tokio::test]
async fn refuse_mode_refuses_the_run_and_names_the_yaml_to_add() {
    let mut protection = rules(&[ME]);
    protection.approval_gate = ApprovalGateRules {
        missing_gate: MissingGateMode::Refuse,
        ..Default::default()
    };
    let s = Stack::new(protection).await;
    let err = s.dispatch(UNGATED).await.expect_err("refused");
    let DispatchError::ApprovalGate(messages) = &err else {
        panic!("{err:?}")
    };
    let message = messages.join("; ");
    assert!(message.contains("`ship`"), "{message}");
    assert!(
        message.contains("add `- { id: approve, gate: manual, needs: [build] }`"),
        "{message}"
    );
    assert!(s.db.list_runs(100).await.unwrap().is_empty());
    // A pipeline that has its gate is admitted in the same mode.
    s.dispatch(GATED).await.expect("an authored gate is enough");
}

/// ADR-0091 §2: a Run whose Environment approval gate has a
/// `gate.approve_when` is refused at creation, naming the gate; nothing is
/// created. A conditioned gate with no authority Step after it is a plain
/// gate, and the Run is admitted.
#[tokio::test]
async fn a_condition_on_the_approval_gate_refuses_the_run() {
    let s = Stack::new(rules(&["carol"])).await;
    let conditioned = TWO_GATES.replace(
        "{ id: approve, gate: manual, needs: [build] }",
        "{ id: approve, needs: [build], gate: { kind: manual, approve_when: 'true' } }",
    );
    let err = s.dispatch(&conditioned).await.expect_err("refused");
    let DispatchError::ApprovalGate(messages) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(
        messages,
        &[
            "gate `approve` has `gate.approve_when`, but Step `ship` after it uses environment \
           `prod`'s authority (a Step counts even when its `when:` leaves it out of the \
           Run), so it is the Environment's approval gate and only its approvers decide it; \
           remove `approve_when` from it"
                .to_string()
        ]
    );
    assert!(s.db.list_runs(100).await.unwrap().is_empty());

    let plain = TWO_GATES.replace(
        "{ id: qa, gate: manual, needs: [build] }",
        "{ id: qa, needs: [build], gate: { kind: manual, approve_when: 'true' } }",
    );
    s.dispatch(&plain)
        .await
        .expect("a plain gate keeps its condition");
}

/// Only the gate with an authority Step after it needs the approvers: the
/// "QA signs off" gate is released by the first approval, by anyone with
/// write; the approval gate holds without its approver.
#[tokio::test]
async fn only_an_approval_gate_needs_the_approvers() {
    let s = Stack::new(rules(&["carol"])).await;
    let run = s.dispatch(TWO_GATES).await.expect("admitted");
    s.tick(&run, 6).await;

    assert_eq!(
        s.step_dto(&run, "approve").await["environment_approval_gate"],
        true
    );
    assert!(s
        .step_dto(&run, "qa")
        .await
        .get("environment_approval_gate")
        .is_none());

    let (status, body) = s.approve(&run, "qa").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "a plain gate: {body}");
    assert_eq!(s.status(&run, "qa").await, StepStatus::Succeeded);

    // Only carol approves it: anyone else is refused (flow audit B4).
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["code"], "not_an_approver",
        "carol must approve: {body}"
    );
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
}

/// 2b94989: the wait timer is a minimum wait on the approval gate, counted
/// on its wait clock. An approval given early is kept, a second one while
/// the timer runs changes nothing, and the scheduler releases the gate once
/// when the timer runs out.
#[tokio::test]
async fn the_wait_timer_holds_the_gate_and_an_early_approval_counts() {
    let mut protection = rules(&[ME]);
    protection.wait_timer_s = 60;
    let s = Stack::new(protection).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;
    let wait_began =
        s.db.attempts_of_step(&run, &StepId("approve".into()))
            .await
            .unwrap()
            .last()
            .expect("the gate's wait is open")
            .started_at
            .0;

    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "{body}");
    assert_eq!(body["releases_at"], wait_began + 60_000, "{body}");
    assert_eq!(
        s.step_dto(&run, "approve").await["approval_release_at"],
        wait_began + 60_000
    );
    s.approve(&run, "approve").await;

    s.clock.advance(59_000);
    s.tick(&run, 2).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);

    s.clock.advance(1_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Succeeded);
    assert_eq!(releases(&s, &run, "approve").await, 1);
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// Flow audit 0.14.0 L9: the approvals are in and the wait timer holds the
/// gate, and an admin removes an approver from the Environment meanwhile.
/// When the timer runs out the gate does not release: it fails with the
/// launch re-check's reason, and the deploy behind it never runs.
/// Kills: a timer release on the approval as it was met, which leaves the
/// change to the next Step's launch.
#[tokio::test]
async fn an_approver_removed_while_the_timer_holds_the_gate_refuses_the_release() {
    let mut protection = rules(&[ME, "carol"]);
    protection.wait_timer_s = 60;
    protection.approval_gate.required_approvals = Some(1);
    let s = Stack::new(protection.clone()).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "the timer holds it: {body}");

    protection.approvers = vec![ME.to_string()];
    s.set_protection(protection).await;
    s.clock.advance(60_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Failed);
    assert_eq!(releases(&s, &run, "approve").await, 0);
    let reason = gate_failure(&s, &run).await;
    assert!(reason.contains("approvers changed"), "{reason}");
    assert_ne!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// flow audit 0.14.0 L9: the approvals met the rules under a 60 s wait
/// timer, and an admin lengthened the timer to 120 s while it ran. When the
/// 60 s run out the gate does not release on the old timer: it fails with
/// the reason, and the deploy behind it never runs. Only the timer changes,
/// so the approver set still matches.
/// Kills: a timer release at the time recorded when the approvals met the
/// rules, which shortens the timer the Environment has now.
#[tokio::test]
async fn a_timer_lengthened_while_it_holds_the_gate_refuses_the_release() {
    let mut protection = rules(&[ME, "carol"]);
    protection.wait_timer_s = 60;
    protection.approval_gate.required_approvals = Some(1);
    let s = Stack::new(protection.clone()).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "the timer holds it: {body}");

    protection.wait_timer_s = 120;
    s.set_protection(protection).await;
    s.clock.advance(60_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Failed);
    assert_eq!(releases(&s, &run, "approve").await, 0);
    let reason = gate_failure(&s, &run).await;
    assert!(reason.contains("wait timer"), "{reason}");
    assert_ne!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// [`GATED`] under rules needing both `anonymous` and carol, a 60 s wait
/// timer, and approver standing read from `owners` and from role bindings
/// where `anonymous` holds Member on `acme/Web` (the Project's name in
/// another case) and carol holds Member on `acme`.
async fn standing_stack(owners: &[&str]) -> Stack {
    use scarab_testkit::SeedRoles;
    let mut protection = rules(&[ME, "carol"]);
    protection.wait_timer_s = 60;
    protection.approval_gate.required_approvals = Some(2);
    let mut s = Stack::new(protection).await;
    let rbac = Arc::new(scarab_testkit::InMemoryRbac::new());
    for (subject, scope) in [
        (
            ME,
            scarab_identity::Scope::Project {
                org: "acme".into(),
                name: "Web".into(),
            },
        ),
        ("carol", scarab_identity::Scope::Org("acme".into())),
    ] {
        rbac.grant(
            &scarab_identity::Binding {
                subject: subject.into(),
                scope,
                role: scarab_identity::Role::Member,
            },
            scarab_identity::BindingOrigin::Native,
        )
        .await
        .unwrap();
    }
    let security_events = Arc::new(scarab_testkit::InMemorySecurityEvents::new());
    s.standing = Some(Standing {
        rbac,
        owners: owners.iter().map(|o| o.to_string()).collect(),
        groups: member_groups(&s, &security_events),
        security_events,
        teams: None,
    });
    s
}

/// Drive [`standing_stack`]'s Run to its gate, record carol's approval and
/// then `anonymous`'s, held by the timer.
async fn approved_by_carol_and_me(s: &Stack) -> RunId {
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;
    let gate = StepId("approve".into());
    let wait =
        s.db.attempts_of_step(&run, &gate)
            .await
            .unwrap()
            .last()
            .expect("the open wait")
            .id
            .clone();
    scarab_engine::record_gate_approval(
        s.db.as_ref(),
        s.clock.as_ref(),
        &run,
        &gate,
        "carol",
        None,
        Some(&wait),
    )
    .await
    .unwrap();
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "the timer holds it: {body}");
    run
}

/// flow audit 0.14.0 L9: carol approved, then lost her role in the org
/// while the timer held the gate. Her approval no longer counts, so the
/// approvals that do no longer meet the rules: the gate fails, naming her
/// and why.
/// Kills: a timer release that counts an approval from someone who no
/// longer holds Write on the Project.
#[tokio::test]
async fn an_approver_whose_role_was_revoked_after_approving_does_not_release_the_gate() {
    use scarab_testkit::SeedRoles;
    let s = standing_stack(&[]).await;
    let run = approved_by_carol_and_me(&s).await;
    let rbac = &s.standing.as_ref().unwrap().rbac;
    rbac.revoke("carol", &scarab_identity::Scope::Org("acme".into()))
        .await
        .unwrap();
    s.clock.advance(60_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Failed);
    let reason = gate_failure(&s, &run).await;
    assert!(
        reason.contains(
            "the approval of `carol` does not count: `carol` no longer holds Write on `acme/web`"
        ),
        "{reason}"
    );
    assert_ne!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// flow audit 0.14.0 L9: carol approved, then left the org. The server
/// kept her on the approver list (removing her would leave fewer approvers
/// than required) and recorded so in the org's log. Her role there is
/// native, so she still holds it; her approval still does not count.
/// Kills: a timer release on an approval from a kept leaver.
#[tokio::test]
async fn a_kept_leavers_earlier_approval_does_not_release_the_gate() {
    use scarab_identity::OrgSecurityEventLog;
    let s = standing_stack(&[]).await;
    let run = approved_by_carol_and_me(&s).await;
    s.clock.advance(1_000);
    let log = &s.standing.as_ref().unwrap().security_events;
    log.append(&scarab_identity::SecurityEvent {
        seq: 0,
        id: "left".into(),
        org: Some("acme".into()),
        at: s.clock.now().await.0,
        kind: scarab_identity::security_event_kind::LEFT_ORG_APPROVER_KEPT.into(),
        subject: "carol".into(),
        caller: "server:left_org".into(),
        op: None,
        target: Some("prod".into()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: json!({ "list": "baseline", "reason": "below_required_approvals" }),
    })
    .await
    .unwrap();
    s.clock.advance(59_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Failed);
    let reason = gate_failure(&s, &run).await;
    assert!(
        reason.contains("the approval of `carol` does not count: `carol` left the org `acme`"),
        "{reason}"
    );
    assert_ne!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// flow audit 0.14.0 L9: an owners entry naming carol by handle gives her
/// Write with no binding, so her approval counts at the release.
#[tokio::test]
async fn an_owner_named_by_handle_still_counts_at_the_release() {
    use scarab_testkit::SeedRoles;
    let s = standing_stack(&["carol"]).await;
    let run = approved_by_carol_and_me(&s).await;
    let rbac = &s.standing.as_ref().unwrap().rbac;
    rbac.revoke("carol", &scarab_identity::Scope::Org("acme".into()))
        .await
        .unwrap();
    s.clock.advance(60_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Succeeded);
}

/// flow audit 0.14.0 L9, the documented gap: an owners entry matching a
/// verified email is matched at sign-in, and the server keeps no email to
/// check it against later. While the install has one, an approver with no
/// binding may be that owner, so carol's approval still counts.
#[tokio::test]
async fn an_email_owner_entry_keeps_counting_an_approver_with_no_role() {
    use scarab_testkit::SeedRoles;
    let s = standing_stack(&["github:boss@acme.test"]).await;
    let run = approved_by_carol_and_me(&s).await;
    let rbac = &s.standing.as_ref().unwrap().rbac;
    rbac.revoke("carol", &scarab_identity::Scope::Org("acme".into()))
        .await
        .unwrap();
    s.clock.advance(60_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Succeeded);
}

/// No member group yet, in the governance and the log a [`Stack`] uses.
fn member_groups(
    s: &Stack,
    log: &Arc<scarab_testkit::InMemorySecurityEvents>,
) -> Arc<scarab_testkit::InMemoryMemberGroups> {
    Arc::new(scarab_testkit::InMemoryMemberGroups::new(
        s.governance.clone(),
        log.clone(),
    ))
}

/// Turn authentication on for `s`: each of `who` signs in with
/// `"{who}-code"` and holds Member on acme, and the approve route and the
/// timer release read standing from the same role bindings and security
/// log, with no owners entries.
async fn sign_in_approvers(s: &mut Stack, who: &[&str]) {
    sign_in_with_teams(s, who, |_, _| None).await;
}

/// [`sign_in_approvers`], with the forge teams `teams` makes over `s` and its
/// security log.
async fn sign_in_with_teams(
    s: &mut Stack,
    who: &[&str],
    teams: impl FnOnce(
        &Stack,
        &Arc<scarab_testkit::InMemorySecurityEvents>,
    ) -> Option<forge_teams::Teams>,
) {
    use scarab_testkit::SeedRoles;
    let rbac = Arc::new(scarab_testkit::InMemoryRbac::new());
    let security_events = Arc::new(scarab_testkit::InMemorySecurityEvents::new());
    let mut auth = scarab_testkit::FakeAuthenticator::new();
    for w in who {
        rbac.grant(
            &scarab_identity::Binding {
                subject: w.to_string(),
                scope: scarab_identity::Scope::Org("acme".into()),
                role: scarab_identity::Role::Member,
            },
            scarab_identity::BindingOrigin::Native,
        )
        .await
        .unwrap();
        auth = auth.with_credential(
            format!("{w}-code"),
            scarab_identity::Principal {
                subject: w.to_string(),
                handle: w.to_string(),
                display_name: None,
                roles: vec![],
            },
        );
    }
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        s.db.clone(),
    ));
    let groups = member_groups(s, &security_events);
    let teams = teams(s, &security_events);
    let mut state = AppState::new(s.db.clone(), s.clock.clone(), logs)
        .with_environment_governance(s.governance.clone())
        .with_auth(
            Arc::new(auth),
            Arc::new(scarab_testkit::InMemorySessions::new()),
        )
        .with_rbac(rbac.clone())
        .with_security_events(security_events.clone())
        .with_member_groups(groups.clone());
    if let Some(teams) = &teams {
        state = state.with_forge_teams(teams.reads.clone());
    }
    if let Some(identities) = &s.identities {
        state = state.with_identities(identities.clone());
    }
    s.app = router(state);
    s.standing = Some(Standing {
        rbac,
        owners: Vec::new(),
        security_events,
        groups,
        teams,
    });
}

/// The session `who` (signed in by [`sign_in_approvers`]) gets.
async fn session_of(s: &Stack, who: &str) -> String {
    let login = s
        .app
        .clone()
        .oneshot(
            Request::post("/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "credential": format!("{who}-code") }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(login.into_body(), usize::MAX)
        .await
        .unwrap();
    let session: Value = serde_json::from_slice(&bytes).unwrap();
    session["session"].as_str().unwrap().to_string()
}

/// `who` (signed in by [`sign_in_approvers`]) approves gate `approve` of
/// `run` through the route.
async fn approve_as(s: &Stack, run: &RunId, who: &str) -> (StatusCode, Value) {
    let body = crate::common::approve_body(s.db.as_ref(), run, "approve").await;
    post_as(s, run, "gates/approve/approve", who, body.to_string()).await
}

/// `who` posts `body` to `action` of `run`.
async fn post_as(
    s: &Stack,
    run: &RunId,
    action: &str,
    who: &str,
    body: String,
) -> (StatusCode, Value) {
    let session = session_of(s, who).await;
    let req = Request::post(format!("/v1/runs/{}/{action}", run.0))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {session}"))
        .body(Body::from(body))
        .unwrap();
    let resp = s.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX);
    let bytes = bytes.await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into())),
    )
}

/// flow audit 0.14.0 L9, at an approval: with authentication on, ada and
/// bob are `prod`'s approvers and both are required, each holding Member
/// on acme. Ada approves, then loses her role. Bob's approval does not
/// release the gate: ada's no longer counts, and only bob's is listed.
/// Kills: an approval route that counts an earlier approval from someone
/// who no longer holds Write on the Project.
#[tokio::test]
async fn an_approval_from_someone_who_lost_their_role_does_not_count_at_the_next_approval() {
    use scarab_testkit::SeedRoles;
    let mut protection = rules(&["ada", "bob"]);
    protection.approval_gate.required_approvals = Some(2);
    let mut s = Stack::new(protection).await;
    sign_in_approvers(&mut s, &["ada", "bob"]).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;

    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "{body}");
    let rbac = &s.standing.as_ref().unwrap().rbac;
    rbac.revoke("ada", &scarab_identity::Scope::Org("acme".into()))
        .await
        .unwrap();
    let (status, body) = approve_as(&s, &run, "bob").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "{body}");
    assert_eq!(body["approvals"], json!(["bob"]), "{body}");
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
}

/// Pre-release verification 0.14.0 F4: ada and bob are required under a
/// 60 s wait timer. Ada approves, then leaves the org and is kept on the
/// list (recorded in the org's log); she still holds her native role. Bob
/// approves: ada's earlier approval does not count. Ada approves again:
/// an approval given after she left counts at the route, and at the timer
/// release too, so the gate releases.
/// Kills: a timer release that dates ada's approval by her first one and
/// fails the gate the route counted as met.
#[tokio::test]
async fn a_kept_leavers_approval_given_again_counts_at_the_timer_release() {
    use scarab_identity::OrgSecurityEventLog;
    let mut protection = rules(&["ada", "bob"]);
    protection.approval_gate.required_approvals = Some(2);
    protection.wait_timer_s = 60;
    let mut s = Stack::new(protection).await;
    sign_in_approvers(&mut s, &["ada", "bob"]).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;

    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    s.clock.advance(1_000);
    let log = &s.standing.as_ref().unwrap().security_events;
    log.append(&scarab_identity::SecurityEvent {
        seq: 0,
        id: "left".into(),
        org: Some("acme".into()),
        at: s.clock.now().await.0,
        kind: scarab_identity::security_event_kind::LEFT_ORG_APPROVER_KEPT.into(),
        subject: "ada".into(),
        caller: "server:left_org".into(),
        op: None,
        target: Some("prod".into()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: json!({ "list": "baseline", "reason": "below_required_approvals" }),
    })
    .await
    .unwrap();
    s.clock.advance(1_000);
    let (status, body) = approve_as(&s, &run, "bob").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["approvals"], json!(["bob"]), "{body}");
    s.clock.advance(1_000);
    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "the timer holds it: {body}");
    assert_eq!(body["approvals"], json!(["ada", "bob"]), "{body}");

    s.clock.advance(60_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Succeeded);
}

/// The reason gate `approve` of `run` failed with.
async fn gate_failure(s: &Stack, run: &RunId) -> String {
    let events = s.db.events(run).await.unwrap();
    events
        .iter()
        .find_map(|e| match &e.kind {
            scarab_engine::EventPayload::GateResolved {
                step,
                passed: false,
                reason,
                ..
            } if step.0 == "approve" => reason.clone(),
            _ => None,
        })
        .expect("the gate failed with a reason")
}

/// 220917f: an external gate is never an approval gate. A Run created before
/// its Environment had approvers has none upstream of its deploy, so once
/// the Environment has approvers the deploy is refused at launch however
/// the external gate released.
#[tokio::test]
async fn an_external_release_alone_never_hands_over_the_authority() {
    let s = Stack::new(rules(&[])).await;
    let run = s.dispatch(EXTERNAL).await.expect("admitted");
    s.tick(&run, 6).await;
    scarab_engine::release_gate(
        s.db.as_ref(),
        s.clock.as_ref(),
        &run,
        &StepId("change".into()),
        None,
    )
    .await
    .unwrap();
    s.set_protection(rules(&[ME])).await;
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let refusal = s.refusal(&run, "ship").await;
    assert!(
        refusal.contains("no Environment approval gate is upstream"),
        "{refusal}"
    );
}

/// Drive [`GATED`] to its gate and approve it, released, without ticking
/// past the release.
async fn approved(s: &Stack) -> RunId {
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
    run
}

/// 220917f: the control — a fresh approval launches the deploy.
#[tokio::test]
async fn a_fresh_approval_launches_the_deploy() {
    let s = Stack::new(rules(&[ME])).await;
    let run = approved(&s).await;
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// 220917f: an approval older than the maximum approval age is refused at
/// launch, as a rerun on a stale approval would be.
#[tokio::test]
async fn a_stale_approval_is_refused_at_launch() {
    let mut protection = rules(&[ME]);
    protection.approval_gate.max_approval_age_s = 3_600;
    let s = Stack::new(protection).await;
    let run = approved(&s).await;
    s.clock.advance(3_601_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let refusal = s.refusal(&run, "ship").await;
    assert!(
        refusal.contains("maximum approval age of 3600 s"),
        "{refusal}"
    );
}

/// 220917f: approvers changed since the gate released → refused.
#[tokio::test]
async fn changed_approvers_refuse_the_launch() {
    let s = Stack::new(rules(&[ME])).await;
    let run = approved(&s).await;
    s.set_protection(rules(&[ME, "carol"])).await;
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let refusal = s.refusal(&run, "ship").await;
    assert!(refusal.contains("approvers changed"), "{refusal}");
}

/// 220917f: the Run's ref is no longer allowed → refused.
#[tokio::test]
async fn a_ref_no_longer_allowed_refuses_the_launch() {
    let s = Stack::new(rules(&[ME])).await;
    let run = approved(&s).await;
    let mut protection = rules(&[ME]);
    protection.allowed_refs = vec!["refs/heads/release".into()];
    s.set_protection(protection).await;
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let refusal = s.refusal(&run, "ship").await;
    assert!(refusal.contains("is no longer allowed"), "{refusal}");
}

/// The classification is stored with the Run: approve on a gate the
/// Environment added works by the stored mark, and a request body is not
/// needed for it.
#[tokio::test]
async fn the_mark_is_stored_in_the_runs_pipeline() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(TWO_GATES).await.expect("admitted");
    let ir = s.db.run_ir(&run).await.unwrap().unwrap();
    let mark = |id: &str| {
        ir["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|st| st["id"] == id)
            .unwrap()
            .get("environment_approval_gate")
            .cloned()
    };
    assert_eq!(mark("approve"), Some(json!(true)));
    assert_eq!(mark("qa"), Some(json!(false)));
    assert_eq!(mark("build"), None);
}

/// The Run page reads the Run's Environment, with its display name, from
/// `GET /v1/runs/{id}`; a Run that names none has no `environment`.
#[tokio::test]
async fn the_run_names_its_environment_with_its_display_name() {
    let s = Stack::new(rules(&[ME])).await;
    // A copy of prod with a display name.
    let prod = s
        .governance
        .org_environment("acme", "prod")
        .await
        .unwrap()
        .unwrap();
    s.governance
        .duplicate_environment(
            "acme",
            "prod",
            &scarab_project::NewOrgEnvironmentName::parse("prod-eu").unwrap(),
            &scarab_testkit::environment_id_for("acme", "prod-eu"),
            Some(
                &scarab_project::OrgEnvironmentDisplayName::for_duplicate(
                    Some("Production (EU)"),
                    &prod,
                )
                .unwrap(),
            ),
            "seed",
            1,
        )
        .await
        .unwrap();
    let run = s
        .dispatch(&GATED.replace("environment: prod", "environment: prod-eu"))
        .await
        .expect("admitted");
    let (status, body) = s.call("GET", &format!("/v1/runs/{}", run.0)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["environment"],
        json!({ "name": "prod-eu", "display_name": "Production (EU)" })
    );
    let run = s.dispatch(GATED).await.expect("admitted");
    let (_, body) = s.call("GET", &format!("/v1/runs/{}", run.0)).await;
    assert_eq!(body["environment"], json!({ "name": "prod" }));

    let plain = s
        .dispatch(
            r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#,
        )
        .await
        .expect("admitted");
    let (_, body) = s.call("GET", &format!("/v1/runs/{}", plain.0)).await;
    assert!(body.get("environment").is_none(), "{body}");
}

/// A Run created before Run creation stored the mark: the approve handler
/// treats each of its `manual` gates as an approval gate, so the Run page
/// is told the same.
#[tokio::test]
async fn a_gate_of_a_run_created_before_the_mark_reads_as_an_approval_gate() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(TWO_GATES).await.expect("admitted");
    let mut ir = s.db.run_ir(&run).await.unwrap().unwrap();
    for step in ir["steps"].as_array_mut().unwrap() {
        step.as_object_mut()
            .unwrap()
            .remove("environment_approval_gate");
    }
    s.db.store_run_ir(&run, &ir).await.unwrap();

    for gate in ["qa", "approve"] {
        assert_eq!(
            s.step_dto(&run, gate).await["environment_approval_gate"],
            true,
            "{gate}"
        );
    }
    assert!(s
        .step_dto(&run, "build")
        .await
        .get("environment_approval_gate")
        .is_none());
}

/// The latest attempt's Config refusal of `step`, and how many attempts it
/// has.
async fn latest_refusal(s: &Stack, run: &RunId, step: &str) -> (usize, String) {
    let attempts =
        s.db.attempts_of_step(run, &StepId(step.into()))
            .await
            .unwrap();
    let last = attempts.last().expect("an attempt");
    assert_eq!(last.failure, Some(FailureKind::Config), "{attempts:?}");
    (
        attempts.len(),
        last.failure_detail.clone().unwrap_or_default(),
    )
}

/// How many times gate `step` of `run` passed.
async fn releases(s: &Stack, run: &RunId, step: &str) -> usize {
    s.db.events(run)
        .await
        .unwrap()
        .iter()
        .filter(|e| {
            matches!(
                &e.kind,
                scarab_engine::EventPayload::GateResolved { step: g, passed: true, .. }
                    if g.0 == step
            )
        })
        .count()
}

/// cd43bf3: two deploy branches, and one branch's build is excluded by its
/// `when:`. That branch never starts, so the gate goes in front of the live
/// branch only, does not need the excluded build, and the live deploy waits
/// for the approval and then runs. Were the excluded build among the gate's
/// `needs`, the scheduler would skip the gate and the live deploy with it.
#[tokio::test]
async fn an_excluded_branch_does_not_skip_the_gate_of_the_live_one() {
    const TWO_BRANCHES: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build-canary, image: busybox, command: ["true"], when: "event.kind == 'push'" }
  - { id: deploy-canary, image: busybox, command: ["true"], deploy: true, needs: [build-canary] }
  - { id: build, image: busybox, command: ["true"] }
  - { id: deploy-main, image: busybox, command: ["true"], deploy: true, needs: [build] }
"#;
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(TWO_BRANCHES).await.expect("admitted");
    let steps = s.db.steps_of_run(&run).await.unwrap();
    let needs = |id: &str| {
        steps
            .iter()
            .find(|st| st.step.0 == id)
            .unwrap()
            .needs
            .clone()
    };
    assert_eq!(needs("environment-approval"), vec![StepId("build".into())]);
    assert_eq!(needs("deploy-canary"), vec![StepId("build-canary".into())]);
    assert_eq!(
        needs("deploy-main"),
        vec![
            StepId("build".into()),
            StepId("environment-approval".into())
        ]
    );

    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "deploy-canary").await, StepStatus::Skipped);
    assert_eq!(
        s.status(&run, "environment-approval").await,
        StepStatus::Pending
    );
    assert_eq!(s.status(&run, "deploy-main").await, StepStatus::Pending);

    let (status, body) = s.approve(&run, "environment-approval").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "deploy-main").await, StepStatus::Succeeded);
}

/// 220917f: one released approval gate upstream that passes every check is
/// enough. A QA approval gate released longer ago than the maximum approval
/// age does not refuse a deploy that a fresh approval released.
#[tokio::test]
async fn an_old_qa_approval_and_a_fresh_deploy_approval_admit_the_step() {
    const QA_THEN_PROD: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: qa-gate, gate: manual, needs: [build] }
  - { id: smoke, image: busybox, command: ["true"], needs: [qa-gate] }
  - { id: prod-gate, gate: manual, needs: [smoke] }
  - { id: deploy, image: busybox, command: ["true"], deploy: true, needs: [prod-gate] }
"#;
    let mut protection = rules(&[ME]);
    protection.approval_gate.max_approval_age_s = 3_600;
    let s = Stack::new(protection).await;
    let run = s.dispatch(QA_THEN_PROD).await.expect("admitted");
    for gate in ["qa-gate", "prod-gate"] {
        assert_eq!(
            s.step_dto(&run, gate).await["environment_approval_gate"],
            true,
            "{gate}"
        );
    }
    s.tick(&run, 6).await;
    let (_, body) = s.approve(&run, "qa-gate").await;
    assert_eq!(body["released"], true, "{body}");
    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "smoke").await, StepStatus::Succeeded);

    s.clock.advance(3_601_000);
    let (_, body) = s.approve(&run, "prod-gate").await;
    assert_eq!(body["released"], true, "{body}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "deploy").await, StepStatus::Succeeded);
}

/// cd43bf3: with `required_approvals`, n of the baseline's approvers release
/// the gate; fewer hold it.
#[tokio::test]
async fn two_of_three_baseline_approvers_release_the_gate() {
    let mut protection = rules(&[ME, "carol", "dave"]);
    protection.approval_gate.required_approvals = Some(2);
    let s = Stack::new(protection).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;

    let (_, body) = s.approve(&run, "approve").await;
    assert_eq!(body["released"], false, "1 of 2: {body}");
    scarab_engine::record_gate_approval(
        s.db.as_ref(),
        s.clock.as_ref(),
        &run,
        &StepId("approve".into()),
        "carol",
        None,
        None,
    )
    .await
    .unwrap();
    let (_, body) = s.approve(&run, "approve").await;
    assert_eq!(body["released"], true, "2 of 2: {body}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// 220917f: a retry passes through the launch re-check. The approvers changed
/// since the gate released, so the deploy is refused, and a retry is
/// refused again; once the approvers are back, a retry runs.
#[tokio::test]
async fn a_retry_is_checked_again_at_launch() {
    let s = Stack::new(rules(&[ME])).await;
    let run = approved(&s).await;
    s.set_protection(rules(&[ME, "carol"])).await;
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);

    let ship = StepId("ship".into());
    scarab_engine::retry_step(s.db.as_ref(), s.clock.as_ref(), &run, &ship, None)
        .await
        .unwrap();
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let (attempts, refusal) = latest_refusal(&s, &run, "ship").await;
    assert_eq!(attempts, 2);
    assert!(refusal.contains("approvers changed"), "{refusal}");

    s.set_protection(rules(&[ME])).await;
    scarab_engine::retry_step(s.db.as_ref(), s.clock.as_ref(), &run, &ship, None)
        .await
        .unwrap();
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// 220917f: a rerun of the deploy passes through the launch re-check and no
/// gate release: once the approval is older than the maximum approval age,
/// the rerun is refused.
#[tokio::test]
async fn a_rerun_on_a_stale_approval_is_refused() {
    let mut protection = rules(&[ME]);
    protection.approval_gate.max_approval_age_s = 3_600;
    let s = Stack::new(protection).await;
    let run = approved(&s).await;
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);

    s.clock.advance(3_601_000);
    scarab_engine::rerun_step(
        s.db.as_ref(),
        s.clock.as_ref(),
        &run,
        &StepId("ship".into()),
        None,
    )
    .await
    .unwrap();
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let (_, refusal) = latest_refusal(&s, &run, "ship").await;
    assert!(
        refusal.contains("maximum approval age of 3600 s"),
        "{refusal}"
    );
}

/// 220917f: a Run created before the mark existed has unmarked gates. Its
/// `manual` gate counts as an Environment approval gate: approving it needs
/// the Environment's approvers, and a release from before the approvals were
/// recorded with their approver set (no record to compare) admits the
/// deploy.
#[tokio::test]
async fn a_run_from_before_the_mark_counts_its_manual_gate_as_an_approval_gate() {
    let s = Stack::new(rules(&["carol"])).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    let mut ir = s.db.run_ir(&run).await.unwrap().unwrap();
    for st in ir["steps"].as_array_mut().unwrap() {
        st.as_object_mut()
            .unwrap()
            .remove("environment_approval_gate");
    }
    s.db.store_run_ir(&run, &ir).await.unwrap();
    s.tick(&run, 6).await;

    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["code"], "not_an_approver",
        "carol must approve: {body}"
    );

    // Released as the server did before approvals were recorded with their
    // approver set.
    scarab_engine::release_gate(
        s.db.as_ref(),
        s.clock.as_ref(),
        &run,
        &StepId("approve".into()),
        None,
    )
    .await
    .unwrap();
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// 220917f: two approvals racing on a gate that needs both. Both are recorded,
/// and the gate is released once.
///
/// The stack's requests are all `anonymous` (ME), so carol's approval is
/// recorded through the engine and her side then sends ME's approval again
/// to have the handler judge the gate. Whichever request comes second may
/// arrive after the first released the gate: that duplicate gets one of the
/// documented 409s ("not awaiting approval", or "no longer waiting on" the
/// wait it named, since 552091b97), and the gate is not released twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_racing_approvals_are_both_recorded_and_release_once() {
    let s = Arc::new(Stack::new(rules(&[ME, "carol"])).await);
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;

    let carol = {
        let (s, run) = (s.clone(), run.clone());
        tokio::spawn(async move {
            scarab_engine::record_gate_approval(
                s.db.as_ref(),
                s.clock.as_ref(),
                &run,
                &StepId("approve".into()),
                "carol",
                None,
                None,
            )
            .await
            .unwrap();
            s.approve(&run, "approve").await
        })
    };
    let me = {
        let (s, run) = (s.clone(), run.clone());
        tokio::spawn(async move { s.approve(&run, "approve").await })
    };
    let answers = [carol.await.unwrap(), me.await.unwrap()];
    for (status, body) in &answers {
        assert!(
            *status == StatusCode::ACCEPTED
                || (*status == StatusCode::CONFLICT
                    && (body.to_string().contains("not awaiting approval")
                        || body.to_string().contains("is no longer waiting on"))),
            "{status} {body}"
        );
    }
    assert!(
        answers
            .iter()
            .any(|(status, _)| *status == StatusCode::ACCEPTED),
        "{answers:?}"
    );

    let approvals =
        scarab_engine::gate_approvers(&s.db.events(&run).await.unwrap(), &StepId("approve".into()));
    assert!(
        approvals.contains(&ME.to_string()) && approvals.contains(&"carol".to_string()),
        "{approvals:?}"
    );
    assert_eq!(s.status(&run, "approve").await, StepStatus::Succeeded);
    assert_eq!(releases(&s, &run, "approve").await, 1);
}

/// Which scope `step`'s latest attempt launched its Cache in: `ENV` for
/// the Environment's (`env:prod`), `REF` for the Run's ref. The launch
/// picks the Environment's by the same test that gives a Step its cloud
/// identities (ADR-0090): an approved Environment approval gate upstream
/// admits it now.
async fn cache_scope(s: &Stack, run: &RunId, step: &str) -> &'static str {
    let project = s.db.run_project(run).await.unwrap().expect("a project");
    let lock = [("package-lock.json".to_string(), "blob-lock".to_string())];
    let (key, _) = launched_cache(s, run, step).await;
    let key = key.expect("a cache key");
    if key == scarab_engine::cache_key(&project, "env:prod", &lock) {
        ENV
    } else if key == scarab_engine::cache_key(&project, "refs/heads/main", &lock) {
        REF
    } else {
        panic!("`{step}` launched with an unknown cache key {key}")
    }
}

const ENV: &str = "env:prod";
const REF: &str = "refs/heads/main";

/// A stack whose snapshot oracle resolves [`GATED_WITH_CACHE`]'s cache key
/// file, with `protection` as `prod`'s baseline.
async fn cache_stack(protection: EnvironmentProtectionRules) -> Stack {
    let mut s = Stack::new(protection).await;
    s.snapshots = Some(Arc::new(FilesOracle(
        [(
            ("root-src".to_string(), "package-lock.json".to_string()),
            "blob-lock".to_string(),
        )]
        .into(),
    )));
    s.exec.set_output("src", "root-src");
    s
}

/// Run [`GATED_WITH_CACHE`] through its approval: `build` before the gate
/// uses the ref's scope, and `cloud` after it the Environment's. `cloud`
/// has no secret, no grant and no `deploy:` mark, so it does not use the
/// Environment's authority by itself; a cloud identity it asked for would.
async fn cloud_approved(s: &Stack) -> RunId {
    let run = s.dispatch(GATED_WITH_CACHE).await.expect("admitted");
    s.tick(&run, 6).await;
    assert_eq!(cache_scope(s, &run, "build").await, REF);
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "cloud").await, StepStatus::Succeeded);
    assert_eq!(cache_scope(s, &run, "cloud").await, ENV);
    run
}

/// Rerun `cloud`, tick, and return the cache scope the rerun launched
/// with. The rerun is not refused: `cloud` does not use the Environment's
/// authority, so only what it is given depends on the approval.
async fn rerun_cloud(s: &Stack, run: &RunId) -> &'static str {
    scarab_engine::rerun_step(
        s.db.as_ref(),
        s.clock.as_ref(),
        run,
        &StepId("cloud".into()),
        None,
    )
    .await
    .unwrap();
    s.tick(run, 4).await;
    assert_eq!(s.status(run, "cloud").await, StepStatus::Succeeded);
    cache_scope(s, run, "cloud").await
}

/// Review round 2 (red team): what the Environment gives a Step that does
/// not use its authority is checked as an authority Step's launch is. A
/// rerun of `cloud` within the maximum approval age, with the approvers and
/// refs unchanged, keeps the Environment's.
#[tokio::test]
async fn a_fresh_approval_keeps_what_the_environment_gives() {
    let s = cache_stack(rules(&[ME])).await;
    let run = cloud_approved(&s).await;
    s.clock.advance(60_000);
    assert_eq!(rerun_cloud(&s, &run).await, ENV);
}

/// git-bug 7c2514a: whether the approval admitted a Step is part of its
/// Attempt's one `step.admit` decision. A launch of the same Attempt
/// delivered again after the approval aged out keeps what the first launch
/// had; a rerun (a new Attempt) does not, below.
#[tokio::test]
async fn a_redelivered_launch_keeps_the_recorded_approval() {
    let mut protection = rules(&[ME]);
    protection.approval_gate.max_approval_age_s = 3_600;
    let s = cache_stack(protection).await;
    let run = cloud_approved(&s).await;
    s.clock.advance(2 * 3_600_000);

    let sr =
        s.db.steps_of_run(&run)
            .await
            .unwrap()
            .into_iter()
            .find(|x| x.step.0 == "cloud")
            .unwrap();
    // The spec as the scheduler hands it to the launch: the ref's key, with
    // the Environment's riding along for the launch to choose.
    let project = s.db.run_project(&run).await.unwrap().expect("a project");
    let lock = [("package-lock.json".to_string(), "blob-lock".to_string())];
    let mut spec = s
        .exec
        .launched_spec(&FakeExecutor::handle_for(&sr))
        .expect("launched once");
    let cache = spec.cache.as_mut().expect("a cache");
    cache.approved = Some(scarab_engine::CacheResolution {
        key: scarab_engine::cache_key(&project, "env:prod", &lock),
        restore: Vec::new(),
    });
    cache.key = Some(scarab_engine::cache_key(&project, "refs/heads/main", &lock));
    scarab_engine::ports::Executor::launch(&s.launcher(), &sr, &spec)
        .await
        .expect("the redelivered launch is admitted");
    assert_eq!(cache_scope(&s, &run, "cloud").await, ENV);
}

/// Review round 2 (red team): once the approval is older than the maximum
/// approval age, a rerun of `cloud` does not get what the Environment gives.
#[tokio::test]
async fn a_stale_approval_withholds_what_the_environment_gives() {
    let mut protection = rules(&[ME]);
    protection.approval_gate.max_approval_age_s = 3_600;
    let s = cache_stack(protection).await;
    let run = cloud_approved(&s).await;
    s.clock.advance(3_601_000);
    assert_eq!(rerun_cloud(&s, &run).await, REF);
}

/// Review round 2 (red team): once the approvers changed since the gate
/// released, a rerun of `cloud` does not get what the Environment gives.
#[tokio::test]
async fn changed_approvers_withhold_what_the_environment_gives() {
    let s = cache_stack(rules(&[ME])).await;
    let run = cloud_approved(&s).await;
    s.set_protection(rules(&[ME, "carol"])).await;
    assert_eq!(rerun_cloud(&s, &run).await, REF);
}

/// Review round 2 (red team): once the Run's ref is no longer allowed, a
/// rerun of `cloud` does not get what the Environment gives.
#[tokio::test]
async fn a_disallowed_ref_withholds_what_the_environment_gives() {
    let s = cache_stack(rules(&[ME])).await;
    let run = cloud_approved(&s).await;
    let mut protection = rules(&[ME]);
    protection.allowed_refs = vec!["refs/heads/release".into()];
    s.set_protection(protection).await;
    assert_eq!(rerun_cloud(&s, &run).await, REF);
}

/// Review round 2 (red team), the attack as found: 48 h after the approval
/// (default maximum age 24 h), with the approvers changed and the ref
/// disallowed, the rerun of `ship` is refused and the rerun of `cloud`
/// launches without what the Environment gives.
#[tokio::test]
async fn a_rerun_long_after_the_approval_is_not_the_environments_and_the_deploy_is_refused() {
    let s = cache_stack(rules(&[ME])).await;
    let run = cloud_approved(&s).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
    s.clock.advance(48 * 3_600_000);
    let mut protection = rules(&["carol"]);
    protection.allowed_refs = vec!["refs/heads/release".into()];
    s.set_protection(protection).await;
    scarab_engine::rerun_step(
        s.db.as_ref(),
        s.clock.as_ref(),
        &run,
        &StepId("ship".into()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(rerun_cloud(&s, &run).await, REF);
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let (_, refusal) = latest_refusal(&s, &run, "ship").await;
    assert!(refusal.contains("is no longer allowed"), "{refusal}");
}

/// A gated Pipeline whose Steps before and after the gate both cache, keyed
/// on `package-lock.json` from `src`'s output. `ship` uses the Environment's
/// authority, which makes `approve` its approval gate.
const GATED_WITH_CACHE: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: src, image: busybox, command: ["true"] }
  - id: build
    image: busybox
    command: ["true"]
    needs: [src]
    cache: { dirs: [node_modules], key: [package-lock.json] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
  - id: cloud
    image: busybox
    command: ["true"]
    needs: [approve, src]
    cache: { dirs: [node_modules], key: [package-lock.json] }
"#;

/// The cache key `step`'s latest attempt launched with, and whether the
/// Environment's resolution still rode along.
async fn launched_cache(s: &Stack, run: &RunId, step: &str) -> (Option<String>, bool) {
    let sr =
        s.db.steps_of_run(run)
            .await
            .unwrap()
            .into_iter()
            .find(|x| x.step.0 == step)
            .unwrap();
    let cache = s
        .exec
        .launched_spec(&FakeExecutor::handle_for(&sr))
        .and_then(|spec| spec.cache)
        .expect("launched with a cache");
    (cache.key, cache.approved.is_some())
}

/// git-bug 31a2533 (red team K2): a Step before the Environment approval
/// gate reads and writes its ref's cache scope, never `env:prod`, so a push
/// that names `prod` cannot fill what the approved deploy restores. A Step
/// the approved gate admits uses `env:prod`, the same test that gives it
/// its cloud identities.
#[tokio::test]
async fn only_a_step_the_approved_gate_admits_uses_the_environments_cache_scope() {
    let mut s = Stack::new(rules(&[ME])).await;
    s.snapshots = Some(Arc::new(FilesOracle(
        [(
            ("root-src".to_string(), "package-lock.json".to_string()),
            "blob-lock".to_string(),
        )]
        .into(),
    )));
    s.exec.set_output("src", "root-src");
    let run = s.dispatch(GATED_WITH_CACHE).await.expect("admitted");
    let project = s.db.run_project(&run).await.unwrap().expect("a project");
    let lock = [("package-lock.json".to_string(), "blob-lock".to_string())];
    let ref_key = scarab_engine::cache_key(&project, "refs/heads/main", &lock);
    let env_key = scarab_engine::cache_key(&project, "env:prod", &lock);

    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "build").await, StepStatus::Succeeded);
    assert_eq!(
        launched_cache(&s, &run, "build").await,
        (Some(ref_key), false),
        "before the gate: the ref's scope, and the Environment's key is dropped"
    );

    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "cloud").await, StepStatus::Succeeded);
    assert_eq!(
        launched_cache(&s, &run, "cloud").await,
        (Some(env_key), false),
        "admitted by the approved gate: the Environment's scope"
    );
}

/// Dave is Admin on all orgs, holds no role in acme and is not on `prod`'s
/// list: he may write in the repository, and his approval is refused.
/// Kills: an approver by that role alone.
#[tokio::test]
async fn an_admin_on_all_orgs_is_no_approver_through_it() {
    use scarab_identity::RbacStore;
    use scarab_testkit::SeedRoles;
    let mut s = Stack::new(rules(&["ada"])).await;
    sign_in_approvers(&mut s, &["ada", "dave"]).await;
    let rbac = s.standing.as_ref().expect("signed in").rbac.clone();
    rbac.revoke("dave", &scarab_identity::Scope::Org("acme".into()))
        .await
        .unwrap();
    rbac.know_org("acme");
    rbac.grant_all_orgs_role(&scarab_identity::AllOrgsRole {
        subject: "dave".into(),
        role: scarab_identity::Role::Admin,
        granted_by: "root".into(),
        granted_at: 0,
    })
    .await
    .unwrap();
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;

    let (status, body) = approve_as(&s, &run, "dave").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "not_an_approver", "{body}");
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
}
