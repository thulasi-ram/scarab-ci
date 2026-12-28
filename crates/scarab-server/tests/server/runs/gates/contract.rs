//! The Run page's approve and reject requests against the server (flow
//! audit, git-bug a58dadf; flow audit 0.14.0 L10 and L20).
//!
//! The requests the page sends live in one fixture both sides read: the UI
//! suite checks `approveGate` and `rejectGate` send exactly them
//! (`gate-requests.test.ts`), and this suite posts each of them, with the
//! content type the fixture names, to the gate's step key as the page does,
//! naming the gate's open wait: to every kind of gate a person decides on
//! the Run page, with step-up enforced (an Environment approval gate of
//! `prod`, whose approver is amy; a plain `manual` gate; the gate Fork Run
//! approval adds; a gate after a failure its author allowed), and as bob,
//! who may write but is not one of prod's approvers. A request in the
//! fixture this suite has no expectation for fails it.
//!
//! Hermetic, as the other step-up tests: in-memory stores and Db, a
//! `FakeForge` and a `FakeExecutor`, the real router, engine and step-up
//! ceremony with a software passkey.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_engine::ports::{ExecState, FailureClass};
use scarab_engine::stores::*;
use scarab_engine::{Clock, RunId, RunStatus, Scheduler, StepId, StepStatus};
use scarab_forge::{PullRequestOrigin, RepoRef};
use scarab_identity::{ForkRunApproval, ForkRunApprovalStore, Role, Scope};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProtectionRules,
};
use scarab_server::{dispatch_run, AdmissionPorts, DispatchKind};
use scarab_testkit::{
    FakeExecutor, FakeForge, InMemoryEnvironmentGovernance, InMemoryForkRunApproval,
};

use crate::step_up_harness::*;

/// The Run page's requests.
const CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../ui/scarab-web-ui/src/fixtures/gate-requests.json"
));

/// A deploy into `prod` behind a gate its `ship` makes an Environment
/// approval gate.
const DEPLOY_YAML: &str = r#"
on:
  manual: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#;

/// A plain `manual` gate, in a Run no Environment governs.
const PLAIN_YAML: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

/// A plain `manual` gate after a step whose exit 1 its author allowed.
const ALLOWED_YAML: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["false"], allow_failure: { exit_codes: [1] } }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], needs: [approve] }
"#;

/// Fork code: Fork Run approval adds its gate in front of `build`.
const FORK_YAML: &str = r#"
on:
  manual: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
"#;

/// A pull request from another repository.
const PR_REF: &str = "refs/pull/7/head";
const FORK_SHA: &str = "2222222222222222222222222222222222222222";

/// The gate kinds a person approves or rejects on the Run page.
#[derive(Clone, Copy, Debug)]
enum Gate {
    EnvironmentApproval,
    Manual,
    ForkRunApproval,
    AfterAllowedFailure,
}

impl Gate {
    fn pipeline(self) -> &'static str {
        match self {
            Gate::EnvironmentApproval => "deploy",
            Gate::Manual => "plain",
            Gate::ForkRunApproval => "fork",
            Gate::AfterAllowedFailure => "allowed",
        }
    }

    fn step(self) -> &'static str {
        match self {
            Gate::ForkRunApproval => "fork-run-approval",
            _ => "approve",
        }
    }

    fn git_ref(self) -> &'static str {
        match self {
            Gate::ForkRunApproval => PR_REF,
            _ => "refs/heads/main",
        }
    }
}

/// Who sends the request.
#[derive(Clone, Copy, Debug)]
enum Caller {
    /// amy: owner of `acme`, prod's approver, with a passkey.
    Amy,
    /// bob: a member of `acme/web` who is not one of prod's approvers.
    Bob,
}

/// What the server does with one request on one gate.
enum Expect {
    /// 403 `step_up_required` (op `gate.approve`) and nothing recorded; with
    /// a window open, 202 and the gate released.
    StepUpThenReleased,
    /// 202 and the gate released, with no step-up asked.
    Released,
    /// 403 `not_an_approver`, nothing recorded, no step-up asked.
    NotAnApprover,
    /// 202 `{"rejected": true}`, with no step-up asked: the gate failed with
    /// the reason, and the Run page reads it back.
    Rejected,
}

struct World {
    h: Harness,
    governance: Arc<InMemoryEnvironmentGovernance>,
    fork: Arc<InMemoryForkRunApproval>,
}

/// `prod` with amy as its approver; amy owns `acme` and has a passkey; bob
/// is a member of `acme/web`; every Run of fork code gets Fork Run
/// approval's gate.
async fn world() -> (World, Sess, Sess, scarab_webauthn::soft::SoftPasskey) {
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
                rules: &EnvironmentProtectionRules {
                    approvers: vec!["amy".into()],
                    ..Default::default()
                },
                expected: None,
            },
            "seed",
            0,
            None,
        )
        .await
        .unwrap();
    let fork = Arc::new(InMemoryForkRunApproval::new());
    fork.put_fork_run_approval(
        "acme",
        ForkRunApproval::default(),
        ForkRunApproval::All,
        "seed",
        0,
        None,
    )
    .await
    .unwrap();
    let (wired, wired_fork) = (governance.clone(), fork.clone());
    let h = harness_with(move |st| {
        st.with_environment_governance(wired)
            .with_fork_run_approval(wired_fork)
    });
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    h.grant(
        "bob",
        Scope::Project {
            org: "acme".into(),
            name: "web".into(),
        },
        Role::Member,
    )
    .await;
    let amy = h.browser_session(owner("amy")).await;
    let bob = h.browser_session(scoped("bob")).await;
    let mut soft = passkey();
    h.enroll(&amy, &mut soft, "Laptop").await;
    (
        World {
            h,
            governance,
            fork,
        },
        amy,
        bob,
        soft,
    )
}

/// A Run of `gate`'s pipeline, driven to its gate.
async fn at_gate(w: &World, gate: Gate) -> RunId {
    let forge = FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/plain.yaml", PLAIN_YAML)
        .with_file(".scarab/allowed.yaml", ALLOWED_YAML)
        .with_file(".scarab/fork.yaml", FORK_YAML)
        .with_commit(
            "refs/heads/main",
            "1234567890abcdef1234567890abcdef12345678",
        )
        .with_commit(PR_REF, FORK_SHA);
    forge.set_pr_origin(
        7,
        PullRequestOrigin {
            head_sha: FORK_SHA.into(),
            head_branch: "patch-1".into(),
            same_repository: false,
        },
    );
    let mut ports = AdmissionPorts::governance(Some(w.governance.as_ref()));
    ports.fork_run_approval = Some(w.fork.as_ref());
    let run = dispatch_run(
        &forge,
        w.h.db.as_ref(),
        w.h.clock.as_ref(),
        ports,
        "amy".into(),
        RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        gate.git_ref().into(),
        gate.pipeline().into(),
        std::collections::BTreeMap::new(),
        DispatchKind::Manual,
        None,
    )
    .await
    .expect("admitted");
    let exec = FakeExecutor::new();
    if matches!(gate, Gate::AfterAllowedFailure) {
        exec.script_outcome(ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        });
    }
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
        Some(RunStatus::Suspended),
        "{gate:?}: the Run waits at its gate"
    );
    run
}

/// `request` as the Run page sends it to `uri`: its body, and the content
/// type the fixture names (none for a POST with no body).
fn page_request(uri: &str, request: &Value, s: &Sess) -> axum::http::Request<axum::body::Body> {
    let body = Some(request["body"].clone()).filter(|b| !b.is_null());
    let mut req = cookie_req("POST", uri, body, s);
    req.headers_mut().remove("content-type");
    if let Some(t) = request["content_type"].as_str() {
        req.headers_mut().insert(
            "content-type",
            axum::http::HeaderValue::from_str(t).unwrap(),
        );
    }
    req
}

async fn gate_status(w: &World, run: &RunId, gate: Gate) -> StepStatus {
    w.h.db
        .steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step == StepId(gate.step().into()))
        .unwrap()
        .status
}

async fn approvals(w: &World, run: &RunId, gate: Gate) -> Vec<String> {
    scarab_engine::gate_approvers(
        &w.h.db.events(run).await.unwrap(),
        &StepId(gate.step().into()),
    )
}

/// Every request in the fixture, on each gate kind and caller.
///
/// Kills: the page sending a body the route does not read (a reject with no
/// reason, an approve with no wait), a wait the page names that is not the
/// one the server opened, or the authored step id where the page sends the
/// key; an approval of an Environment approval gate that skips the step-up;
/// a step-up asked on a plain gate, a Fork Run approval gate or a reject; a
/// gate after an allowed failure the page can act on and the server
/// refuses; an approval from someone who is not an approver that is asked
/// for a passkey or recorded.
#[tokio::test]
async fn the_run_pages_gate_requests() {
    let contract: Value = serde_json::from_str(CONTRACT).expect("the fixture is JSON");
    let first_wait = contract["wait"]
        .as_str()
        .expect("the fixture names the wait");
    for request in contract["requests"].as_array().unwrap() {
        let name = request["name"].as_str().unwrap();
        for (gate, caller) in [
            (Gate::EnvironmentApproval, Caller::Amy),
            (Gate::Manual, Caller::Amy),
            (Gate::ForkRunApproval, Caller::Amy),
            (Gate::AfterAllowedFailure, Caller::Amy),
            (Gate::EnvironmentApproval, Caller::Bob),
        ] {
            let expect = match (name, gate, caller) {
                ("approve", Gate::EnvironmentApproval, Caller::Amy) => Expect::StepUpThenReleased,
                ("approve", Gate::EnvironmentApproval, Caller::Bob) => Expect::NotAnApprover,
                ("approve", _, Caller::Amy) => Expect::Released,
                ("reject", _, _) => Expect::Rejected,
                (other, ..) => panic!("no expectation for the fixture's `{other}` request"),
            };
            // A fresh world each time, so no window is open from before.
            let (w, amy, bob, mut soft) = world().await;
            let (s, who) = match caller {
                Caller::Amy => (&amy, "amy"),
                Caller::Bob => (&bob, "bob"),
            };
            let run = at_gate(&w, gate).await;
            let what = format!("{name} on {gate:?} by {who}");

            // The page names the gate by its key, and its open wait as the
            // latest Attempt while its outcome is `running` (`openWait`).
            let (st, detail) =
                w.h.cookie("GET", &format!("/v1/runs/{}", run.0), None, s)
                    .await;
            assert_eq!(st, StatusCode::OK, "{detail}");
            let waiting = detail["steps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"] == gate.step())
                .unwrap()
                .clone();
            let attempts = waiting["attempt_list"].as_array().unwrap();
            let open = attempts.last().unwrap();
            assert_eq!(open["outcome"], "running", "{what}: {waiting}");
            assert_eq!(open["id"], first_wait, "{what}: {waiting}");
            let key = waiting["key"].as_str().expect("the gate has a key");
            let uri = format!(
                "/v1/runs/{}/gates/{key}/{}",
                run.0,
                request["action"].as_str().unwrap()
            );

            let (st, b) = w.h.send(page_request(&uri, request, s)).await;
            match expect {
                Expect::StepUpThenReleased => {
                    assert_step_up(st, &b, "window");
                    assert_eq!(b["op"], "gate.approve", "{what}: {b}");
                    assert_eq!(
                        gate_status(&w, &run, gate).await,
                        StepStatus::Pending,
                        "{what}"
                    );
                    w.h.open_window(s, &mut soft).await;
                    let (st, b) = w.h.send(page_request(&uri, request, s)).await;
                    assert_eq!(st, StatusCode::ACCEPTED, "{what}: {b}");
                    assert_eq!(b["released"], true, "{what}: {b}");
                    assert_eq!(gate_status(&w, &run, gate).await, StepStatus::Succeeded);
                }
                Expect::Released => {
                    assert_eq!(st, StatusCode::ACCEPTED, "{what}: {b}");
                    assert_eq!(b["released"], true, "{what}: {b}");
                    assert_eq!(gate_status(&w, &run, gate).await, StepStatus::Succeeded);
                }
                Expect::NotAnApprover => {
                    assert_eq!(st, StatusCode::FORBIDDEN, "{what}: {b}");
                    assert_eq!(b["code"], "not_an_approver", "{what}: {b}");
                    assert_eq!(
                        gate_status(&w, &run, gate).await,
                        StepStatus::Pending,
                        "{what}"
                    );
                    assert!(approvals(&w, &run, gate).await.is_empty(), "{what}");
                }
                Expect::Rejected => {
                    assert_eq!(st, StatusCode::ACCEPTED, "{what}: {b}");
                    assert_eq!(b, json!({ "rejected": true }), "{what}");
                    assert_eq!(gate_status(&w, &run, gate).await, StepStatus::Failed);
                    // The Run page reads the verdict back with the reason sent.
                    let (st, detail) =
                        w.h.cookie("GET", &format!("/v1/runs/{}", run.0), None, s)
                            .await;
                    assert_eq!(st, StatusCode::OK, "{detail}");
                    let gate_dto = detail["steps"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|s| s["id"] == gate.step())
                        .unwrap();
                    assert_eq!(
                        gate_dto["gate_resolution"]["reason"], request["reason"],
                        "{what}: {gate_dto}"
                    );
                    assert_eq!(gate_dto["gate_resolution"]["by"], who, "{what}");
                }
            }
            if !matches!(expect, Expect::StepUpThenReleased) {
                assert!(
                    w.h.events_of("step_up.refused").is_empty(),
                    "{what}: no step-up is asked"
                );
            }
        }
    }
}
