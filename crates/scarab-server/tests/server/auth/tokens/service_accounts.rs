//! Service accounts (ADR-0110) through the real router on Postgres with
//! step-up enforced: what one reads with its token and when that ends, who
//! may give it access, and that it is never taken for a person.

use std::sync::Arc;

use axum::http::StatusCode;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{security_event_kind as kind, Role, Scope};
use scarab_webauthn::soft::SoftPasskey;
use serde_json::{json, Value};

use crate::common::{fresh_pg, seed_principal, TestDb};
use crate::step_up_harness::*;

const ACCOUNTS: &str = "/v1/orgs/acme/service-accounts";

struct World {
    h: Harness,
    /// acme's Owner, with a passkey and an open window.
    amy: Sess,
    key: SoftPasskey,
    _pg: Arc<PostgresDb>,
    _tdb: TestDb,
}

async fn world() -> Option<World> {
    let (tdb, pg) = fresh_pg().await?;
    for (i, who) in ["amy", "vic"].iter().enumerate() {
        seed_principal(&pg, "github", &(i + 1).to_string(), who).await;
    }
    let store = pg.clone();
    let h = harness_on(Backend::Pg(pg.clone()), move |st| {
        st.with_identities(store.clone())
            .with_security_events(store.clone())
            .with_member_groups(store.clone())
            .with_api_tokens(store.clone())
            .with_service_accounts(store)
    });
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let amy = h.browser_session(owner("amy")).await;
    let mut key = passkey();
    h.enroll(&amy, &mut key, "Laptop").await;
    h.open_window(&amy, &mut key).await;
    Some(World {
        h,
        amy,
        key,
        _pg: pg,
        _tdb: tdb,
    })
}

impl World {
    async fn amy(&self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let body = Some(body).filter(|b| !b.is_null());
        self.h.cookie(method, uri, body, &self.amy).await
    }

    /// acme's service account `name`, which amy answers for: its path.
    async fn account(&self, name: &str) -> String {
        let (st, b) = self
            .amy("POST", ACCOUNTS, json!({ "name": name, "contact": "amy" }))
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        assert_eq!(b["handle"], format!("service:acme/{name}"));
        format!("{ACCOUNTS}/{}", b["id"].as_str().unwrap())
    }

    /// A token of the service account at `path`, each confirmed on its own.
    async fn token(&mut self, path: &str, operations: &[&str]) -> String {
        let uri = format!("{path}/tokens");
        let ask = json!({ "name": "agent", "expires_in_days": 30, "operations": operations });
        let (st, b) = self.amy("POST", &uri, ask.clone()).await;
        assert_step_up(st, &b, "action");
        let challenge = b["challenge"].clone();
        let (st, b) = self.h.answer(&self.amy, &mut self.key, &challenge).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let (st, b) = self.amy("POST", &uri, ask).await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        b["token"].as_str().unwrap().to_string()
    }

    async fn reads(&self, uri: &str, token: &str) -> StatusCode {
        self.h.bearer("GET", uri, None, token).await.0
    }
}

const WEB: &str = "/v1/repos/acme/web/runs";
const API: &str = "/v1/repos/acme/api/runs";

/// Kills: a token that reads past its service account's roles, its own list
/// or its org; one that still works once the role, the service account or
/// its being enabled is gone; and one that works again without an admin's
/// passkey.
#[tokio::test]
async fn it_reads_where_it_has_a_role_until_that_is_taken_away() {
    let Some(mut w) = world().await else { return };
    let path = w.account("claude").await;
    let token = w.token(&path, &["run.read"]).await;
    assert!(token.starts_with("scarab_sat_"), "{token}");
    assert_eq!(w.reads(WEB, &token).await, StatusCode::FORBIDDEN);

    let roles = format!("{path}/roles");
    let reader = json!({ "project": "web", "role": "viewer" });
    let (st, b) = w.amy("PUT", &roles, reader).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(w.reads(WEB, &token).await, StatusCode::OK);
    assert_eq!(w.reads(API, &token).await, StatusCode::FORBIDDEN);
    assert_eq!(
        w.reads("/v1/repos/globex/web/runs", &token).await,
        StatusCode::FORBIDDEN
    );
    // Not on its list.
    assert_eq!(w.reads("/v1/me", &token).await, StatusCode::FORBIDDEN);

    let (st, _) = w.amy("POST", &format!("{path}/disable"), Value::Null).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(w.reads(WEB, &token).await, StatusCode::UNAUTHORIZED);
    let (st, b) = w.amy("POST", &format!("{path}/enable"), Value::Null).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(w.reads(WEB, &token).await, StatusCode::OK);

    let (st, _) = w
        .amy("DELETE", &format!("{roles}?project=WEB"), Value::Null)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(w.reads(WEB, &token).await, StatusCode::FORBIDDEN);

    let (st, _) = w.amy("DELETE", &path, Value::Null).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert_eq!(w.reads(WEB, &token).await, StatusCode::UNAUTHORIZED);
    let again = json!({ "name": "claude", "contact": "amy" });
    let (st, b) = w.amy("POST", ACCOUNTS, again).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");

    let done = w.h.events(kind::OP_COMPLETED).await;
    let done: Vec<&str> = done
        .iter()
        .filter(|e| e.target.as_deref() == Some("service:acme/claude"))
        .filter_map(|e| e.op.as_deref())
        .collect();
    assert_eq!(
        done,
        [
            "service_account.create",
            "service_account.token.mint",
            "service_account.role.give",
            "service_account.disable",
            "service_account.enable",
            "service_account.role.remove",
            "service_account.delete",
        ]
    );
}

/// Kills: a service account that writes, reads the files people give a Run,
/// or has a token with no list; and an admin's leaked token that makes one.
#[tokio::test]
async fn only_an_admin_in_a_browser_gives_access_and_only_to_read() {
    let Some(w) = world().await else { return };
    let path = w.account("claude").await;
    for role in ["member", "admin", "owner"] {
        let (st, b) = w
            .amy("PUT", &format!("{path}/roles"), json!({ "role": role }))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{role}: {b}");
    }
    for operations in [
        json!([]),
        json!(["repo.dispatch"]),
        json!(["run.read", "run.files.read"]),
        json!(["token.mint"]),
    ] {
        let ask = json!({ "name": "t", "expires_in_days": 1, "operations": operations });
        let (st, b) = w.amy("POST", &format!("{path}/tokens"), ask).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{operations}: {b}");
    }

    // The same admin, with their session presented as Bearer.
    let new = json!({ "name": "other", "contact": "amy" });
    for (method, uri, body) in [
        ("POST", ACCOUNTS.to_string(), Some(new)),
        ("POST", format!("{path}/enable"), None),
        (
            "PUT",
            format!("{path}/roles"),
            Some(json!({ "role": "viewer" })),
        ),
        (
            "POST",
            format!("{path}/tokens"),
            Some(json!({ "name": "t", "expires_in_days": 1, "operations": ["run.read"] })),
        ),
    ] {
        let (st, b) = w.h.bearer(method, &uri, body, &w.amy.id).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{method} {uri}: {b}");
        assert_eq!(b["code"], "browser_session_required", "{method} {uri}");
    }
}

/// Kills: what a service account was refused missing from its org's security
/// log; and its request about another org written in that org's log.
#[tokio::test]
async fn its_refusals_are_in_its_own_orgs_log() {
    let Some(mut w) = world().await else { return };
    let path = w.account("claude").await;
    let token = w.token(&path, &["run.read"]).await;
    let before = w.h.events(kind::STEP_UP_REFUSED).await.len();
    for uri in [
        format!("{path}/enable"),
        path.replace("/acme/", "/globex/") + "/enable",
    ] {
        let (st, b) = w.h.bearer("POST", &uri, None, &token).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{uri}: {b}");
    }
    let events = w.h.events(kind::STEP_UP_REFUSED).await;
    let orgs: Vec<_> = events[before..].iter().map(|e| e.org.as_deref()).collect();
    assert_eq!(orgs, [Some("acme"), None]);
}

/// Kills: a token that lists what else its service account holds, which is
/// for the org's admins.
#[tokio::test]
async fn its_token_sees_no_other_token() {
    let Some(mut w) = world().await else { return };
    let path = w.account("claude").await;
    w.token(&path, &["run.read"]).await;
    let token = w.token(&path, &["account.read"]).await;
    let (st, b) = w.h.bearer("GET", "/v1/me/tokens", None, &token).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let seen: Vec<&Value> = b.as_array().unwrap().iter().collect();
    assert_eq!(seen.len(), 1, "{b}");
    assert_eq!(seen[0]["operations"], json!(["account.read"]));
}

/// Kills: an API token that an agent holds and Scarab takes for its owner,
/// because the request did not say who uses it, or because what asks for a
/// passkey sends the owner a confirmation for what the agent wants.
#[tokio::test]
async fn a_token_made_for_an_agent_asks_its_owner_to_confirm_nothing() {
    let Some(mut w) = world().await else { return };
    let mut ask = json!({
        "org": "acme", "name": "bot", "role": "admin", "expires_in_days": 7,
    });
    let (st, b) = w.amy("POST", "/v1/me/tokens", ask.clone()).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    ask["used_by"] = "agent".into();
    let (st, b) = w.amy("POST", "/v1/me/tokens", ask.clone()).await;
    assert_step_up(st, &b, "action");
    w.h.answer(&w.amy, &mut w.key, &b["challenge"]).await;
    let (st, b) = w.amy("POST", "/v1/me/tokens", ask).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    assert_eq!(b["record"]["kind"], "agent");
    let token = b["token"].as_str().unwrap();

    assert_eq!(w.reads(WEB, token).await, StatusCode::OK);
    let secret = json!({ "org": "acme", "name": "DB_PASSWORD", "value": "v" });
    let (st, b) = w.h.bearer("POST", "/v1/secrets", Some(secret), token).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["code"], "not_by_app", "{b}");
}

/// Kills: a service account that gets a person's role, and with it all that
/// is asked of a person: a binding, a place in a group of approvers, or the
/// contact of another one.
#[tokio::test]
async fn it_cannot_be_named_where_a_person_is() {
    let Some(w) = world().await else { return };
    let path = w.account("claude").await;
    let id = path.rsplit('/').next().unwrap().to_string();
    let (st, group) = w
        .amy("POST", "/v1/orgs/acme/groups", json!({ "name": "ops" }))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{group}");
    let members = format!(
        "/v1/orgs/acme/groups/{}/members",
        group["id"].as_str().unwrap()
    );
    for named in [id.as_str(), "service:acme/claude", "SERVICE:acme/claude"] {
        for (method, uri, body) in [
            (
                "PUT",
                "/v1/orgs/acme/bindings",
                json!({ "subject": named, "role": "admin" }),
            ),
            ("POST", members.as_str(), json!({ "members": [named] })),
            (
                "POST",
                ACCOUNTS,
                json!({ "name": "other", "contact": named }),
            ),
        ] {
            let (st, b) = w.amy(method, uri, body).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{uri} {named}: {b}");
            assert!(
                b.to_string().contains("only a person can be named here"),
                "{uri} {named}: {b}"
            );
        }
    }
    let (st, found) = w
        .amy(
            "GET",
            "/v1/orgs/acme/principals?q=service:acme/claude",
            Value::Null,
        )
        .await;
    assert_eq!((st, found), (StatusCode::OK, json!([])));

    // Someone who cannot reach the org could not answer for it either.
    let (st, b) = w
        .amy(
            "POST",
            ACCOUNTS,
            json!({ "name": "other", "contact": "vic" }),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
}
