//! A Run a gate stopped, as the runs list and the Run page say it (ticket
//! dfafd96): the runs list's `failed_gate` names the rejection or the
//! expiry, who rejected it by handle and through what, and the Run page's
//! `rejection` is set when every failed step is a rejected gate.
//!
//! Hermetic: the in-memory stores, a `FakeForge` and a `FakeExecutor`, the
//! real router, engine and authorization (the world of `lists.rs`).

use axum::http::StatusCode;
use serde_json::Value;

use scarab_engine::stores::*;
use scarab_engine::{Clock, DelegationTrail, RunId, RunStatus, Scheduler, StepId};
use scarab_testkit::FakeExecutor;

use super::lists::{amys_token, at_gate, reject_uri, world, World};
use crate::step_up_harness::*;

/// Tick `run` until it ends.
async fn settle(w: &World, run: &RunId) {
    let exec = FakeExecutor::new();
    let sched = Scheduler::new(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    for _ in 0..4 {
        sched.tick(run).await.unwrap();
    }
}

#[tokio::test]
async fn the_runs_list_and_the_run_page_name_the_gate_that_stopped_a_run() {
    let w = world().await;
    let bob = w.h.browser_session(scoped("bob")).await;
    let approve = StepId("approve".into());

    // bob rejects in his browser; amy's API token rejects another.
    let by_bob = at_gate(&w, "acme", "web", "plain", "fix the login page").await;
    let body = crate::common::reject_body(w.h.db.as_ref(), &by_bob, "approve", "not today").await;
    let (st, b) =
        w.h.cookie("POST", &reject_uri(&by_bob), Some(body), &bob)
            .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    let token = amys_token(&w.h).await;
    let by_token = at_gate(&w, "acme", "web", "plain", "tidy the css").await;
    let body =
        crate::common::reject_body(w.h.db.as_ref(), &by_token, "approve", "wrong build").await;
    let (st, b) =
        w.h.bearer("POST", &reject_uri(&by_token), Some(body), &token)
            .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");

    // A plugin acting for amy rejects one; a plugin fails its own gate.
    let by_agent = at_gate(&w, "acme", "web", "plain", "bump deps").await;
    let trail = DelegationTrail {
        token_id: "tok-oauth".into(),
        token_name: None,
        token_kind: "oauth".into(),
        oauth_client: Some("claude.ai".into()),
        plugin_installation: Some("inst-gone".into()),
    };
    scarab_engine::reject_gate(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &by_agent,
        &approve,
        scarab_engine::GateRejection {
            by: "amy",
            reason: "the change window is closed",
            via: Some(trail),
            wait: None,
        },
    )
    .await
    .unwrap();
    let by_plugin = at_gate(&w, "acme", "web", "plain", "sync").await;
    scarab_engine::reject_gate(
        w.h.db.as_ref(),
        w.h.clock.as_ref() as &dyn Clock,
        &by_plugin,
        &approve,
        scarab_engine::GateRejection {
            by: "plugin:inst-1",
            reason: "sync failed",
            via: None,
            wait: None,
        },
    )
    .await
    .unwrap();

    // Nobody answers within the gate's minute.
    let expired = at_gate(&w, "acme", "web", "expiring", "ship 1.3").await;
    w.h.clock.advance(61_000);

    for run in [&by_bob, &by_token, &by_agent, &by_plugin, &expired] {
        settle(&w, run).await;
        assert_eq!(
            w.h.db.run_status(run).await.unwrap(),
            Some(RunStatus::Failed),
            "{}",
            run.0
        );
    }
    // A Run still at its gate has no gate stop.
    let waiting = at_gate(&w, "acme", "web", "plain", "still waiting").await;

    let (st, list) =
        w.h.cookie("GET", "/v1/repos/acme/web/runs", None, &bob)
            .await;
    assert_eq!(st, StatusCode::OK, "{list}");
    let row = |run: &RunId| -> Value {
        list["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == run.0.as_str())
            .cloned()
            .unwrap_or_else(|| panic!("{} not listed: {list}", run.0))
    };

    let g = &row(&by_bob)["failed_gate"];
    assert_eq!(g["step"], "approve", "{g}");
    assert_eq!(g["outcome"], "rejected", "{g}");
    assert_eq!(g["by"], "bob", "{g}");
    assert_eq!(g["reason"], "not today", "{g}");
    assert!(g.get("via").is_none(), "{g}");
    assert!(g.get("other_failed_step").is_none(), "{g}");

    let g = &row(&by_token)["failed_gate"];
    assert_eq!(g["by"], "amy", "{g}");
    assert_eq!(g["via"]["token_name"], "ci-bot", "{g}");

    let g = &row(&by_agent)["failed_gate"];
    assert_eq!(g["outcome"], "rejected", "{g}");
    assert_eq!(g["via"]["plugin_installation"], "inst-gone", "{g}");
    assert_eq!(g["via"]["oauth_client"], "claude.ai", "{g}");

    let g = &row(&expired)["failed_gate"];
    assert_eq!(g["outcome"], "expired", "{g}");
    assert!(g.get("by").is_none(), "{g}");

    for run in [&by_plugin, &waiting] {
        let r = row(run);
        assert!(r.get("failed_gate").is_none(), "{r}");
    }

    // The Run page: Rejected only for a rejection.
    let (st, page) =
        w.h.cookie("GET", &format!("/v1/runs/{}", by_bob.0), None, &bob)
            .await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(page["rejection"]["by"], "bob", "{page}");
    assert_eq!(page["rejection"]["reason"], "not today", "{page}");
    let (_, page) =
        w.h.cookie("GET", &format!("/v1/runs/{}", expired.0), None, &bob)
            .await;
    assert!(page.get("rejection").is_none(), "{page}");
}
