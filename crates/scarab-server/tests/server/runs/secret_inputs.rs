//! A dispatch with a secret input (ADR 0108, ADR 0109), through the real router,
//! the scheduler and the launch decorator: the value reaches the Step that
//! names it and nothing else, and it is gone after its period. The Run store
//! is the in-memory one and the sealer is the production one.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_engine::ports::{ExecState, Executor, FailureClass, RetentionPeriods};
use scarab_engine::stores::*;
use scarab_engine::{
    Clock, Db, RearmKind, RearmRequest, RerunError, RunId, Scheduler, StepId, StepRun, StepSpec,
};
use scarab_identity::{Role, Scope};
use scarab_server::{LogService, SecretInjectingExecutor};
use scarab_testkit::{FakeExecutor, FakeForge, FakeSecrets, InMemoryObjectStore};

use super::uploads::registry;
use crate::step_up_harness::*;

const VALUE: &str = "tr0ub4dor-horse-battery-a1b2";
const ROTATE: &str = "on: { manual: {}, api: {} }\ninterface:\n  inputs:\n    - { name: pw, secret: true }\n    - { name: creds, secret: true, format: json }\n    - { name: pin, type: number, secret: true }\n    - { name: cert, type: file, secret: true }\nsteps:\n  - { id: rotate, image: busybox, secrets: [{ input: pw, name: new_pw }, { input: creds, env: true }, { input: pin }, { input: cert }] }\n  - { id: other, image: busybox }\n";
const CREDS: &str = "{\"user\": \"billing\", \"password\": \"hunter2\"}";
/// Bytes that are not text, and how a dispatch sends them.
const CERT: &[u8] = &[0xff, 0, 1, b'\n'];
const CERT_SENT: &str = "/wABCg==";
const DISPATCH: &str = "/v1/repos/acme/web/dispatch";

async fn world() -> (Harness, Sess) {
    let registry = registry().await;
    let forge = FakeForge::new()
        .with_file(".scarab/rotate.yaml", ROTATE)
        .with_commit(
            "refs/heads/main",
            "1234567890abcdef1234567890abcdef12345678",
        );
    let h = harness_with(move |st| {
        st.with_forge_connections(registry)
            .with_forge(Arc::new(forge))
            .with_sealer(real_sealer())
    });
    h.grant("wes", Scope::Org("acme".into()), Role::Member)
        .await;
    let s = h.browser_session(scoped("wes")).await;
    (h, s)
}

fn body(params: Value) -> Option<Value> {
    Some(json!({ "ref": "refs/heads/main", "pipeline": "rotate", "params": params }))
}

fn all() -> Value {
    json!({
        "pw": { "secret": VALUE },
        "creds": { "secret": CREDS },
        "pin": { "secret": "0042" },
        "cert": { "secret_base64": CERT_SENT },
    })
}

/// The Step `id` of `run`, and what the backend was launched with for it.
async fn launched(h: &Harness, exec: &FakeExecutor, run: &RunId, id: &str) -> (StepRun, StepSpec) {
    let steps = h.db.steps_of_run(run).await.unwrap();
    let step = steps.into_iter().find(|s| s.step.0 == id).expect(id);
    let spec = exec.launched_spec(&FakeExecutor::handle_for(&step));
    (step, spec.expect("the Step launched"))
}

/// Schedule `run` until it ends.
async fn tick_to_end(h: &Harness, exec: &dyn Executor, run: &RunId) {
    for _ in 0..10 {
        Scheduler::new(&*h.db as &dyn Db, &*h.clock as &dyn Clock, exec, "sched")
            .tick_all()
            .await
            .unwrap();
        if h.db.run_status(run).await.unwrap().unwrap().is_terminal() {
            return;
        }
    }
    panic!("the Run did not end");
}

/// The whole life of the values: the dispatch, the Run people read, the
/// launch, and the refused Rerun once they are deleted.
/// Kills: a value in the pinned parameters, the events, the Run or the plan
/// spec; a Step that names no secret input getting one; a value left after
/// its period; a Rerun that runs the Step without it.
#[tokio::test]
async fn a_secret_input_reaches_its_step_and_nothing_else() {
    let (h, s) = world().await;
    let (st, b) = h.cookie("POST", DISPATCH, body(all()), &s).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let run = RunId(b["id"].as_str().unwrap().to_string());

    let inner = Arc::new(FakeExecutor::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        h.db.clone(),
    ));
    let exec = SecretInjectingExecutor::new(
        inner.clone(),
        h.db.clone() as Arc<dyn Db>,
        Arc::new(FakeSecrets::new()),
        logs,
    )
    .with_sealer(real_sealer());
    for _ in 0..2 {
        inner.script_outcome(ExecState::Failed {
            exit_code: Some(1),
            class: FailureClass::Step,
            cause: None,
        });
    }
    tick_to_end(&h, &exec, &run).await;
    let (rotate, spec) = launched(&h, &inner, &run, "rotate").await;
    assert_eq!(
        spec.resolved_secrets.0,
        vec![
            ("new_pw".to_string(), VALUE.as_bytes().to_vec()),
            ("creds".to_string(), CREDS.as_bytes().to_vec()),
            ("pin".to_string(), b"0042".to_vec()),
            ("cert".to_string(), CERT.to_vec()),
        ]
    );
    let env: Vec<_> = spec.secrets.iter().map(|r| (&*r.name, r.env)).collect();
    assert_eq!(
        env,
        vec![
            ("new_pw", false),
            ("creds", true),
            ("pin", false),
            ("cert", false)
        ]
    );
    let (_, other) = launched(&h, &inner, &run, "other").await;
    assert!(other.resolved_secrets.0.is_empty());

    // What people and the event log have in place of the values.
    let (st, detail) = h
        .cookie("GET", &format!("/v1/runs/{}", run.0), None, &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{detail}");
    assert_eq!(
        detail["secret_params"],
        json!([
            { "name": "cert", "shown": "a file of 4 bytes", "expired": false },
            { "name": "creds", "shown": "42 characters", "expired": false },
            { "name": "pin", "shown": "4 characters", "expired": false },
            { "name": "pw", "shown": "28 characters, ends in a1b2", "expired": false },
        ])
    );
    let kept = format!(
        "{detail} {:?} {:?} {:?}",
        h.db.run_params(&run).await.unwrap(),
        h.db.events(&run).await.unwrap(),
        h.db.step_spec(&run, &rotate.step).await.unwrap(),
    );
    for secret in [VALUE, "hunter2", "0042", CERT_SENT] {
        assert!(!kept.contains(secret), "{secret} is in {kept}");
    }

    // An app may not run the Step again, with the value still there; the
    // Step with no secret input it may.
    for (step, refused) in [("rotate", true), ("other", false)] {
        let step = StepId(step.into());
        let asked = RearmRequest {
            run: &run,
            step: &step,
            kind: RearmKind::Retry,
            unchanged_since: None,
            by: Some("wes"),
            via: None,
            by_app: true,
        };
        let got = scarab_engine::rearm(&*h.db, &*h.clock, None, asked).await;
        match got {
            Err(RerunError::SecretInputByApp { .. }) => assert!(refused, "{step:?}"),
            got => assert!(!refused && got.is_ok(), "{step:?}: {got:?}"),
        }
    }
    inner.script_outcome(ExecState::Succeeded);
    tick_to_end(&h, &exec, &run).await;

    // Kept for its period, then deleted: the Step cannot run again.
    let clock: Arc<dyn Clock> = h.clock.clone();
    let sweep = |ms: i64| {
        let (db, clock) = (h.db.clone(), clock.clone());
        async move {
            let periods = RetentionPeriods::flat(ms);
            scarab_server::retention::sweep_secret_inputs(&*db, &clock, "me", &periods)
                .await
                .unwrap()
        }
    };
    assert_eq!(sweep(1_000).await, 0);
    h.clock.advance(1_000);
    assert_eq!(sweep(1_000).await, 4);
    let step = format!("/v1/runs/{}/steps/rotate", run.0);
    for (method, action) in [("POST", "rerun"), ("POST", "retry"), ("GET", "rerun-plan")] {
        let (st, b) = h
            .cookie(method, &format!("{step}/{action}"), None, &s)
            .await;
        assert_eq!(st, StatusCode::CONFLICT, "{action}: {b}");
        assert_eq!(b["code"], "secret_expired", "{action}");
    }
}

/// Every refusal comes before a Run exists, and none quotes a value.
/// An app's dispatch is in `plugin/api.rs`.
/// Kills: a value accepted as plain text, or left out; a JSON error with a
/// piece of the text in it; a refusal that leaves a Run.
#[tokio::test]
async fn a_refused_secret_input_starts_no_run() {
    let (h, s) = world().await;
    let with = |name: &str, v: Value| {
        let mut params = all();
        params[name] = v;
        body(params)
    };
    let mut no_pw = all();
    no_pw.as_object_mut().unwrap().remove("pw");
    let cases = [
        (body(no_pw), "`pw`"),
        (with("pw", json!(VALUE)), "`pw`"),
        (with("pw", json!({ "secret": "" })), "`pw`"),
        (with("pin", json!({ "secret": VALUE })), "`pin`"),
        (with("cert", json!({ "upload": "u1" })), "`cert`"),
        (
            with("creds", json!({ "secret": "{\"password\": hunter2}" })),
            "is not valid JSON (line 1",
        ),
    ];
    for (sent, want) in cases {
        let (st, b) = h.cookie("POST", DISPATCH, sent, &s).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
        let text = b.to_string();
        assert!(text.contains(want), "{text}");
        assert!(!text.contains(VALUE) && !text.contains("hunter2"), "{text}");
    }
    assert!(h.db.list_runs(100).await.unwrap().is_empty());
}
