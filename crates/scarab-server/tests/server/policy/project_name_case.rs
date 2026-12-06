//! A Project's Policies are enforced by its name ignoring ASCII case (flow
//! audit B16), so the Policy API looks the typed name up in the org's
//! Projects and authorizes, reads and writes at the Project as the registry
//! spells it. Real router with step-up enforced, real Postgres for the
//! Policies, the RBAC bindings and a forge registry binding `acme/Payments`.
//!
//! Before: a role granted on `payments` (a name no Project has) wrote and
//! read the Policies of `Payments`, and the admin of `Payments` got 404 for
//! a Policy stored as `payments` that applied to its Runs.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_db_postgres::PostgresDb;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{Role, Scope};
use scarab_policy::store::{NewPolicy, PolicyScope, PolicyStore};

use crate::common::fresh_pg;
use crate::step_up_harness::*;

const REAL: &str = "/v1/orgs/acme/projects/Payments/policies";
const TYPED: &str = "/v1/orgs/acme/projects/payments/policies";

fn setting(name: &str, mode: &str) -> Value {
    json!({
        "name": name,
        "checkpoint": "run.create",
        "mode": mode,
        "setting": { "libraries_blocked": { "sources": [".scarab/lib/*"] } }
    })
}

fn project_role(subject: &str, project: &str) -> (String, Scope) {
    (
        subject.to_string(),
        Scope::Project {
            org: "acme".into(),
            name: project.into(),
        },
    )
}

/// `acme/Payments` bound; oscar an org Owner; pat Admin of `Payments`;
/// xavier Admin of `Pay`, a name no Project has. (A role on `payments`
/// is a role on `Payments` since role bindings match ignoring case: flow
/// audit 0.14.0 M7.)
struct World {
    tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    h: Harness,
    oscar: Sess,
    pat: Sess,
    xavier: Sess,
}

impl World {
    async fn new() -> Option<Self> {
        let (tdb, pg) = fresh_pg().await?;
        pg.put_connection(&ForgeConnection {
            id: "gh".into(),
            kind: ForgeKind::GitHub,
            base_url: "https://api.github.com".into(),
            credential_ref: "github-app".into(),
            org: Some("acme".into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
        let repo = RepoRef {
            owner: "acme".into(),
            name: "Payments".into(),
        };
        pg.bind_repo("gh", &repo, "acme", "Payments").await.unwrap();
        let (policies, connections) = (pg.clone(), pg.clone());
        let h = harness_on(Backend::Pg(pg.clone()), move |st| {
            st.with_policies(policies)
                .with_forge_connections(connections)
        });
        h.grant("oscar", Scope::Org("acme".into()), Role::Owner)
            .await;
        for (subject, scope) in [
            project_role("pat", "Payments"),
            project_role("xavier", "Pay"),
        ] {
            h.grant(&subject, scope, Role::Admin).await;
        }
        let oscar = h.browser_session(owner("oscar")).await;
        let pat = h.browser_session(scoped("pat")).await;
        let xavier = h.browser_session(scoped("xavier")).await;
        Some(World {
            tdb,
            pg,
            h,
            oscar,
            pat,
            xavier,
        })
    }

    async fn post(&self, uri: &str, policy: Value, s: &Sess) -> (StatusCode, Value) {
        self.h
            .cookie("POST", uri, Some(json!({ "policy": policy })), s)
            .await
    }

    /// A Policy stored under `project` as it was before this check.
    async fn stored_under(&self, id: &str, project: &str, policy: Value) {
        self.pg
            .create(&NewPolicy {
                id: id.into(),
                scope: PolicyScope::Project {
                    org: "acme".into(),
                    project: project.into(),
                },
                body: scarab_policy::policy::Policy::from_json(policy).unwrap(),
                source: None,
                author: "someone".into(),
                reason: "r".into(),
                step_up_ref: None,
                at: 1_000,
            })
            .await
            .unwrap();
    }
}

/// A role on `Pay` is no role on `Payments`: its holder cannot add, list or
/// read the Policies of `Payments` by typing its name in another case, nor
/// evaluate them through the policy test API.
/// Kills: authorizing on the name as typed.
#[tokio::test]
async fn a_role_on_another_name_does_not_reach_the_projects_policies() {
    let Some(w) = World::new().await else {
        return;
    };
    let refused = (
        StatusCode::FORBIDDEN,
        Value::String("insufficient role".into()),
    );
    assert_eq!(
        w.post(TYPED, setting("narrow", "enforce"), &w.xavier).await,
        refused
    );
    assert!(w.pg.list_in_org("acme").await.unwrap().is_empty());

    let (st, created) = w.post(REAL, setting("narrow", "enforce"), &w.pat).await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap();
    assert_eq!(w.h.cookie("GET", TYPED, None, &w.xavier).await, refused);
    assert_eq!(
        w.h.cookie("GET", &format!("{TYPED}/{id}"), None, &w.xavier)
            .await,
        refused
    );
    let input = json!({
        "checkpoint": "run.create",
        "input": { "project": { "name": "payments" }, "trigger": { "kind": "push" } }
    });
    let (st, _) =
        w.h.cookie(
            "POST",
            "/v1/orgs/acme/policy-test",
            Some(input.clone()),
            &w.xavier,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    // Its own admin passes that check, under either spelling.
    let (st, b) =
        w.h.cookie("POST", "/v1/orgs/acme/policy-test", Some(input), &w.pat)
            .await;
    assert_ne!(st, StatusCode::FORBIDDEN, "{b}");
    w.tdb.cleanup().await;
}

/// A create typed in another case is stored under the Project's spelling;
/// a name no Project of the org has is 409 after the caller is authorized
/// (403 before, so a caller with no role learns nothing of which exist).
/// Kills: storing the typed spelling; storing a Policy no Run reads.
#[tokio::test]
async fn a_create_is_stored_under_the_projects_spelling_and_refused_for_no_project() {
    let Some(w) = World::new().await else {
        return;
    };
    let (st, b) = w
        .post(
            "/v1/orgs/acme/projects/PAYMENTS/policies",
            setting("narrow", "enforce"),
            &w.oscar,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    assert_eq!(b["project"], "Payments", "{b}");
    let stored = w.pg.get(b["id"].as_str().unwrap()).await.unwrap().unwrap();
    assert_eq!(stored.scope.project(), Some("Payments"));

    let ghost = "/v1/orgs/acme/projects/ghost/policies";
    let (st, b) = w.post(ghost, setting("narrow", "enforce"), &w.oscar).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("has no project `ghost`"), "{b}");
    let (st, _) = w.post(ghost, setting("narrow", "enforce"), &w.pat).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    w.tdb.cleanup().await;
}

/// A Policy stored as `payments` before this check applies to `Payments`.
/// Its admin sees it listed under `Payments`, reads, edits and deletes it
/// there; a second Policy of its name is refused under any spelling.
/// Kills: the exact scope compare on get, update and delete (404); the
/// exact name index alone.
#[tokio::test]
async fn a_policy_stored_under_another_spelling_is_the_projects_and_holds_its_name() {
    let Some(w) = World::new().await else {
        return;
    };
    w.stored_under("old", "payments", setting("narrow", "audit"))
        .await;

    let (st, list) = w.h.cookie("GET", REAL, None, &w.pat).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
    assert_eq!(list[0]["id"], "old");
    assert_eq!(list[0]["project"], "Payments", "{list}");

    let (st, b) =
        w.h.cookie("GET", &format!("{REAL}/old"), None, &w.pat)
            .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) =
        w.h.cookie("GET", &format!("{REAL}/old/versions"), None, &w.pat)
            .await;
    assert_eq!(st, StatusCode::OK, "{b}");

    for uri in [REAL, TYPED, "/v1/orgs/acme/projects/PAYMENTS/policies"] {
        let (st, b) = w.post(uri, setting("narrow", "audit"), &w.pat).await;
        assert_eq!(st, StatusCode::CONFLICT, "{uri}: {b}");
        assert!(b.to_string().contains("narrow"), "{b}");
    }

    let (st, b) =
        w.h.cookie(
            "PUT",
            &format!("{REAL}/old"),
            Some(json!({
                "policy": setting("narrow", "enforce"),
                "expected_version": 1,
                "reason": "enforce it"
            })),
            &w.pat,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["version"], 2, "{b}");
    assert_eq!(b["project"], "Payments", "{b}");

    // Under the typed spelling, xavier's role still does not reach it.
    let (st, b) =
        w.h.cookie(
            "PUT",
            &format!("{TYPED}/old"),
            Some(json!({
                "policy": setting("narrow", "audit"),
                "expected_version": 2,
                "reason": "back to audit"
            })),
            &w.xavier,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    w.tdb.cleanup().await;
}

/// The same Policy, audit mode, deleted by the admin of `Payments` under
/// its own spelling: an audit-mode delete needs no step-up.
#[tokio::test]
async fn the_projects_admin_deletes_a_policy_stored_under_another_spelling() {
    let Some(w) = World::new().await else {
        return;
    };
    w.stored_under("old", "payments", setting("narrow", "audit"))
        .await;
    let (st, b) =
        w.h.cookie(
            "DELETE",
            &format!("{REAL}/old?expected_version=1"),
            None,
            &w.pat,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["deleted"], true, "{b}");
    let (_, list) = w.h.cookie("GET", REAL, None, &w.pat).await;
    assert!(list.as_array().unwrap().is_empty(), "{list}");
    w.tdb.cleanup().await;
}
