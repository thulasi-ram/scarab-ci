//! The two reads behind the dashboard's gate lists (git-bug ffedf7e), the
//! same in both stores: `open_gate_waits` (pending gate steps with an open
//! wait in a Run still going, newest first) and `gate_failures_since` (failed gate verdicts in a
//! window, newest first, with who failed each, its DelegationTrail and
//! whether it expired), each with the Run's label, tenanted Runs only.

use super::*;
use scarab_engine::{DelegationTrail, EventKind, EventPayload, TenantScope, EVENT_VERSION};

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
            condition: None,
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
            environment_id: None,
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

    let every = TenantScope::every();
    let waits = db.open_gate_waits(&every, None, 10).await.unwrap();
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
    // The timer gate's wait, the newest, is not read: only `manual` gates'.
    assert_eq!(
        got,
        vec![
            ("r-web", "approve", "manual", 20),
            ("r-globex", "approve", "manual", 10),
        ]
    );
    let approve = &waits[0];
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
    assert_eq!(waits[1].label.environment, None);

    // Only the tenants asked for are read, so another's newer wait never
    // takes the place of theirs under a limit.
    let runs = |waits: Vec<scarab_engine::GateWait>| -> Vec<String> {
        waits.into_iter().map(|w| w.run.0).collect()
    };
    let globex = TenantScope::project("globex", "app");
    assert_eq!(
        runs(db.open_gate_waits(&globex, None, 1).await.unwrap()),
        vec!["r-globex"]
    );
    let acme = TenantScope::org("acme");
    assert_eq!(
        runs(db.open_gate_waits(&acme, None, 10).await.unwrap()),
        vec!["r-web"]
    );
    let mut both = TenantScope::org("acme");
    both.add_project("globex", "app");
    assert_eq!(
        runs(db.open_gate_waits(&both, None, 10).await.unwrap()),
        vec!["r-web", "r-globex"]
    );
    // A Project is one Project under any spelling of its name, as a role
    // on it is (pre-release review 0.14.0 A2, B-5): a binding or token kept
    // as `WEB` lists `web`'s waits, also cut to a token's scope. The org is
    // compared as written.
    let spelled = TenantScope::project("acme", "WEB");
    let token_cut = TenantScope::project("acme", "web").intersect(&spelled);
    for scope in [&spelled, &token_cut] {
        assert_eq!(
            runs(db.open_gate_waits(scope, None, 10).await.unwrap()),
            vec!["r-web"],
            "{scope:?}"
        );
        assert_eq!(
            db.gate_failures_since(scope, Timestamp(0), 10)
                .await
                .unwrap()
                .len(),
            0,
            "no verdict is recorded yet"
        );
    }
    assert!(db
        .open_gate_waits(&TenantScope::project("ACME", "web"), None, 10)
        .await
        .unwrap()
        .is_empty());
    let elsewhere = TenantScope::project("acme", "api");
    assert!(db
        .open_gate_waits(&elsewhere, None, 10)
        .await
        .unwrap()
        .is_empty());
    assert!(db
        .open_gate_waits(&TenantScope::none(), None, 10)
        .await
        .unwrap()
        .is_empty());
    // Paged by the cursor: the next wait after the newest.
    let first = db.open_gate_waits(&every, None, 1).await.unwrap();
    assert_eq!(runs(first.clone()), vec!["r-web"]);
    let cursor = first[0].cursor();
    assert_eq!(
        runs(db.open_gate_waits(&every, Some(&cursor), 10).await.unwrap()),
        vec!["r-globex"]
    );

    // Verdicts: a rejection through a token at 100, an expiry at 50, a
    // release at 200, a rejection before the window at 5, and one in an
    // untenanted Run.
    let trail = DelegationTrail {
        token_id: "tok-1".into(),
        token_name: None,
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
        .gate_failures_since(&every, Timestamp(40), 10)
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

    let in_acme = db
        .gate_failures_since(&acme, Timestamp(0), 10)
        .await
        .unwrap();
    let got: Vec<i64> = in_acme.iter().map(|f| f.at.0).collect();
    assert_eq!(got, vec![100, 5]);
    // Under a limit of one, acme's newer verdicts do not take globex's
    // place when only globex is asked for.
    let in_globex = db
        .gate_failures_since(&globex, Timestamp(0), 1)
        .await
        .unwrap();
    let got: Vec<&str> = in_globex.iter().map(|f| f.run.0.as_str()).collect();
    assert_eq!(got, vec!["r-globex"]);
    assert!(db
        .gate_failures_since(&elsewhere, Timestamp(0), 10)
        .await
        .unwrap()
        .is_empty());
    let got: Vec<i64> = db
        .gate_failures_since(&spelled, Timestamp(0), 10)
        .await
        .unwrap()
        .iter()
        .map(|f| f.at.0)
        .collect();
    assert_eq!(got, vec![100, 5]);
    assert_eq!(
        db.gate_failures_since(&every, Timestamp(0), 1)
            .await
            .unwrap()
            .len(),
        1
    );
}

/// Waits opened in the same millisecond page one by one by the cursor, in
/// run id then step id order, none read twice and none skipped.
async fn open_gate_waits_page_through_waits_opened_together(db: &dyn Db) {
    let a = RunId("r-a".into());
    let b = RunId("r-b".into());
    for run in [&a, &b] {
        labelled_run(db, run, "acme", "web").await;
    }
    gate(db, &a, "g1", "manual", Some(7)).await;
    gate(db, &a, "g2", "manual", Some(7)).await;
    gate(db, &b, "approve", "manual", Some(7)).await;
    for run in [&a, &b] {
        db.record_transition(run, RunStatus::Pending, RunStatus::Running)
            .await
            .unwrap();
    }
    let every = TenantScope::every();
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let batch = db.open_gate_waits(&every, after.as_ref(), 1).await.unwrap();
        let Some(w) = batch.first() else { break };
        seen.push(format!("{}/{}", w.run.0, w.step.0));
        after = Some(w.cursor());
        assert!(seen.len() <= 3, "{seen:?}");
    }
    assert_eq!(seen, vec!["r-a/g1", "r-a/g2", "r-b/approve"]);
}

/// `gate_wait_approvers` answers as `gate_approvers` over the whole
/// journal: the approvals of the gate's current wait only, each person once,
/// in order; an approval of another step, or one given before a re-arm (a
/// superseded Attempt, a Rerun naming the gate, the gate back to
/// `Pending`), does not count.
async fn gate_wait_approvers_reads_the_current_wait_s_approvals(db: &dyn Db) {
    let run = RunId("r-approvals".into());
    labelled_run(db, &run, "acme", "web").await;
    let step = StepId("approve".into());
    let approved = |by: &str, step: &StepId| EventPayload::GateApproved {
        step: step.clone(),
        by: by.into(),
        via: None,
    };
    let other = StepId("other".into());
    let events = [
        approved("amy", &step),
        EventPayload::AttemptSuperseded {
            step: step.clone(),
            attempt: AttemptId("a1".into()),
            by: None,
            via: None,
        },
        approved("bob", &step),
        EventPayload::RunRerunRequested {
            target: StepId("build".into()),
            invalidated: vec![StepId("build".into()), step.clone()],
            by: Some("carol".into()),
            widened: vec![],
            via: None,
        },
        approved("dan", &step),
        approved("zed", &other),
        approved("dan", &step),
        approved("eve", &step),
    ];
    for (i, kind) in events.into_iter().enumerate() {
        db.append_event(&EventKind {
            version: EVENT_VERSION,
            run: run.clone(),
            kind,
            at: Timestamp(i as i64),
        })
        .await
        .unwrap();
    }
    let whole = scarab_engine::gate_approvers(&db.events(&run).await.unwrap(), &step);
    assert_eq!(whole, vec!["dan", "eve"]);
    assert_eq!(db.gate_wait_approvers(&run, &step).await.unwrap(), whole);
    assert_eq!(
        db.gate_wait_approvers(&run, &other).await.unwrap(),
        vec!["zed"]
    );

    // The gate back to `Pending` re-arms it too.
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::StepTransitioned {
            step: step.clone(),
            from: StepStatus::Failed,
            to: StepStatus::Pending,
        },
        at: Timestamp(20),
    })
    .await
    .unwrap();
    assert!(db
        .gate_wait_approvers(&run, &step)
        .await
        .unwrap()
        .is_empty());
}

/// ADR 0097 §3 (s5): a plugin gate's chosen connections, written with its
/// releaser, read back by `gate_connections` and by the pending-gates list,
/// the same in both stores; a gate stored with none reads `None` (a reader
/// fills `default`), never an empty choice.
async fn gate_connections_round_trip(db: &dyn Db) {
    let run = RunId("r-plugin".into());
    labelled_run(db, &run, "acme", "web").await;
    let leader = db
        .lease(scarab_engine::ports::SCHEDULER_LEASE, "sched", 60_000)
        .await
        .unwrap()
        .held_by(scarab_engine::ports::SCHEDULER_LEASE, "sched")
        .expect("the scheduler's lease");
    let chosen = std::collections::BTreeMap::from([
        ("argocd".to_string(), "qa".to_string()),
        ("grafana".to_string(), "default".to_string()),
    ]);
    for (step, connections) in [("live", Some(&chosen)), ("old", None)] {
        gate(db, &run, step, "plugin", Some(10)).await;
        let step = StepId(step.into());
        db.set_gate_releaser(&run, &step, "plugin:argo", connections)
            .await
            .unwrap();
        assert!(db
            .set_gate_wait_inputs(
                &leader,
                &run,
                &step,
                &AttemptId("a1".into()),
                &serde_json::json!({ "app": "web" }),
            )
            .await
            .unwrap());
        assert_eq!(
            db.gate_connections(&run, &step).await.unwrap().as_ref(),
            connections
        );
    }
    let waits = db
        .pending_plugin_gates("acme", "plugin:argo", None, 10)
        .await
        .unwrap();
    let listed: Vec<_> = waits
        .iter()
        .map(|w| (w.step.0.as_str(), w.connections.as_ref()))
        .collect();
    assert_eq!(listed, [("live", Some(&chosen)), ("old", None)]);
    // Each wait names its Run's project, for a link to the Run.
    assert!(
        waits.iter().all(|w| w.project.as_deref() == Some("web")),
        "{waits:?}"
    );
    assert_eq!(
        db.gate_connections(&run, &StepId("nope".into()))
            .await
            .unwrap(),
        None
    );
}

contract_test!(gate_connections, gate_connections_round_trip);
contract_test!(
    gate_lists,
    gate_lists_read_waits_and_failures_of_tenanted_runs
);
contract_test!(
    gate_wait_cursor_ties,
    open_gate_waits_page_through_waits_opened_together
);
contract_test!(
    gate_wait_approvers,
    gate_wait_approvers_reads_the_current_wait_s_approvals
);

/// What tells who asked for the gates of several Runs, in one read: each Run's
/// trigger record, its Reruns and Retries, and the starts of the gates asked
/// about, in order, and nothing else.
/// Kills: a store that drops one of them, which leaves an asker out of the
/// count, mixes up two Runs, or reads the whole journal.
async fn the_asks_of_gates_are_read_for_every_run_at_once(db: &dyn Db) {
    let step = |s: &str| StepId(s.into());
    let started = |s: &str| EventPayload::AttemptStarted {
        step: step(s),
        attempt: AttemptId("a1".into()),
    };
    let trigger = |by: &str| {
        EventPayload::Raw(serde_json::json!({
            "trigger": { "event": { "kind": "push" } }, "asked_by": by,
        }))
    };
    let rerun = EventPayload::RunRerunRequested {
        target: step("approve"),
        invalidated: vec![step("approve")],
        by: Some("bob".into()),
        widened: Vec::new(),
        via: None,
    };
    let retry = EventPayload::StepRetryRequested {
        target: step("lint"),
        invalidated: vec![step("lint")],
        by: None,
        widened: Vec::new(),
        via: None,
    };
    let noise = || {
        let other = EventPayload::Raw(serde_json::json!({ "followups": [] }));
        [started("build"), other]
    };
    let runs = ["asks-1", "asks-2", "asks-3"].map(|r| RunId(r.into()));
    let told = [
        vec![trigger("alice"), started("approve"), rerun, retry],
        vec![trigger("carl")],
        vec![trigger("dan")],
    ];
    for (run, told) in runs.iter().zip(&told) {
        db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
        for kind in told.iter().cloned().chain(noise()) {
            db.append_event(&EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind,
                at: Timestamp(1),
            })
            .await
            .unwrap();
        }
    }
    let gates = [0, 1].map(|i: usize| (runs[i].clone(), step("approve")));
    let read = db.asks_of_gates(&gates).await.unwrap();
    assert_eq!(read.len(), 2, "the third Run was not asked about");
    for (run, told) in runs.iter().zip(&told).take(2) {
        let read: Vec<String> = read[run].iter().map(|e| format!("{:?}", e.kind)).collect();
        let told: Vec<String> = told.iter().map(|k| format!("{k:?}")).collect();
        assert_eq!(read, told, "{run:?}");
    }
    assert!(db.asks_of_gates(&[]).await.unwrap().is_empty());
}

contract_test!(asks, the_asks_of_gates_are_read_for_every_run_at_once);
