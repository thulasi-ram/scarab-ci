//! A plugin gate's chosen connection, decided at Run creation (ADR 0097 §3,
//! §4, §5, §9): stored on the gate, listed with its wait and on the Run,
//! refused before any Policy when the slot cannot give it, seen by the
//! `run.create` choice rules, and kept by a rerun.
//!
//! [`multi_world`] is the shared fixture: real admission with Postgres as
//! the run store, the plugin store and the Policy store; the Argo CD plugin
//! installed as `argo` from the manifest whose slots `argocd` and `grafana`
//! both declare `multiple` ([`super::connections::multi_manifest`]); its
//! gates allowed by an enforced `plugins_allowed` setting; Environment
//! `staging` of acme, eligible for `web`. The token verifier stands in for
//! TokenReview (a true external) and the clock is a `FakeClock`.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::common::{migrated_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{Clock, RunId, Scheduler, StepId};
use scarab_plugin::{PluginConnection, PluginConnectionAuthScheme, PluginStore};
use scarab_policy::policy::Policy;
use scarab_policy::store::{NewPolicy, PolicyScope, PolicyStore};
use scarab_server::test_support::{argocd_fetcher, manifest_sha256};
use scarab_server::{
    broker, router, trigger_runs_from_event, AdmissionPorts, DispatchKind, TriggerOutcome,
};
use scarab_testkit::{FakeClock, FakeExecutor, FakeForge};

use super::connections::{multi_at, multi_manifest};
use super::gates::{attempt_of, call, image, pending, push, release, state, CLOCK_START_MS, SHA};

/// The Run of a test, and everything it was made with.
pub(super) struct MultiWorld {
    pub(super) tdb: TestDb,
    pub(super) pg: Arc<PostgresDb>,
    pub(super) clock: Arc<FakeClock>,
    pub(super) public: axum::Router,
    pub(super) broker: axum::Router,
    /// The installation `argo`'s id, and its plugin token.
    pub(super) id: String,
    pub(super) token: String,
}

/// The shared fixture (see the module doc), with each `(slot, name)` of
/// `binds` bound in `argo`.
pub(super) async fn multi_world(binds: &[(&str, &str)]) -> Option<MultiWorld> {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let clock = Arc::new(FakeClock::new(CLOCK_START_MS));
    let fetcher = argocd_fetcher();
    fetcher.serve(&multi_at('1'), &multi_manifest());
    fetcher.serve(&multi_at('2'), &super::connections::multi_without_grafana());
    let st = state(pg.clone(), clock.clone())
        .with_library_fetcher(Arc::new(fetcher))
        .with_policies(pg.clone())
        .with_environment_governance(pg.clone());
    let public = router(st.clone());
    let broker = broker::router(st);

    let (status, body) = call(
        &public,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(json!({
            "name": "argo",
            "image": image(),
            "source": multi_at('1'),
            "manifest_sha256": manifest_sha256(&multi_manifest()),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_string();
    let token = format!("tok-{id}");

    add_policy(
        pg.as_ref(),
        "plugins",
        json!({
            "name": "plugins",
            "checkpoint": "run.create",
            "mode": "enforce",
            "setting": { "plugins_allowed": { "installations": ["argo"] } }
        }),
    )
    .await;
    crate::common::governance::seed_project_overlay(
        pg.as_ref(),
        "acme",
        "web",
        "staging",
        Default::default(),
    )
    .await;

    let w = MultiWorld {
        tdb,
        pg,
        clock,
        public,
        broker,
        id,
        token,
    };
    for (slot, name) in binds {
        w.bind(slot, name).await;
    }
    Some(w)
}

/// A Run created through real admission whose gate `live` names
/// `argocd: qa` and nothing for `grafana` (`default` and `qa` bound in
/// `argocd`, nothing in `grafana`), driven until its wait is open.
pub(super) async fn run_choosing_qa() -> Option<(MultiWorld, RunId)> {
    let w = multi_world(&[("argocd", "default"), ("argocd", "qa")]).await?;
    let run = w.created(&gate_pipeline("argocd: qa")).await;
    Some((w, run))
}

/// Store a Policy in the org.
async fn add_policy(pg: &PostgresDb, id: &str, body: Value) {
    PolicyStore::create(
        pg,
        &NewPolicy {
            id: id.into(),
            scope: PolicyScope::Org { org: "acme".into() },
            body: Policy::from_json(body).expect("a valid Policy"),
            source: None,
            author: "admin".into(),
            reason: "test".into(),
            step_up_ref: None,
            at: 1,
        },
    )
    .await
    .expect("saved");
}

/// A Pipeline whose one Step is the gate `live` of `argo`, naming
/// `connections` (none when empty).
pub(super) fn gate_pipeline(connections: &str) -> String {
    let invoke = if connections.is_empty() {
        "plugin:argo/wait-live".to_string()
    } else {
        format!("{{ plugin: argo/wait-live, connections: {{ {connections} }} }}")
    };
    format!(
        "on: {{ push: {{}} }}\nsteps:\n  - id: live\n    invoke: {invoke}\n    with: {{ app: \
         web, image: x }}\n    gate: {{ expires_after: 600 }}\n"
    )
}

impl MultiWorld {
    /// Bind connection `name` in `slot` of `argo`, as the store holds it.
    pub(super) async fn bind(&self, slot: &str, name: &str) {
        self.pg
            .put_connection(&PluginConnection {
                installation_id: self.id.clone(),
                slot: slot.into(),
                name: name.into(),
                base_url: format!("https://{name}.{slot}.test"),
                auth_scheme: PluginConnectionAuthScheme::Bearer,
                credential_ref: format!("ref-{slot}-{name}"),
                ca_pem: None,
                updated_by: "test".into(),
                updated_at: 0,
                suspended: None,
            })
            .await
            .unwrap();
    }

    pub(super) fn ports(&self) -> AdmissionPorts<'_> {
        AdmissionPorts {
            secrets: None,
            plugins: Some(self.pg.as_ref()),
            governance: Some(self.pg.as_ref()),
            ..Default::default()
        }
        .with_policies(self.pg.as_ref())
    }

    /// A push of `.scarab/ci.yaml` = `pipeline`, with the `file:` libraries
    /// `libs`.
    pub(super) async fn push_with(&self, pipeline: &str, libs: &[(&str, &str)]) -> TriggerOutcome {
        let mut forge = FakeForge::new().with_file(".scarab/ci.yaml", pipeline);
        for (path, src) in libs {
            forge = forge.with_file(*path, *src);
        }
        let forge = forge.with_commit("refs/heads/main", SHA);
        trigger_runs_from_event(
            &forge,
            self.pg.as_ref(),
            self.clock.as_ref(),
            self.ports(),
            &push(),
        )
        .await
        .unwrap()
    }

    /// The one Run a push of `pipeline` creates, driven until its waits
    /// are open.
    pub(super) async fn created(&self, pipeline: &str) -> RunId {
        let out = self.push_with(pipeline, &[]).await;
        assert_eq!(out.runs.len(), 1, "{out:?}");
        let run = out.runs[0].clone();
        self.drive(&run).await;
        run
    }

    /// The one refusal a push of `pipeline` gets: its messages, checked
    /// against the refused Run kept for the Runs list.
    pub(super) async fn refused(&self, pipeline: &str) -> Vec<String> {
        let out = self.push_with(pipeline, &[]).await;
        assert!(out.runs.is_empty(), "{out:?}");
        assert_eq!(out.refused.len(), 1, "{out:?}");
        out.refused[0].messages.clone()
    }

    pub(super) async fn drive(&self, run: &RunId) {
        let exec = FakeExecutor::new();
        exec.script_outcome(ExecState::Succeeded);
        let sched = Scheduler::new(
            self.pg.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            &exec,
            "sched",
        );
        for _ in 0..3 {
            sched.tick(run).await.unwrap();
        }
    }

    /// The open waits `argo` lists.
    pub(super) async fn pending(&self) -> Value {
        let (status, page) = pending(&self.broker, "acme", &self.token, "").await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page
    }

    /// The `connections` the open wait of `step` is listed with.
    pub(super) async fn listed(&self, step: &str) -> Value {
        let page = self.pending().await;
        page["gates"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["step"] == step)
            .unwrap_or_else(|| panic!("no wait for {step}: {page}"))["connections"]
            .clone()
    }

    /// `GET /v1/runs/{id}`'s `plugin_gate` of `step`.
    pub(super) async fn run_view(&self, run: &RunId, step: &str) -> Value {
        let (status, body) = call(
            &self.public,
            "GET",
            &format!("/v1/runs/{}", run.0),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == step)
            .unwrap_or_else(|| panic!("no step {step}: {body}"))["plugin_gate"]
            .clone()
    }

    /// `step_runs.gate_connections` of `step`, as stored.
    pub(super) async fn stored(&self, run: &RunId, step: &str) -> Option<Value> {
        sqlx::query_scalar::<_, Option<Value>>(
            "SELECT gate_connections FROM step_runs WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(step)
        .fetch_one(&self.tdb.pool)
        .await
        .unwrap()
    }

    /// The `plugin_gate` of `step` in the Run's stored Pipeline.
    pub(super) async fn stored_gate(&self, run: &RunId, step: &str) -> Value {
        let ir = self
            .pg
            .run_ir(run)
            .await
            .unwrap()
            .expect("a stored Pipeline");
        ir["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == step)
            .unwrap_or_else(|| panic!("no step {step}: {ir}"))["plugin_gate"]
            .clone()
    }

    /// `POST /v1/orgs/acme/policy-test` of `pipeline` on a push to main.
    pub(super) async fn policy_test(&self, pipeline: &str) -> Value {
        let (status, body) = call(
            &self.public,
            "POST",
            "/v1/orgs/acme/policy-test",
            None,
            Some(json!({ "pipeline": {
                "yaml": pipeline,
                "path": ".scarab/ci.yaml",
                "project": "web",
                "trigger": { "kind": "push", "ref": "refs/heads/main", "sha": SHA }
            } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }
}

/// ADR 0097 §3 (s5, s8): a Step naming `argocd: qa` creates a Run; its gate
/// row holds the choice of every slot (`default` for `grafana`, which it
/// names none for), its stored Pipeline holds `qa` and no `default`, and
/// the pending wait and the Run's view list the same map.
/// Kills: `set_gate_releaser` not writing the column; the pending answer or
/// the Run view reading the Pipeline (no `grafana`); `default` written into
/// the stored Pipeline.
#[tokio::test]
async fn a_named_connection_is_stored_on_the_gate_and_listed_with_its_wait() {
    let Some((w, run)) = run_choosing_qa().await else {
        return;
    };
    let chosen = json!({ "argocd": "qa", "grafana": "default" });
    assert_eq!(w.stored(&run, "live").await, Some(chosen.clone()));
    assert_eq!(
        w.stored_gate(&run, "live").await["connections"],
        json!({ "argocd": "qa" })
    );
    assert_eq!(w.listed("live").await, chosen);
    assert_eq!(w.run_view(&run, "live").await["connections"], chosen);
    w.tdb.cleanup().await;
}

/// ADR 0097 §3 (s5): a Step that names no connection creates the Run as
/// before, on a slot with nothing bound and on one that holds `default`:
/// its stored Pipeline has no `connections` and keeps its IR version, and
/// each slot is listed as `default`.
/// Kills: `default` written into the stored Pipeline (every plugin gate Run
/// would need IR 9); an unbound slot refusing the Run (every installation
/// before this release would stop creating Runs).
#[tokio::test]
async fn a_step_that_names_none_creates_the_run_as_before() {
    let Some(w) = multi_world(&[]).await else {
        return;
    };
    let plain = gate_pipeline("");
    let unbound = w.created(&plain).await;
    w.bind("argocd", "default").await;
    let bound = w.created(&plain).await;
    for run in [&unbound, &bound] {
        let gate = w.stored_gate(run, "live").await;
        assert!(gate.get("connections").is_none(), "{gate}");
        let ir = w.pg.run_ir(run).await.unwrap().unwrap();
        assert!(
            ir["ir_version"].as_u64().unwrap()
                < u64::from(scarab_pipeline::IR_VERSION_PLUGIN_CONNECTIONS),
            "{ir}"
        );
        assert_eq!(
            w.stored(run, "live").await,
            Some(json!({ "argocd": "default", "grafana": "default" }))
        );
    }
    let page = w.pending().await;
    for g in page["gates"].as_array().unwrap() {
        assert_eq!(
            g["connections"],
            json!({ "argocd": "default", "grafana": "default" }),
            "{page}"
        );
    }
    w.tdb.cleanup().await;
}

/// ADR 0097 §3 (s5, O4): a slot that holds connections but no `default`
/// refuses a Step that names none for it, listing the names, even when the
/// Step names another slot and may not use this one.
/// Kills: the no-`default` rule missing (the wait would reach a connection
/// nobody chose); names unsorted; the rule skipped for a slot the Step does
/// not name.
#[tokio::test]
async fn a_slot_without_default_refuses_listing_its_names() {
    let Some(w) = multi_world(&[("argocd", "staging"), ("argocd", "qa")]).await else {
        return;
    };
    assert_eq!(
        w.refused(&gate_pipeline("")).await,
        [
            "step `live`: plugin `argo` has no connection `default` in slot `argocd`, which the \
             Step uses because it names none; the slot holds `qa`, `staging`: name one in \
             `connections:`, or bind `default`"
        ]
    );
    let kept =
        w.pg.refused_runs_for_tenant("acme", "web", 10)
            .await
            .unwrap();
    assert_eq!(kept[0].reason_kind, "plugin_connection");

    w.bind("grafana", "a").await;
    assert_eq!(
        w.refused(&gate_pipeline("argocd: qa")).await,
        [
            "step `live`: plugin `argo` has no connection `default` in slot `grafana`, which the \
             Step uses because it names none; the slot holds `a`: name one in `connections:`, \
             or bind `default`"
        ]
    );
    w.tdb.cleanup().await;
}

/// ADR 0097 §4, §5 (s5): a name the slot does not hold is refused before
/// any Policy is consulted (no decision is recorded, though the plugin gate
/// is always consulted), and the policy test gives the same refusal.
/// Kills: the check placed after `consult_run_create`; the policy test
/// checking connections another way.
#[tokio::test]
async fn an_unknown_name_is_refused_before_any_policy_and_the_policy_test_agrees() {
    let Some(w) = multi_world(&[("argocd", "default"), ("argocd", "qa")]).await else {
        return;
    };
    let pipeline = gate_pipeline("argocd: qq");
    let want = "step `live`: plugin `argo` has no connection `qq` in slot `argocd`; the slot \
                holds `default`, `qa`";
    assert_eq!(w.refused(&pipeline).await, [want]);
    let decisions = w.pg.org_decisions("acme", 100, None).await.unwrap();
    assert!(decisions.is_empty(), "{decisions:?}");

    let test = w.policy_test(&pipeline).await;
    assert_eq!(test["refusal"], want, "{test}");
    assert_eq!(test["decision"]["outcome"]["kind"], "deny", "{test}");
    w.tdb.cleanup().await;
}

/// ADR 0097 §9 (s5): a launch parameter and a library input each decide the
/// name; a launch parameter with no value, or a value that is not a
/// connection name, is refused, and nothing is stored for it; a library
/// input bound to a secret is refused at compile.
/// Kills: the choice decided in the gate's own scope instead of its
/// caller's (nothing decided); a value that is not a name stored; a secret
/// decided into the Run.
#[tokio::test]
async fn inputs_decide_the_name_and_unknown_values_are_refused() {
    let Some(w) = multi_world(&[
        ("argocd", "default"),
        ("argocd", "qa"),
        ("argocd", "staging"),
    ])
    .await
    else {
        return;
    };
    let param_pipeline = format!(
        "on: {{ push: {{}}, manual: {{}} }}\ninterface: {{ inputs: [{{ name: argo, type: string }}] \
         }}\n{}",
        gate_pipeline("argocd: \"${{ inputs.argo }}\"")
            .split_once('\n')
            .unwrap()
            .1
    );
    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", param_pipeline.clone())
        .with_commit("refs/heads/main", SHA);
    let dispatch = |value: &str| {
        scarab_server::dispatch_run(
            &forge,
            w.pg.as_ref(),
            w.clock.as_ref(),
            w.ports(),
            "alice".into(),
            scarab_forge::RepoRef {
                owner: "acme".into(),
                name: "web".into(),
            },
            "refs/heads/main".into(),
            "ci".into(),
            BTreeMap::from([("argo".to_string(), json!(value))]),
            DispatchKind::Manual,
            None,
        )
    };
    let run = dispatch("qa").await.expect("a Run choosing qa");
    assert_eq!(
        w.stored_gate(&run, "live").await["connections"],
        json!({ "argocd": "qa" })
    );
    let err = dispatch("QA").await.expect_err("not a connection name");
    assert!(
        err.to_string()
            .contains("`connections.argocd` reads `inputs.argo`, which holds no connection name"),
        "{err}"
    );

    // A push has no value for the parameter: no default, nothing given.
    assert_eq!(
        w.refused(&param_pipeline).await,
        [
            "step `live`: `connections.argocd` reads `inputs.argo`, which holds no connection \
             name when the Run is created: the launch parameter it comes from needs a value, or \
             a default, that is a connection name"
        ]
    );

    let library = |bound: &str| {
        (
            "on: { push: {} }\nsteps: [{ id: d, invoke: file:.scarab/lib/deploy.yaml, with: { \
             argo: \"BOUND\" } }]\n"
                .replace("BOUND", bound),
            "kind: library\ninterface: { inputs: [{ name: argo, type: string }] }\nsteps:\n  - id: \
             live\n    invoke: { plugin: argo/wait-live, connections: { argocd: \"${{ inputs.argo \
             }}\" } }\n    with: { app: web, image: x }\n    gate: { expires_after: 60 }\n",
        )
    };
    let (ci, lib) = library("staging");
    let out = w.push_with(&ci, &[(".scarab/lib/deploy.yaml", lib)]).await;
    assert_eq!(out.runs.len(), 1, "{out:?}");
    assert_eq!(
        w.stored(&out.runs[0], "d/live").await,
        Some(json!({ "argocd": "staging", "grafana": "default" }))
    );
    let (ci, lib) = library("${{ secrets.tok }}");
    let out = w.push_with(&ci, &[(".scarab/lib/deploy.yaml", lib)]).await;
    assert!(out.runs.is_empty(), "{out:?}");
    assert_eq!(out.refused.len(), 1, "{out:?}");
    w.tdb.cleanup().await;
}

/// ADR 0097 §4, §9 (s5): a rerun keeps the Run's choice. The gate chose
/// `qa`; the plugin fails the wait, `qa` is removed (no wait is open), and
/// the gate is rerun: its new wait still lists `qa`, from the same stored
/// choice and Pipeline. A rerun that decided again would refuse `qa`, or
/// pick another name. The bare `FakeExecutor` here does not check that the
/// name is bound; under the server's executor the gate fails at its reach
/// instead (`connection_waits::a_rerun_fails_the_gate_at_once_when_its_chosen_name_is_unbound`).
/// Kills: a rerun that decides the connection again.
#[tokio::test]
async fn a_rerun_keeps_the_choice() {
    let Some((w, run)) = run_choosing_qa().await else {
        return;
    };
    w.bind("argocd", "staging").await;
    let first = attempt_of(&w.pending().await, "live");
    let (status, body) = release(
        &w.broker,
        &run,
        "live",
        &w.token,
        json!({ "attempt": first, "passed": false, "reason": "not yet" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    w.drive(&run).await;
    let (status, body) = call(
        &w.public,
        "DELETE",
        "/v1/orgs/acme/plugins/argo/slots/argocd/connections/qa",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    scarab_engine::rerun_step(
        w.pg.as_ref(),
        w.clock.as_ref(),
        &run,
        &StepId("live".into()),
        Some("ada".into()),
    )
    .await
    .expect("the gate is rerun");
    w.drive(&run).await;
    let page = w.pending().await;
    assert_ne!(attempt_of(&page, "live"), first, "{page}");
    let chosen = json!({ "argocd": "qa", "grafana": "default" });
    assert_eq!(w.listed("live").await, chosen);
    assert_eq!(w.stored(&run, "live").await, Some(chosen));
    assert_eq!(
        w.stored_gate(&run, "live").await["connections"],
        json!({ "argocd": "qa" })
    );
    w.tdb.cleanup().await;
}

/// ADR 0097 §3 (s5, s8): a gate created before choices were stored lists
/// `default` in every slot, with its wait and on the Run. Once the
/// installation is gone, the Run view shows what was stored.
/// Kills: a NULL choice not filled; the Run view failing, or dropping the
/// stored choice, when the installation is gone.
#[tokio::test]
async fn a_gate_from_before_the_migration_lists_default() {
    let Some((w, run)) = run_choosing_qa().await else {
        return;
    };
    sqlx::query("UPDATE step_runs SET gate_connections = NULL WHERE run_id = $1")
        .bind(&run.0)
        .execute(&w.tdb.pool)
        .await
        .unwrap();
    let every_default = json!({ "argocd": "default", "grafana": "default" });
    assert_eq!(w.listed("live").await, every_default);
    assert_eq!(w.run_view(&run, "live").await["connections"], every_default);

    sqlx::query(r#"UPDATE step_runs SET gate_connections = '{"argocd": "qa"}' WHERE run_id = $1"#)
        .bind(&run.0)
        .execute(&w.tdb.pool)
        .await
        .unwrap();
    let (status, body) = call(
        &w.public,
        "DELETE",
        "/v1/orgs/acme/plugins/argo",
        None,
        None,
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    assert_eq!(
        w.run_view(&run, "live").await["connections"],
        json!({ "argocd": "qa" })
    );
    w.tdb.cleanup().await;
}

/// The choice rule the docs show (usage/policies.mdx, "Rules over chosen
/// connections"), word for word.
fn docs_choice_rule() -> Value {
    json!({
        "name": "staging-chooses-staging-argo",
        "checkpoint": "run.create",
        "mode": "enforce",
        "match": { "environments": ["staging"] },
        "rules": [{
            "when": "gates.exists(g, has(g.connections) && g.connections.exists(c,\n  c.slot == 'argocd' && !(c.connection in ['staging', 'dev'])))",
            "effect": "deny",
            "message": "A staging Run chooses the staging or dev Argo CD."
        }]
    })
}

/// ADR 0097 §4 (s6): the docs' choice rule refuses a staging Run that chose
/// `qa`, allows one that chose `staging`, and refuses one that named none
/// (seen as `default`, which the rule does not list). The policy test gives
/// the same three decisions.
/// Kills: `Gate.connections` not filled, or missing `default`; the policy
/// test filling it another way.
#[tokio::test]
async fn a_choice_rule_refuses_qa_allows_staging_and_sees_default() {
    let Some(w) = multi_world(&[
        ("argocd", "default"),
        ("argocd", "qa"),
        ("argocd", "staging"),
    ])
    .await
    else {
        return;
    };
    add_policy(w.pg.as_ref(), "choice", docs_choice_rule()).await;
    let staging =
        |connections: &str| format!("environment: staging\n{}", gate_pipeline(connections));
    for (connections, allowed) in [
        ("argocd: qa", false),
        ("argocd: staging", true),
        ("", false),
    ] {
        let pipeline = staging(connections);
        let out = w.push_with(&pipeline, &[]).await;
        assert_eq!(
            out.runs.len(),
            usize::from(allowed),
            "{connections}: {out:?}"
        );
        if !allowed {
            assert!(
                out.refused[0]
                    .messages
                    .iter()
                    .any(|m| m.contains("A staging Run chooses the staging or dev Argo CD.")),
                "{connections}: {out:?}"
            );
        }
        let test = w.policy_test(&pipeline).await;
        let kind = if allowed { "allow" } else { "deny" };
        assert_eq!(
            test["decision"]["outcome"]["kind"], kind,
            "{connections}: {test}"
        );
        assert!(test.get("refusal").is_none(), "{connections}: {test}");
    }
    let kept =
        w.pg.refused_runs_for_tenant("acme", "web", 10)
            .await
            .unwrap();
    assert!(kept.iter().all(|r| r.reason_kind == "policy"), "{kept:?}");
    w.tdb.cleanup().await;
}

/// ADR 0097 §9, ADR 0093 (s5): a gate its `when:` leaves out of the Run
/// opens no wait, so a connection that cannot be decided does not refuse
/// the Run; nothing is stored for it.
/// Kills: guarded-off gates refused (a push would refuse every Pipeline
/// whose dispatch-only gate reads a parameter).
#[tokio::test]
async fn a_guarded_off_gate_does_not_refuse_the_run() {
    let Some(w) = multi_world(&[("argocd", "default")]).await else {
        return;
    };
    let pipeline =
        "on: { push: {}, manual: {} }\ninterface: { inputs: [{ name: argo, type: string \
                    }] }\nsteps:\n  - { id: build, image: alpine }\n  - id: live\n    when: \
                    \"event.kind == 'manual'\"\n    invoke: { plugin: argo/wait-live, connections: \
                    { argocd: \"${{ inputs.argo }}\" } }\n    with: { app: web, image: x }\n    \
                    gate: { expires_after: 600 }\n";
    let out = w.push_with(pipeline, &[]).await;
    assert_eq!(out.runs.len(), 1, "{out:?}");
    assert_eq!(w.stored(&out.runs[0], "live").await, None);
    w.tdb.cleanup().await;
}
