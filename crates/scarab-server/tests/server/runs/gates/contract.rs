//! The Run page's approve and reject requests against the server (flow
//! audit, git-bug a58dadf).
//!
//! The requests the page sends live in one fixture both sides read: the UI
//! suite checks `approveGate` and `rejectGate` send exactly them
//! (`gate-requests.test.ts`), and this suite posts each of them, with the
//! content type the fixture names, to a gate of each kind a person decides,
//! with step-up enforced: an Environment approval gate of `prod`, whose
//! approver is amy, and a plain `manual` gate. A request in the fixture
//! this suite has no expectation for fails it.
//!
//! Hermetic, as the other step-up tests: in-memory stores and Db, a
//! `FakeForge` and a `FakeExecutor`, the real router, engine and step-up
//! ceremony with a software passkey.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{Clock, RunId, RunStatus, Scheduler, StepId, StepStatus};
use scarab_forge::RepoRef;
use scarab_identity::{Role, Scope};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProtectionRules,
};
use scarab_server::{dispatch_run, AdmissionPorts, DispatchKind};
use scarab_testkit::{FakeExecutor, FakeForge, InMemoryEnvironmentGovernance};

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

/// The gate kinds a person approves or rejects on the Run page.
#[derive(Clone, Copy, Debug)]
enum Gate {
    EnvironmentApproval,
    Manual,
}

impl Gate {
    fn pipeline(self) -> &'static str {
        match self {
            Gate::EnvironmentApproval => "deploy",
            Gate::Manual => "plain",
        }
    }
}

/// What the server does with one request on one gate.
enum Expect {
    /// 403 `step_up_required` (op `gate.approve`) and nothing recorded; with
    /// a window open, 202 and the gate released.
    StepUpThenReleased,
    /// 202 and the gate released, with no step-up asked.
    Released,
    /// 202 `{"rejected": true}`, with no step-up asked: the gate failed with
    /// the reason, and the Run page reads it back.
    Rejected,
}

struct World {
    h: Harness,
    governance: Arc<InMemoryEnvironmentGovernance>,
}

/// `prod` with amy as its approver; amy owns `acme` and has a passkey.
async fn world() -> (World, Sess, scarab_webauthn::soft::SoftPasskey) {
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
        )
        .await
        .unwrap();
    let wired = governance.clone();
    let h = harness_with(move |st| st.with_environment_governance(wired));
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    (World { h, governance }, s, soft)
}

/// A Run of `gate`'s pipeline, driven to its gate.
async fn at_gate(w: &World, gate: Gate) -> RunId {
    let forge = FakeForge::new()
        .with_file(".scarab/deploy.yaml", DEPLOY_YAML)
        .with_file(".scarab/plain.yaml", PLAIN_YAML)
        .with_commit(
            "refs/heads/main",
            "1234567890abcdef1234567890abcdef12345678",
        );
    let run = dispatch_run(
        &forge,
        w.h.db.as_ref(),
        w.h.clock.as_ref(),
        AdmissionPorts::governance(Some(w.governance.as_ref())),
        "amy".into(),
        RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        "refs/heads/main".into(),
        gate.pipeline().into(),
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

async fn gate_status(w: &World, run: &RunId) -> StepStatus {
    w.h.db
        .steps_of_run(run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step == StepId("approve".into()))
        .unwrap()
        .status
}

/// Every request in the fixture, on each gate kind.
///
/// Kills: the page sending a body the route does not read (a reject with no
/// reason, an approve the route refuses); an approval of an Environment
/// approval gate that skips the step-up; a step-up asked on a plain gate or
/// on a reject.
#[tokio::test]
async fn the_run_pages_gate_requests() {
    let contract: Value = serde_json::from_str(CONTRACT).expect("the fixture is JSON");
    for request in contract["requests"].as_array().unwrap() {
        let name = request["name"].as_str().unwrap();
        for gate in [Gate::EnvironmentApproval, Gate::Manual] {
            let expect = match (name, gate) {
                ("approve", Gate::EnvironmentApproval) => Expect::StepUpThenReleased,
                ("approve", Gate::Manual) => Expect::Released,
                ("reject", _) => Expect::Rejected,
                (other, _) => panic!("no expectation for the fixture's `{other}` request"),
            };
            // A fresh session each time, so no window is open from before.
            let (w, s, mut soft) = world().await;
            let run = at_gate(&w, gate).await;
            let uri = format!(
                "/v1/runs/{}/gates/approve/{}",
                run.0,
                request["action"].as_str().unwrap()
            );
            let what = format!("{name} on {gate:?}");

            // The Run page keys a gate's note to its open wait: the latest
            // Attempt, while its outcome is `running` (`openWait`).
            let (st, detail) =
                w.h.cookie("GET", &format!("/v1/runs/{}", run.0), None, &s)
                    .await;
            assert_eq!(st, StatusCode::OK, "{detail}");
            let waiting = detail["steps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["id"] == "approve")
                .unwrap();
            let attempts = waiting["attempt_list"].as_array().unwrap();
            assert_eq!(
                attempts.last().unwrap()["outcome"],
                "running",
                "{what}: {waiting}"
            );

            let (st, b) = w.h.send(page_request(&uri, request, &s)).await;
            match expect {
                Expect::StepUpThenReleased => {
                    assert_step_up(st, &b, "window");
                    assert_eq!(b["op"], "gate.approve", "{what}: {b}");
                    assert_eq!(gate_status(&w, &run).await, StepStatus::Pending, "{what}");
                    w.h.open_window(&s, &mut soft).await;
                    let (st, b) = w.h.send(page_request(&uri, request, &s)).await;
                    assert_eq!(st, StatusCode::ACCEPTED, "{what}: {b}");
                    assert_eq!(b["released"], true, "{what}: {b}");
                    assert_eq!(gate_status(&w, &run).await, StepStatus::Succeeded);
                }
                Expect::Released => {
                    assert_eq!(st, StatusCode::ACCEPTED, "{what}: {b}");
                    assert_eq!(b["released"], true, "{what}: {b}");
                    assert_eq!(gate_status(&w, &run).await, StepStatus::Succeeded);
                }
                Expect::Rejected => {
                    assert_eq!(st, StatusCode::ACCEPTED, "{what}: {b}");
                    assert_eq!(b, json!({ "rejected": true }), "{what}");
                    assert_eq!(gate_status(&w, &run).await, StepStatus::Failed);
                    // The Run page reads the verdict back with the reason sent.
                    let (st, detail) =
                        w.h.cookie("GET", &format!("/v1/runs/{}", run.0), None, &s)
                            .await;
                    assert_eq!(st, StatusCode::OK, "{detail}");
                    let gate_dto = detail["steps"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|s| s["id"] == "approve")
                        .unwrap();
                    assert_eq!(
                        gate_dto["gate_resolution"]["reason"], request["reason"],
                        "{what}: {gate_dto}"
                    );
                    assert_eq!(gate_dto["gate_resolution"]["by"], "amy", "{what}");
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
