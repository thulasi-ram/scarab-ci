//! The two reads behind the dashboard's gate lists (git-bug ffedf7e), the
//! same in both stores: `open_gate_waits` (pending gate steps with an open
//! wait in a Run still going, newest first) and `gate_failures_since` (failed gate verdicts in a
//! window, newest first, with who failed each, its DelegationTrail and
//! whether it expired), each with the Run's label, tenanted Runs only.

use super::*;
use scarab_engine::{DelegationTrail, EventKind, EventPayload, EVENT_VERSION};

/// A tenanted Run of `org/project` with every label fact stamped.
async fn labelled_run(db: &dyn Db, run: &RunId, org: &str, project: &str) {
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    db.set_run_tenant(run, org, project).await.unwrap();
    db.allocate_run_number(run, org, project).await.unwrap();
    db.set_run_pipeline(run, "deploy").await.unwrap();
    db.set_run_trigger_title(run, "ship 1.2").await.unwrap();
    db.set_run_origin(
        run,
        "manual",
        Some("carol"),
        Some("refs/heads/main"),
        None,
        None,
        None,
        None,
    )
    .await
    .unwrap();
}

/// A gate step of `kind` on `run`, its wait open since `started` when
/// `started` is given.
async fn gate(db: &dyn Db, run: &RunId, step: &str, kind: &str, started: Option<i64>) {
    let step = StepId(step.into());
    db.create_step_run(run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.set_step_gate(run, &step, kind, None).await.unwrap();
    if let Some(at) = started {
        db.record_attempt(run, &step, &attempt("a1", at))
            .await
            .unwrap();
    }
}

async fn verdict(
    db: &dyn Db,
    run: &RunId,
    step: &str,
    passed: bool,
    by: Option<&str>,
    via: Option<DelegationTrail>,
    at: i64,
) {
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::GateResolved {
            step: StepId(step.into()),
            attempt: AttemptId("a1".into()),
            passed,
            reason: Some(format!("verdict at {at}")),
            deployment: None,
            by: by.map(str::to_string),
            via,
        },
        at: Timestamp(at),
    })
    .await
    .unwrap();
}

async fn gate_lists_read_waits_and_failures_of_tenanted_runs(db: &dyn Db) {
    let web = RunId("r-web".into());
    let other = RunId("r-globex".into());
    let loose = RunId("r-untenanted".into());
    labelled_run(db, &web, "acme", "web").await;
    db.set_run_deploy_context(
        &web,
        &scarab_engine::DeployContext {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
            git_ref: "refs/heads/main".into(),
            locked_out: false,
        },
    )
    .await
    .unwrap();
    labelled_run(db, &other, "globex", "app").await;
    db.create_run(&loose, 1, 1, Timestamp(0)).await.unwrap();

    gate(db, &web, "approve", "manual", Some(20)).await;
    gate(db, &web, "soak", "timer", Some(30)).await;
    // Not reached yet: no wait open.
    gate(db, &web, "later", "manual", None).await;
    // A step that is no gate, its Attempt running.
    let build = StepId("build".into());
    db.create_step_run(&web, &build, None, &[], Timestamp(0))
        .await
        .unwrap();
    db.record_attempt(&web, &build, &attempt("a1", 50))
        .await
        .unwrap();
    gate(db, &other, "approve", "manual", Some(10)).await;
    gate(db, &loose, "approve", "manual", Some(40)).await;
    // A Run that ended with its gate's wait still open waits on nobody.
    let ended = RunId("r-ended".into());
    labelled_run(db, &ended, "acme", "web").await;
    gate(db, &ended, "approve", "manual", Some(25)).await;
    for run in [&web, &other, &loose, &ended] {
        db.record_transition(run, RunStatus::Pending, RunStatus::Running)
            .await
            .unwrap();
    }
    db.record_transition(&ended, RunStatus::Running, RunStatus::Failed)
        .await
        .unwrap();

    let waits = db.open_gate_waits(None, 10).await.unwrap();
    let got: Vec<(&str, &str, &str, i64)> = waits
        .iter()
        .map(|w| {
            (
                w.run.0.as_str(),
                w.step.0.as_str(),
                w.gate_kind.as_str(),
                w.started_at.0,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("r-web", "soak", "timer", 30),
            ("r-web", "approve", "manual", 20),
            ("r-globex", "approve", "manual", 10),
        ]
    );
    let approve = &waits[1];
    assert_eq!(approve.attempt, AttemptId("a1".into()));
    let key = db
        .step_key(&web, &StepId("approve".into()))
        .await
        .unwrap()
        .expect("a key");
    assert_eq!(approve.key, key);
    assert_eq!(approve.label.org, "acme");
    assert_eq!(approve.label.project, "web");
    assert_eq!(approve.label.run_number, Some(1));
    assert_eq!(approve.label.pipeline.as_deref(), Some("deploy"));
    assert_eq!(approve.label.title.as_deref(), Some("ship 1.2"));
    assert_eq!(approve.label.actor.as_deref(), Some("carol"));
    assert_eq!(approve.label.environment.as_deref(), Some("prod"));
    assert_eq!(waits[2].label.environment, None);

    let acme = db.open_gate_waits(Some("acme"), 10).await.unwrap();
    assert!(acme.iter().all(|w| w.run == web), "{acme:?}");
    assert_eq!(acme.len(), 2);
    assert_eq!(db.open_gate_waits(None, 1).await.unwrap().len(), 1);

    // Verdicts: a rejection through a token at 100, an expiry at 50, a
    // release at 200, a rejection before the window at 5, and one in an
    // untenanted Run.
    let trail = DelegationTrail {
        token_id: "tok-1".into(),
        token_kind: "oauth".into(),
        oauth_client: Some("claude.ai".into()),
        plugin_installation: Some("inst-1".into()),
    };
    verdict(
        db,
        &web,
        "approve",
        false,
        Some("bob"),
        Some(trail.clone()),
        100,
    )
    .await;
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: other.clone(),
        kind: EventPayload::GateExpired {
            step: StepId("approve".into()),
        },
        at: Timestamp(50),
    })
    .await
    .unwrap();
    verdict(db, &other, "approve", false, None, None, 50).await;
    verdict(db, &web, "soak", true, None, None, 200).await;
    verdict(db, &web, "later", false, Some("bob"), None, 5).await;
    verdict(db, &loose, "approve", false, Some("bob"), None, 60).await;

    let failures = db
        .gate_failures_since(None, Timestamp(40), 10)
        .await
        .unwrap();
    let got: Vec<(&str, &str, i64, Option<&str>, bool)> = failures
        .iter()
        .map(|f| {
            (
                f.run.0.as_str(),
                f.step.0.as_str(),
                f.at.0,
                f.by.as_deref(),
                f.expired,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("r-web", "approve", 100, Some("bob"), false),
            ("r-globex", "approve", 50, None, true),
        ]
    );
    let rejected = &failures[0];
    assert_eq!(rejected.via.as_ref(), Some(&trail));
    assert_eq!(rejected.reason.as_deref(), Some("verdict at 100"));
    assert_eq!(rejected.attempt, AttemptId("a1".into()));
    assert_eq!(rejected.key.as_deref(), Some(key.as_str()));
    assert_eq!(rejected.gate_kind.as_deref(), Some("manual"));
    assert_eq!(rejected.label.title.as_deref(), Some("ship 1.2"));

    let acme = db
        .gate_failures_since(Some("acme"), Timestamp(0), 10)
        .await
        .unwrap();
    let got: Vec<i64> = acme.iter().map(|f| f.at.0).collect();
    assert_eq!(got, vec![100, 5]);
    assert_eq!(
        db.gate_failures_since(None, Timestamp(0), 1)
            .await
            .unwrap()
            .len(),
        1
    );
}

contract_test!(
    gate_lists,
    gate_lists_read_waits_and_failures_of_tenanted_runs
);
