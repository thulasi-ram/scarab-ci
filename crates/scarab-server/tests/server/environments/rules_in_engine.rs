//! The Environment's approval-gate rules are built-in rules of the policy
//! engine (ADR-0078 §6, git-bug c2f97b4): each checkpoint's PolicyDecision
//! names the built-in rule, and a CEL Policy at the same checkpoint can deny
//! where the built-in rule allows.
//!
//! - `run.create`: the gate requirement (the gate the Environment adds, or
//!   the refusal in missing-gate mode `refuse`);
//! - `gate.resolve`: the release rules (approvers, count, wait timer);
//! - `step.admit`: the launch-time re-check.
//!
//! Hermetic: in-memory Db, governance, Policies and forge, a fake clock and
//! executor.

use scarab_project::EnvironmentGovernanceChange;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_engine::ports::{ExecState, Executor};
use scarab_engine::stores::*;
use scarab_engine::{Clock, Db, RunId, Scheduler, StepStatus};
use scarab_forge::RepoRef;
use scarab_policy::decision::{DecisionOutcome, PolicyOutcome};
use scarab_policy::policy::{Checkpoint, Policy};
use scarab_policy::store::{DecisionRecord, NewPolicy, PolicyScope, PolicyStore};
use scarab_project::{
    ApprovalGateRules, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProtectionRules, MissingGateMode,
};
use scarab_server::{
    dispatch_run, router, AdmissionPorts, AppState, DispatchError, DispatchKind, LogService,
    SecretInjectingExecutor,
};
use scarab_testkit::{
    FakeClock, FakeExecutor, FakeForge, FakeSecrets, InMemoryDb, InMemoryEnvironmentGovernance,
    InMemoryObjectStore, InMemoryPolicies,
};

/// The principal an API call is made as with auth off.
const ME: &str = "anonymous";

const UNGATED: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [build] }
"#;

const GATED: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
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
    policies: Arc<InMemoryPolicies>,
    exec: Arc<FakeExecutor>,
    app: axum::Router,
}

impl Stack {
    async fn new(protection: EnvironmentProtectionRules) -> Self {
        Self::with_identities(protection, None).await
    }

    /// [`Stack::new`], with people pinned in `identities` when given.
    async fn with_identities(
        protection: EnvironmentProtectionRules,
        identities: Option<Arc<scarab_testkit::InMemoryIdentities>>,
    ) -> Self {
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
        let policies = Arc::new(InMemoryPolicies::new());
        // A gate's condition records its decision with the reach, as the
        // Postgres store does in one transaction.
        db.record_policy_decisions_in(policies.clone());
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        let mut state = AppState::new(db.clone(), clock.clone(), logs)
            .with_environment_governance(governance.clone())
            .with_policies(policies.clone());
        if let Some(identities) = identities {
            state = state.with_identities(identities);
        }
        let app = router(state);
        Self {
            db,
            clock,
            governance,
            policies,
            exec: Arc::new(FakeExecutor::new()),
            app,
        }
    }

    /// An enforced org Policy at `checkpoint` denying when `when` holds.
    async fn deny_policy(&self, checkpoint: &str, when: &str) {
        self.policies
            .create(&NewPolicy {
                id: format!("p-{checkpoint}"),
                scope: PolicyScope::Org { org: "acme".into() },
                body: Policy::from_json(json!({
                    "name": format!("no-{}", checkpoint.replace('.', "-")),
                    "checkpoint": checkpoint,
                    "rules": [{ "when": when, "effect": "deny", "message": "not you" }],
                }))
                .expect("a valid Policy"),
                author: "admin".into(),
                reason: "test".into(),
                at: 1,
                source: None,
                step_up_ref: None,
            })
            .await
            .expect("saved");
    }

    async fn dispatch(&self, yaml: &str) -> Result<RunId, DispatchError> {
        self.dispatch_as("bob", yaml).await
    }

    /// [`Stack::dispatch`], started by `actor`.
    async fn dispatch_as(&self, actor: &str, yaml: &str) -> Result<RunId, DispatchError> {
        dispatch_run(
            &FakeForge::new()
                .with_file(".scarab/deploy.yaml", yaml)
                .with_commit(
                    "refs/heads/main",
                    "1234567890abcdef1234567890abcdef12345678",
                ),
            self.db.as_ref(),
            self.clock.as_ref(),
            AdmissionPorts::governance(Some(self.governance.as_ref()))
                .with_policies(self.policies.as_ref()),
            actor.into(),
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

    /// The launch path: `SecretInjectingExecutor` with the governance, the
    /// Policies and this clock, over the fake executor.
    fn launcher(&self) -> SecretInjectingExecutor {
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            self.db.clone(),
        ));
        SecretInjectingExecutor::new(
            self.exec.clone(),
            self.db.clone() as Arc<dyn Db>,
            // `TOKEN`, set for `prod`: a Step that declares it resolves it.
            Arc::new(FakeSecrets::new().with_secret(
                &scarab_secrets::SecretScope::EnvironmentProject {
                    org: "acme".into(),
                    project: "web".into(),
                    environment: "prod".into(),
                },
                "TOKEN",
                b"t",
            )),
            logs,
        )
        .with_environment_governance(self.governance.clone())
        .with_policies(self.policies.clone())
        .with_clock(self.clock.clone())
    }

    /// Store a `step.admit` deny Policy named `name` that refuses when
    /// `when` holds.
    async fn step_admit_policy(&self, name: &str, when: &str) {
        self.policies
            .create(&NewPolicy {
                id: format!("p-{name}"),
                scope: PolicyScope::Org { org: "acme".into() },
                body: Policy::from_json(json!({
                    "name": name,
                    "checkpoint": "step.admit",
                    "rules": [{ "when": when, "effect": "deny", "message": "not you" }],
                }))
                .expect("a valid Policy"),
                author: "admin".into(),
                reason: "test".into(),
                at: 1,
                source: None,
                step_up_ref: None,
            })
            .await
            .expect("saved");
    }

    async fn tick(&self, run: &RunId, n: usize) {
        let exec = self.launcher();
        let sched = Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            &exec,
            "sched",
        );
        for _ in 0..n {
            self.exec.script_outcome(ExecState::Succeeded);
            sched.tick(run).await.unwrap();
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

    async fn approve(&self, run: &RunId, gate: &str) -> (StatusCode, Value) {
        let body = crate::common::approve_body(self.db.as_ref(), run, gate).await;
        let resp = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/v1/runs/{}/gates/{gate}/approve", run.0))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, body)
    }

    async fn decisions(&self, run: &RunId, checkpoint: Checkpoint) -> Vec<DecisionRecord> {
        self.policies
            .decisions_for_run(&run.0)
            .await
            .unwrap()
            .into_iter()
            .filter(|d| d.decision.checkpoint == checkpoint)
            .collect()
    }
}

/// The result of the built-in rule `id` in `d`.
fn builtin<'a>(d: &'a DecisionRecord, id: &str) -> &'a PolicyOutcome {
    &d.decision
        .results
        .iter()
        .find(|r| r.policy_id == id)
        .unwrap_or_else(|| panic!("no `{id}` in {:?}", d.decision.results))
        .outcome
}

/// `run.create`: the gate the Environment adds is the engine's decision,
/// recorded with the Run even with no Policy stored.
#[tokio::test]
async fn run_create_records_the_gate_requirement() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(UNGATED).await.expect("admitted");
    let decisions = s.decisions(&run, Checkpoint::RunCreate).await;
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert_eq!(
        builtin(&decisions[0], "builtin:environment_approval_gate"),
        &PolicyOutcome::GateAdded {
            gate: "environment-approval".into(),
            fronts: vec!["ship".into()],
        }
    );
    assert_eq!(decisions[0].decision.outcome, DecisionOutcome::Allow);
    // The recorded input is the Run as stored: with the added gate.
    let gates = decisions[0].decision.input["gates"].as_array().unwrap();
    assert_eq!(gates[0]["id"], "environment-approval");
    assert_eq!(gates[0]["origin"][0]["kind"], "environment");
}

/// `run.create` in missing-gate mode `refuse`: the Run is refused as
/// before, and the org's decision log records the built-in rule's deny.
#[tokio::test]
async fn run_create_records_the_refusal_in_the_org_log() {
    let mut protection = rules(&[ME]);
    protection.approval_gate = ApprovalGateRules {
        missing_gate: MissingGateMode::Refuse,
        ..Default::default()
    };
    let s = Stack::new(protection).await;
    let err = s.dispatch(UNGATED).await.expect_err("refused");
    assert!(matches!(err, DispatchError::ApprovalGate(_)), "{err:?}");
    let log = s.policies.org_decisions("acme", 0, None).await.unwrap();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].run_id, None);
    assert!(log[0].decision.is_denied());
    assert!(matches!(
        builtin(&log[0], "builtin:environment_approval_gate"),
        PolicyOutcome::Denied { messages } if messages[0].contains("refuses such a Run")
    ));
}

/// `gate.resolve`: each approval of an Environment approval gate is a
/// decision naming the release rule; it holds the gate while an approver is
/// missing, and passes once the approvals are in.
#[tokio::test]
async fn gate_resolve_records_the_release_rule() {
    let s = Stack::new(rules(&[ME, "amy"])).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 4).await;

    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "{body}");
    let decisions = s.decisions(&run, Checkpoint::GateResolve).await;
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert_eq!(decisions[0].step_id.as_deref(), Some("approve"));
    assert!(matches!(
        builtin(&decisions[0], "builtin:environment_approval_release"),
        PolicyOutcome::Requires { messages } if messages[0].contains("`amy`")
    ));
    assert_eq!(
        decisions[0].decision.input["approvals"],
        json!([ME]),
        "{:?}",
        decisions[0].decision.input
    );
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
}

/// Where self-approval is refused, the recorded decision names whose approval
/// is left out.
/// Kills: a gate that waits on, with a record that does not say why.
#[tokio::test]
async fn gate_resolve_records_whose_approval_is_left_out() {
    let mut protection = rules(&[ME, "amy", "carl"]);
    protection.approval_gate.required_approvals = Some(2);
    protection.approval_gate.self_approval = scarab_project::SelfApproval::Refuse;
    let s = Stack::new(protection).await;
    let run = s.dispatch_as("amy", GATED).await.expect("admitted");
    s.tick(&run, 4).await;
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let decisions = s.decisions(&run, Checkpoint::GateResolve).await;
    let PolicyOutcome::Requires { messages } =
        builtin(&decisions[0], "builtin:environment_approval_release")
    else {
        panic!("the gate waits: {decisions:?}");
    };
    let said = messages.join("; ");
    assert!(
        said.contains("the approval of `amy` does not count"),
        "{said}"
    );
    assert!(
        !said.contains("missing required approval from `amy`"),
        "{said}"
    );
}

/// A Run's decisions name approvers by handle (flow audit 0.14.0 L11): the
/// release rule compares ids, so the message it records quotes amy's id,
/// and `GET /v1/runs/{id}/policy-decisions` shows her handle in its place.
/// Kills: an unreadable `p_…` id on the Run page's decision strip.
#[tokio::test]
async fn a_runs_decisions_name_approvers_by_handle() {
    use scarab_identity::IdentityStore;
    let identities = Arc::new(scarab_testkit::InMemoryIdentities::new());
    let amy = identities
        .sign_in(
            &scarab_identity::ProviderIdentity {
                provider: "github".into(),
                external_id: "7".into(),
                handle: "amy".into(),
                email: None,
                email_verified: false,
                display_name: None,
            },
            "github:amy",
            scarab_identity::Placeholder::Never,
            0,
        )
        .await
        .unwrap();
    let s = Stack::with_identities(rules(&[ME, "github:amy"]), Some(identities)).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 4).await;
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let quoted_id = format!("`{}`", amy.id);
    let decisions = s.decisions(&run, Checkpoint::GateResolve).await;
    assert!(matches!(
        builtin(&decisions[0], "builtin:environment_approval_release"),
        PolicyOutcome::Requires { messages } if messages[0].contains(&quoted_id)
    ));

    let resp = s
        .app
        .clone()
        .oneshot(
            Request::get(format!("/v1/runs/{}/policy-decisions", run.0))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("missing required approval from `github:amy`"),
        "{text}"
    );
    assert!(!text.contains(&quoted_id), "{text}");
}

/// `gate.resolve`: a CEL Policy denies an approval the release rule would
/// release on. The approval is refused before it is recorded, and the
/// decision names the Policy beside the built-in rule.
#[tokio::test]
async fn a_gate_resolve_policy_denies_what_the_release_rule_allows() {
    let s = Stack::new(rules(&[ME])).await;
    s.deny_policy(
        "gate.resolve",
        "gate.environment_approval_gate && actor.principal == 'anonymous'",
    )
    .await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 4).await;

    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.as_str()
            .unwrap()
            .contains("policy `no-gate-resolve`: not you"),
        "{body}"
    );
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
    let approvals = scarab_engine::gate_approvers(
        &s.db.events(&run).await.unwrap(),
        &scarab_engine::StepId("approve".into()),
    );
    assert!(approvals.is_empty(), "the approval is not recorded");

    let decisions = s.decisions(&run, Checkpoint::GateResolve).await;
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert!(decisions[0].decision.is_denied());
    assert_eq!(
        builtin(&decisions[0], "builtin:environment_approval_release"),
        &PolicyOutcome::Passed,
        "the release rule alone would release"
    );
}

/// The rule `policies.mdx` gives against self-approval: the person who
/// started the Run, or whose Rerun began its current Take, cannot approve.
const NO_SELF_APPROVAL: &str =
    "actor != null && ((has(run.started_by_id) && actor.principal_id == run.started_by_id) \
     || (has(run.restarted_by_id) && actor.principal_id == run.restarted_by_id))";

/// The same rule for a deploy gate, closed: a Run that names no starter is
/// refused too.
const NO_SELF_APPROVAL_CLOSED: &str = "actor != null && gate.environment_approval_gate \
     && (!has(run.started_by_id) || actor.principal_id == run.started_by_id \
     || (has(run.restarted_by_id) && actor.principal_id == run.restarted_by_id))";

/// `gate.resolve` reads who started the Run (flow audit 0.21.0 L3): the
/// documented rule refuses the starter's own approval, before it is
/// recorded, and lets another person approve. Kills: an input with no
/// starter, under which the rule never matches.
#[tokio::test]
async fn a_gate_resolve_policy_can_refuse_the_starters_own_approval() {
    let s = Stack::new(rules(&[ME])).await;
    s.deny_policy("gate.resolve", NO_SELF_APPROVAL).await;

    let own = s.dispatch_as(ME, GATED).await.expect("admitted");
    s.tick(&own, 4).await;
    let (status, body) = s.approve(&own, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(s.status(&own, "approve").await, StepStatus::Pending);
    let input = &s.decisions(&own, Checkpoint::GateResolve).await[0]
        .decision
        .input;
    assert_eq!(input["run"]["started_by"], json!(ME), "{input}");

    let bobs = s.dispatch(GATED).await.expect("admitted");
    s.tick(&bobs, 4).await;
    let (status, body) = s.approve(&bobs, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let input = &s.decisions(&bobs, Checkpoint::GateResolve).await[0]
        .decision
        .input;
    assert_eq!(input["run"]["started_by_id"], json!("bob"), "{input}");
    assert!(input["run"]["restarted_by_id"].is_null(), "{input}");
}

/// Bob starts the Run; the approver reruns the gate, which begins a new
/// Take, and then cannot approve it under the documented rule. Kills: a
/// starter read from the trigger alone, which lets a person rerun someone
/// else's Run and approve their own Take.
#[tokio::test]
async fn a_person_who_reran_the_run_cannot_approve_it() {
    let s = Stack::new(rules(&[ME])).await;
    s.deny_policy("gate.resolve", NO_SELF_APPROVAL).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 4).await;
    scarab_engine::rerun_step(
        s.db.as_ref(),
        s.clock.as_ref(),
        &run,
        &scarab_engine::StepId("approve".into()),
        Some(ME.into()),
    )
    .await
    .expect("rerun");
    s.tick(&run, 2).await;

    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
    let input = &s.decisions(&run, Checkpoint::GateResolve).await[0]
        .decision
        .input;
    assert_eq!(input["run"]["started_by_id"], json!("bob"), "{input}");
    assert_eq!(input["run"]["restarted_by_id"], json!(ME), "{input}");
}

/// A Run that names no starter (here a dispatch recorded with no actor):
/// the documented rule lets the approval through, and the closed form for
/// deploy gates refuses it. Kills: a closed form that a missing starter
/// slips past.
#[tokio::test]
async fn the_closed_rule_refuses_a_run_with_no_starter() {
    for (when, refused) in [(NO_SELF_APPROVAL, false), (NO_SELF_APPROVAL_CLOSED, true)] {
        let s = Stack::new(rules(&[ME])).await;
        s.deny_policy("gate.resolve", when).await;
        let run = s.dispatch_as("", GATED).await.expect("admitted");
        s.tick(&run, 4).await;
        let (status, body) = s.approve(&run, "approve").await;
        let expected = if refused {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::ACCEPTED
        };
        assert_eq!(status, expected, "{when}: {body}");
        let input = &s.decisions(&run, Checkpoint::GateResolve).await[0]
            .decision
            .input;
        assert!(input["run"]["started_by_id"].is_null(), "{input}");
    }
}

/// `gate.resolve` (C-05): an approval recorded between this approval's
/// decision and its own record makes the server decide again, and a deny in
/// that second decision is enforced like the first. Here `carol` approves
/// while `anonymous`'s approval is in flight: the decision over `anonymous`
/// alone allows, the one over both denies. The interleaving is constructed:
/// carol's approval is appended just before anonymous's.
#[tokio::test]
async fn a_racing_approval_cannot_slip_past_a_gate_resolve_deny() {
    let s = Stack::new(rules(&[ME])).await;
    s.deny_policy("gate.resolve", "'carol' in approvals").await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);

    let gate = scarab_engine::StepId("approve".into());
    let (db, r) = (s.db.clone(), run.clone());
    s.db.interleave_before_next(
        "append_on_open_wait",
        Box::new(move || {
            Box::pin(async move {
                db.append_event(&scarab_engine::EventKind {
                    version: scarab_engine::EVENT_VERSION,
                    run: r,
                    kind: scarab_engine::EventPayload::GateApproved {
                        step: scarab_engine::StepId("approve".into()),
                        by: "carol".into(),
                        via: None,
                    },
                    at: scarab_engine::Timestamp(1_000),
                })
                .await
                .unwrap();
            })
        }),
    );

    let (status, body) = s.approve(&run, "approve").await;
    assert!(!s.db.interleave_armed(), "carol's approval was appended");
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(
        body.as_str()
            .unwrap()
            .contains("policy `no-gate-resolve`: not you"),
        "{body}"
    );
    // Both approvals are recorded: the first decision (over `anonymous`
    // alone) allowed, so the request reached the second.
    let approvals = scarab_engine::gate_approvers(&s.db.events(&run).await.unwrap(), &gate);
    assert_eq!(approvals, vec!["carol".to_string(), ME.to_string()]);
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
    let decisions = s.decisions(&run, Checkpoint::GateResolve).await;
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert!(decisions[0].decision.is_denied());
    assert_eq!(
        decisions[0].decision.input["approvals"],
        json!(["carol", ME])
    );
}

/// `gate.resolve` at a timer release (flow audit 0.14.0 L9): carol and
/// `anonymous` approved, the approvals met the rules, and the wait timer
/// holds the gate. A Policy denying approvals by carol is added while it
/// waits. When the timer runs out the gate does not release: each
/// approval is decided again under the Policies as they are now, and the
/// gate fails with the Policy's message.
/// Kills: a timer release that never consults `gate.resolve` again, and
/// one that decides only for the last approver.
#[tokio::test]
async fn a_gate_resolve_policy_added_while_the_timer_holds_the_gate_refuses_the_release() {
    let mut protection = rules(&[ME, "carol"]);
    protection.wait_timer_s = 60;
    protection.approval_gate.required_approvals = Some(2);
    let s = Stack::new(protection).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 4).await;
    let gate = scarab_engine::StepId("approve".into());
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

    s.deny_policy("gate.resolve", "actor.principal == 'carol'")
        .await;
    s.clock.advance(60_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Failed);
    let reason =
        s.db.events(&run)
            .await
            .unwrap()
            .iter()
            .find_map(|e| match &e.kind {
                scarab_engine::EventPayload::GateResolved {
                    step,
                    passed: false,
                    reason,
                    ..
                } if *step == gate => reason.clone(),
                _ => None,
            })
            .expect("the gate failed with a reason");
    assert!(
        reason.contains("policy `no-gate-resolve`: not you"),
        "{reason}"
    );
    assert_ne!(s.status(&run, "ship").await, StepStatus::Succeeded);
    let decisions = s.decisions(&run, Checkpoint::GateResolve).await;
    let last = decisions.last().expect("the release's decision");
    assert!(last.decision.is_denied(), "{decisions:?}");
    assert_eq!(last.decision.input["actor"]["principal"], json!("carol"));
}

impl Stack {
    /// The `step.admit` decisions recorded for `step`.
    async fn admits(&self, run: &RunId, step: &str) -> Vec<DecisionRecord> {
        self.decisions(run, Checkpoint::StepAdmit)
            .await
            .into_iter()
            .filter(|d| d.step_id.as_deref() == Some(step))
            .collect()
    }

    /// The failure detail of `step`'s last attempt.
    async fn failure(&self, run: &RunId, step: &str) -> String {
        let attempts = self
            .db
            .attempts_of_step(run, &scarab_engine::StepId(step.into()))
            .await
            .unwrap();
        let last = attempts.last().expect("an attempt");
        assert_eq!(
            last.failure,
            Some(scarab_engine::FailureKind::Config),
            "{attempts:?}"
        );
        last.failure_detail.clone().unwrap_or_default()
    }
}

/// `step.admit`: every launch in an Environment with approvers is a
/// decision naming the launch-time re-check, one per Attempt. A launch
/// past the maximum approval age is refused by it, with its own words.
#[tokio::test]
async fn step_admit_records_the_launch_recheck() {
    let mut protection = rules(&[ME]);
    protection.approval_gate.max_approval_age_s = 3_600;
    let s = Stack::new(protection).await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 4).await;

    let build = s.admits(&run, "build").await;
    assert_eq!(build.len(), 1, "{build:?}");
    assert_eq!(build[0].attempt, Some(1));
    assert_eq!(
        builtin(&build[0], "builtin:environment_approval_recheck"),
        &PolicyOutcome::Passed
    );

    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    s.clock.advance(3_601_000);
    s.tick(&run, 4).await;

    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let refusal = s.failure(&run, "ship").await;
    assert!(refusal.contains("maximum approval age"), "{refusal}");
    let ship = s.admits(&run, "ship").await;
    assert_eq!(ship.len(), 1, "{ship:?}");
    assert!(ship[0].decision.is_denied());
    assert!(matches!(
        builtin(&ship[0], "builtin:environment_approval_recheck"),
        PolicyOutcome::Denied { messages } if messages[0] == refusal
    ));
    assert!(
        ship[0].decision.input["approvals"][0]["released_at"].is_string(),
        "{}",
        ship[0].decision.input
    );
}

/// `step.admit`: a CEL Policy refuses a launch the re-check admits, and the
/// Step fails with the Policy's message.
#[tokio::test]
async fn a_step_admit_policy_denies_what_the_recheck_allows() {
    let s = Stack::new(rules(&[ME])).await;
    s.deny_policy(
        "step.admit",
        "step.uses_environment_authority && approvals.exists(a, a.gate == 'approve')",
    )
    .await;
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "build").await, StepStatus::Succeeded);
    let (status, body) = s.approve(&run, "approve").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    s.tick(&run, 4).await;

    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let refusal = s.failure(&run, "ship").await;
    assert!(
        refusal.contains("policy `no-step-admit`: not you"),
        "{refusal}"
    );
    let ship = s.admits(&run, "ship").await;
    assert_eq!(ship.len(), 1, "{ship:?}");
    assert_eq!(
        builtin(&ship[0], "builtin:environment_approval_recheck"),
        &PolicyOutcome::Passed,
        "the re-check alone admits it"
    );
}

/// X7: `step.env_secrets` names the secrets that are also environment
/// variables, so a Policy can refuse those and leave file-only secrets be.
#[tokio::test]
async fn a_step_admit_policy_sees_which_secrets_are_env_vars() {
    // `prod` with no approvers: `secrets:` needs an Environment, and no
    // approval gate stands in front of the Steps.
    let s = Stack::new(rules(&[])).await;
    s.deny_policy(
        "step.admit",
        "has(step.env_secrets) && 'TOKEN' in step.env_secrets",
    )
    .await;
    let run = s
        .dispatch(
            r#"
on:
  manual: {}
environment: prod
steps:
  - { id: files, image: busybox, command: ["true"], secrets: [TOKEN] }
  - { id: envs, image: busybox, command: ["true"], needs: [files], secrets: [{ name: TOKEN, env: true }] }
"#,
        )
        .await
        .expect("admitted");
    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "files").await, StepStatus::Succeeded);
    assert_eq!(s.status(&run, "envs").await, StepStatus::Failed);
    let envs = s.admits(&run, "envs").await;
    assert_eq!(
        envs[0].decision.input["step"]["env_secrets"],
        serde_json::json!(["TOKEN"])
    );
}

/// git-bug 7c2514a (ADR-0075 §3): one Attempt, one decision. A redelivered
/// launch of the same Attempt (a crash between the decision and the Pod, a
/// lease takeover) acts on the decision recorded first, not on a new one
/// made under a Policy stored since. The next Attempt is decided afresh.
#[tokio::test]
async fn a_redelivered_launch_acts_on_the_first_recorded_decision() {
    let s = Stack::new(rules(&[ME])).await;
    s.step_admit_policy("not-yet", "step.image == 'nope'").await;
    let run = s.dispatch(UNGOVERNED).await.expect("admitted");
    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "test").await, StepStatus::Succeeded);
    let first = s.admits(&run, "test").await;
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(!first[0].decision.is_denied());

    // A Policy that refuses `test` is stored after its launch was decided.
    s.step_admit_policy("now-no", "step.image == 'alpine'")
        .await;
    let sr =
        s.db.steps_of_run(&run)
            .await
            .unwrap()
            .into_iter()
            .find(|x| x.step.0 == "test")
            .unwrap();
    let spec = s
        .exec
        .launched_spec(&FakeExecutor::handle_for(&sr))
        .expect("launched once");
    s.launcher()
        .launch(&sr, &spec)
        .await
        .expect("the redelivered launch acts on the recorded allow");
    let after = s.admits(&run, "test").await;
    assert_eq!(
        after.len(),
        1,
        "no second decision for the Attempt: {after:?}"
    );
    assert!(!after[0].decision.is_denied());
}

/// A Run no Environment governs: ordinary CI.
const UNGOVERNED: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: test, image: alpine, command: ["true"], needs: [build] }
"#;

/// `step.admit` (S4): a CEL Policy applies to every launch its `match`
/// selects, in a Run no Environment governs as well. The built-in re-check
/// does not apply there, and nothing is recorded when no Policy is stored.
#[tokio::test]
async fn a_step_admit_policy_applies_to_a_run_no_environment_governs() {
    let s = Stack::new(rules(&[ME])).await;
    let before = s.dispatch(UNGOVERNED).await.expect("admitted");
    s.tick(&before, 6).await;
    assert_eq!(s.status(&before, "test").await, StepStatus::Succeeded);
    assert!(
        s.decisions(&before, Checkpoint::StepAdmit).await.is_empty(),
        "no Policy stored: nothing to decide or record"
    );

    s.deny_policy(
        "step.admit",
        "step.image == 'alpine' && !has(run.environment)",
    )
    .await;
    let run = s.dispatch(UNGOVERNED).await.expect("admitted");
    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "build").await, StepStatus::Succeeded);
    assert_eq!(s.status(&run, "test").await, StepStatus::Failed);
    let refusal = s.failure(&run, "test").await;
    assert!(
        refusal.contains("policy `no-step-admit`: not you"),
        "{refusal}"
    );
    let build = s.admits(&run, "build").await;
    assert_eq!(build.len(), 1, "{build:?}");
    assert!(!build[0].decision.is_denied());
    let test = s.admits(&run, "test").await;
    assert_eq!(test.len(), 1, "{test:?}");
    assert!(test[0].decision.is_denied());
    assert!(
        test[0]
            .decision
            .results
            .iter()
            .all(|r| !r.policy_id.starts_with("builtin:")),
        "no built-in rule in a Run no Environment governs: {:?}",
        test[0].decision.results
    );
    assert_eq!(test[0].decision.input["run"]["id"], run.0.as_str());
    assert!(test[0]
        .decision
        .input
        .get("environment")
        .is_none_or(Value::is_null));
}

/// A gate with a condition in a Run no Environment governs (ADR-0091 §2).
const CONDITIONED: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - id: qa
    needs: [build]
    gate: { kind: manual, approve_when: "run.steps.build.status == 'succeeded'" }
  - { id: test, image: alpine, command: ["true"], needs: [qa] }
"#;

impl Stack {
    /// `step`'s entry of `GET /v1/runs/{id}`.
    async fn step_json(&self, run: &RunId, step: &str) -> Value {
        let resp = self
            .app
            .clone()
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
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        body["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == step)
            .cloned()
            .unwrap_or_else(|| panic!("no step `{step}` in {body}"))
    }
}

/// `gate.resolve` decides an approval by condition: with no Policy stored
/// the condition approves the gate, which the Run page shows as approved
/// by its condition with the values it read.
#[tokio::test]
async fn a_true_condition_approves_its_gate_and_the_run_page_says_so() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(CONDITIONED).await.expect("admitted");
    s.tick(&run, 6).await;

    assert_eq!(s.status(&run, "qa").await, StepStatus::Succeeded);
    assert_eq!(s.status(&run, "test").await, StepStatus::Succeeded);
    let qa = s.step_json(&run, "qa").await;
    assert_eq!(qa["gate_state"], "passed", "{qa}");
    assert_eq!(qa["approve_when"], "run.steps.build.status == 'succeeded'");
    assert_eq!(
        qa["gate_condition"],
        json!({
            "approved": true,
            "expression": "run.steps.build.status == 'succeeded'",
            "values": { "run.steps.build.status": "succeeded" },
        }),
        "{qa}"
    );
    assert!(qa["gate_resolution"].get("by").is_none(), "{qa}");
    assert!(s.decisions(&run, Checkpoint::GateResolve).await.is_empty());
}

/// A `gate.resolve` Policy that refuses approvals by condition leaves the
/// gate waiting for a person, with the Policy's reason on it; a person's
/// approval is not an approval by condition, so the same rule allows it.
#[tokio::test]
async fn a_gate_resolve_policy_can_refuse_approvals_by_condition() {
    let s = Stack::new(rules(&[ME])).await;
    s.deny_policy("gate.resolve", "condition != null && gate.id == 'qa'")
        .await;
    let run = s.dispatch(CONDITIONED).await.expect("admitted");
    s.tick(&run, 6).await;

    assert_eq!(s.status(&run, "qa").await, StepStatus::Pending);
    let qa = s.step_json(&run, "qa").await;
    assert_eq!(qa["gate_state"], "open", "{qa}");
    assert_eq!(qa["gate_condition"]["approved"], false, "{qa}");
    assert!(
        qa["gate_condition"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("not you")),
        "{qa}"
    );
    let decisions = s.decisions(&run, Checkpoint::GateResolve).await;
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    assert!(decisions[0].decision.is_denied());

    let (status, body) = s.approve(&run, "qa").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "test").await, StepStatus::Succeeded);
}

/// A gate with a `skip_when` that reads its need's status (ADR-0094).
const SKIPPABLE: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - id: qa
    needs: [build]
    gate: manual
    skip_when: "run.steps.build.status == 'succeeded'"
  - { id: test, image: alpine, command: ["true"], needs: [qa] }
"#;

impl Stack {
    /// `POST /v1/runs/{id}/gates/{gate}/ask-anyway`.
    async fn ask_anyway(&self, run: &RunId, gate: &str) -> (StatusCode, Value) {
        self.ask_anyway_at(run, gate, None).await
    }

    /// [`Stack::ask_anyway`] with `tag` as its `If-Match`.
    async fn ask_anyway_at(
        &self,
        run: &RunId,
        gate: &str,
        tag: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("/v1/runs/{}/gates/{gate}/ask-anyway", run.0));
        if let Some(tag) = tag {
            req = req.header("if-match", tag);
        }
        let resp = self
            .app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, body)
    }
}

/// A gate its `skip_when` skipped shows on the Run page as skipped by
/// condition, with the values it read, and the Step behind it names it.
/// Ask anyway re-arms the gate without the condition: it waits for a
/// person, and the page says who asked.
#[tokio::test]
async fn a_gate_skipped_by_condition_shows_why_and_ask_anyway_brings_it_back() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(SKIPPABLE).await.expect("admitted");
    s.tick(&run, 6).await;

    assert_eq!(s.status(&run, "qa").await, StepStatus::Skipped);
    assert_eq!(s.status(&run, "test").await, StepStatus::Skipped);
    let qa = s.step_json(&run, "qa").await;
    assert_eq!(qa["skip_when"], "run.steps.build.status == 'succeeded'");
    assert_eq!(
        qa["skip_condition"],
        json!({
            "state": "skipped",
            "expression": "run.steps.build.status == 'succeeded'",
            "values": { "run.steps.build.status": "succeeded" },
        }),
        "{qa}"
    );
    let test = s.step_json(&run, "test").await;
    assert_eq!(test["skipped_by_condition_need"], "qa", "{test}");

    let (status, body) = s.ask_anyway(&run, "qa").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["target"], "qa", "{body}");
    s.tick(&run, 4).await;

    assert_eq!(s.status(&run, "qa").await, StepStatus::Pending);
    let qa = s.step_json(&run, "qa").await;
    assert_eq!(qa["gate_state"], "open", "{qa}");
    assert_eq!(qa["skip_condition"]["state"], "asked_anyway", "{qa}");
    assert_eq!(qa["skip_condition"]["by"], ME, "{qa}");
    let test = s.step_json(&run, "test").await;
    assert!(test.get("skipped_by_condition_need").is_none(), "{test}");
}

/// Ask anyway sent again with the tag it was first sent with, after its
/// answer was lost: 412, as for a Rerun and a Retry
/// (`runs::rerun::confirm_body`).
#[tokio::test]
async fn ask_anyway_sent_again_with_its_tag_is_refused() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(SKIPPABLE).await.expect("admitted");
    s.tick(&run, 6).await;
    let read = "\"0\"";
    let (status, body) = s.ask_anyway_at(&run, "qa", Some(read)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["rerun_etag"], "\"1\"", "{body}");
    let (status, body) = s.ask_anyway_at(&run, "qa", Some(read)).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
}

/// A gate rejected after Ask anyway, then re-armed by a Rerun: before the
/// scheduler reaches it again, the Run page already says it will ask a
/// person, naming who rejected it, and never that its condition is still
/// to be decided.
#[tokio::test]
async fn a_rejected_gate_re_armed_shows_it_asks_a_person_before_it_is_reached() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s.dispatch(SKIPPABLE).await.expect("admitted");
    s.tick(&run, 6).await;
    let (status, body) = s.ask_anyway(&run, "qa").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    s.tick(&run, 4).await;
    let qa = scarab_engine::StepId("qa".into());
    scarab_engine::reject_gate(
        &*s.db,
        &*s.clock,
        &run,
        &qa,
        scarab_engine::GateRejection {
            by: ME,
            reason: "no",
            via: None,
            wait: None,
        },
    )
    .await
    .unwrap();
    scarab_engine::rerun_step(&*s.db, &*s.clock, &run, &qa, None)
        .await
        .unwrap();

    let qa = s.step_json(&run, "qa").await;
    assert_eq!(qa["status"], "pending", "{qa}");
    assert_eq!(qa["skip_condition"]["state"], "asked_again", "{qa}");
    assert_eq!(qa["skip_condition"]["by"], ME, "{qa}");
}

/// Ask anyway on a gate its condition did not skip is a 409, and the Run
/// page shows the reason the gate was not skipped.
#[tokio::test]
async fn ask_anyway_on_a_gate_not_skipped_is_a_conflict() {
    let s = Stack::new(rules(&[ME])).await;
    let run = s
        .dispatch(&SKIPPABLE.replace("== 'succeeded'", "== 'failed'"))
        .await
        .expect("admitted");
    s.tick(&run, 6).await;

    assert_eq!(s.status(&run, "qa").await, StepStatus::Pending);
    let qa = s.step_json(&run, "qa").await;
    assert_eq!(qa["skip_condition"]["state"], "not_skipped", "{qa}");
    assert!(qa["skip_condition"]["reason"].is_string(), "{qa}");

    let (status, body) = s.ask_anyway(&run, "qa").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}
