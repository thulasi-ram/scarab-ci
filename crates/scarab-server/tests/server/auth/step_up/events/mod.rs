//! ADR-0073 §7, §8, §10 (C7, C8): the OrgSecurityEventLog as the API serves
//! it — every confirmation, operation, refusal and passkey enrollment /
//! removal / reset carries the links that make it evidence; an Org's admins
//! read their Org's log (and their members' passkey events) and nobody
//! else's; a user reads their own; the Org summary — and the two passkey
//! resets: an Owner's (always-ask, Owner of every Org the member is in) and
//! the operator's break-glass straight at the database.
//!
//! The Org view joins live role bindings, so the visibility test runs on the
//! in-memory stores AND on a real Postgres (`fresh_pg`; skipped without
//! `SCARAB_TEST_DATABASE_URL`); the break-glass is Postgres-only.

mod break_glass;
mod build_sandbox;
mod resets;

use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tower::ServiceExt;

use crate::common::fresh_pg;
use scarab_identity::{api_token_hash, ApiToken, ApiTokenStore, Role, Scope};
use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};
use scarab_testkit::{FakeSecrets, InMemoryPolicies};
use scarab_webauthn::soft::SoftPasskey;

use crate::step_up_harness::*;

const HOUR: i64 = 60 * 60 * 1000;

fn secret(org: &str, value: &str) -> Value {
    json!({"org": org, "name": "DB_PASSWORD", "value": value})
}

/// `subject` (no global role) signed in from a browser with a passkey,
/// holding `role` in `org`.
async fn member(h: &Harness, subject: &str, org: &str, role: Role) -> (Sess, SoftPasskey) {
    h.grant(subject, Scope::Org(org.into()), role).await;
    let s = h.browser_session(scoped(subject)).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, &format!("{subject}'s key")).await;
    (s, soft)
}

fn kinds(page: &Value) -> Vec<String> {
    page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_string())
        .collect()
}

fn events_about<'a>(page: &'a Value, subject: &str) -> Vec<&'a Value> {
    page["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["subject"] == subject)
        .collect()
}

// ---------------------------------------------------------------------------
// Links
// ---------------------------------------------------------------------------

/// Each kind of event carries what makes it evidence: a confirmation its
/// passkey and session; an operation the confirmation that authorised it; a
/// refusal the caller and the operation; an enrollment / removal the
/// passkey; a removal also its always-ask confirmation.
#[tokio::test]
async fn every_event_carries_its_links() {
    let h = harness();
    let (amy, mut soft) = member(&h, "amy", "acme", Role::Owner).await;

    // A refusal, then a window, then the operation it authorises.
    let (st, b) = h
        .cookie("POST", "/v1/secrets", Some(secret("acme", "v")), &amy)
        .await;
    assert_step_up(st, &b, "window");
    let (st, conf) = h.answer(&amy, &mut soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, _) = h
        .cookie("POST", "/v1/secrets", Some(secret("acme", "v")), &amy)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    let (st, page) = h
        .cookie("GET", "/v1/me/security/events?limit=200", None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{page}");
    let find = |kind: &str| -> Vec<Value> {
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == kind)
            .cloned()
            .collect()
    };
    let enrolled = &find("passkey.enrolled")[0];
    let passkey_id = enrolled["passkey_id"].as_str().expect("passkey linked");
    assert!(enrolled["session_hash"].is_string());

    let refused = &find("step_up.refused")[0];
    assert_eq!(refused["caller"], "session:cookie");
    assert_eq!(refused["op"], "secret.put");
    assert_eq!(refused["org"], "acme");
    assert_eq!(refused["target"], "acme/DB_PASSWORD");

    let confirmed = &find("step_up.confirmed")[0];
    assert_eq!(confirmed["confirmation_id"], conf["confirmation_id"]);
    assert_eq!(confirmed["passkey_id"], passkey_id);
    assert!(confirmed["session_hash"].is_string());
    assert_eq!(confirmed["detail"]["kind"], "window");

    for kind in ["op.authorised", "op.completed"] {
        let op = &find(kind)[0];
        assert_eq!(op["op"], "secret.put", "{kind}");
        assert_eq!(op["confirmation_id"], conf["confirmation_id"], "{kind}");
        assert_eq!(op["org"], "acme", "{kind}");
    }

    // Removing a passkey: always-ask; the removal links its confirmation.
    let mut spare = passkey();
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/me/passkeys/registration/options",
            Some(json!({"label": "Spare"})),
            &amy,
        )
        .await;
    assert_step_up(st, &b, "action");
    h.answer(&amy, &mut soft, &b["challenge"]).await;
    let (_, opts) = h
        .cookie(
            "POST",
            "/v1/me/passkeys/registration/options",
            Some(json!({"label": "Spare"})),
            &amy,
        )
        .await;
    let spare_dto = h.finish_enroll(&amy, &mut spare, &opts).await;
    let uri = format!("/v1/me/passkeys/{}", spare_dto["id"].as_str().unwrap());
    let (st, b) = h.cookie("DELETE", &uri, None, &amy).await;
    assert_step_up(st, &b, "action");
    let (_, conf) = h.answer(&amy, &mut soft, &b["challenge"]).await;
    let (st, _) = h.cookie("DELETE", &uri, None, &amy).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let removed = h.events("passkey.removed").await;
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].passkey_id.as_deref(), spare_dto["id"].as_str());
    assert_eq!(
        removed[0].confirmation_id.as_deref(),
        conf["confirmation_id"].as_str(),
        "the removal links the always-ask confirmation that allowed it"
    );
}

// ---------------------------------------------------------------------------
// Visibility
// ---------------------------------------------------------------------------

/// Org A's admin reads Org A's log — its own events and Org A members'
/// passkey and confirmation events — and never Org B's. A member who is
/// not an admin is refused; everyone reads their own; only a global
/// administrator reads the install.
async fn the_org_log_shows_its_org_and_members_only(backend: Backend) {
    let h = harness_on(backend, |st| st);
    let (amy, mut amy_key) = member(&h, "amy", "acme", Role::Owner).await;
    let (carl, mut carl_key) = member(&h, "carl", "beta", Role::Owner).await;
    let (dave, _) = member(&h, "dave", "acme", Role::Member).await;
    for (s, key, org) in [(&amy, &mut amy_key, "acme"), (&carl, &mut carl_key, "beta")] {
        h.open_window(s, key).await;
        let (st, _) = h
            .cookie("POST", "/v1/secrets", Some(secret(org, "v")), s)
            .await;
        assert_eq!(st, StatusCode::NO_CONTENT);
    }

    let (st, acme) = h
        .cookie("GET", "/v1/orgs/acme/security/events?limit=200", None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{acme}");
    for e in acme["events"].as_array().unwrap() {
        assert!(
            e["org"] == "acme"
                || (e["org"].is_null() && (e["subject"] == "amy" || e["subject"] == "dave")),
            "acme's log leaked {e}"
        );
    }
    assert!(events_about(&acme, "carl").is_empty());
    let k = kinds(&acme);
    assert!(k.contains(&"op.authorised".to_string()));
    assert!(
        events_about(&acme, "dave")
            .iter()
            .any(|e| e["kind"] == "passkey.enrolled"),
        "a member's passkey events are in their Org's log"
    );
    assert!(events_about(&acme, "amy")
        .iter()
        .any(|e| e["kind"] == "step_up.confirmed"));

    // amy is no admin of beta; dave is no admin of acme.
    let (st, _) = h
        .cookie("GET", "/v1/orgs/beta/security/events", None, &amy)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = h
        .cookie("GET", "/v1/orgs/acme/security/events", None, &dave)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = h
        .cookie("GET", "/v1/orgs/acme/security/summary", None, &dave)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Everyone reads their own.
    let (st, mine) = h.cookie("GET", "/v1/me/security/events", None, &dave).await;
    assert_eq!(st, StatusCode::OK, "{mine}");
    assert!(!mine["events"].as_array().unwrap().is_empty());
    assert!(mine["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["subject"] == "dave"));

    // The install-wide log: a global administrator only.
    let (st, _) = h.cookie("GET", "/v1/security/events", None, &amy).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let root = h.browser_session(owner("root")).await;
    let (st, all) = h
        .cookie("GET", "/v1/security/events?limit=200", None, &root)
        .await;
    assert_eq!(st, StatusCode::OK, "{all}");
    assert!(!events_about(&all, "carl").is_empty() && !events_about(&all, "amy").is_empty());

    // Paging and the kind filter.
    let (_, p1) = h
        .cookie(
            "GET",
            "/v1/security/events?kind=passkey.enrolled&limit=2",
            None,
            &root,
        )
        .await;
    assert_eq!(kinds(&p1), vec!["passkey.enrolled"; 2]);
    let before = p1["next_before"].as_i64().expect("a next page");
    let (_, p2) = h
        .cookie(
            "GET",
            &format!("/v1/security/events?kind=passkey.enrolled&limit=2&before={before}"),
            None,
            &root,
        )
        .await;
    assert_eq!(kinds(&p2), vec!["passkey.enrolled"], "3 enrolled in all");
    assert!(p2["next_before"].is_null());
    assert!(p2["events"][0]["seq"].as_i64().unwrap() < before);
}

#[tokio::test]
async fn the_org_log_shows_its_org_and_members_only_in_memory() {
    the_org_log_shows_its_org_and_members_only(Backend::Memory).await;
}

#[tokio::test]
async fn the_org_log_shows_its_org_and_members_only_on_postgres() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    the_org_log_shows_its_org_and_members_only(Backend::Pg(pg)).await;
    tdb.cleanup().await;
}

/// A confirmation made for one Org's operation never shows in another Org's
/// log, even when its human is a member there: amy (Admin of `big`, Viewer
/// of `tiny`) confirms an always-ask token mint in `big`; `tiny`'s admin
/// sees nothing of it, `big`'s log carries it with its Org and target, and
/// amy's own log keeps the full summary.
async fn a_confirmation_stays_in_its_own_org(backend: Backend) {
    let h = harness_on(backend, |st| st);
    let (amy, mut soft) = member(&h, "amy", "big", Role::Admin).await;
    h.grant("amy", Scope::Org("tiny".into()), Role::Viewer)
        .await;
    h.grant("tom", Scope::Org("tiny".into()), Role::Admin).await;
    let tom = h.browser_session(scoped("tom")).await;

    let uri = "/v1/orgs/big/tokens";
    let mint = json!({"name": "ci-bot", "role": "member", "expires_in_days": 7, "used_by": "me"});
    let (st, b) = h.cookie("POST", uri, Some(mint.clone()), &amy).await;
    assert_step_up(st, &b, "action");
    let (st, conf) = h.answer(&amy, &mut soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = h.cookie("POST", uri, Some(mint), &amy).await;
    assert!(st.is_success(), "{st} {b}");

    let (st, tiny) = h
        .cookie("GET", "/v1/orgs/tiny/security/events?limit=200", None, &tom)
        .await;
    assert_eq!(st, StatusCode::OK, "{tiny}");
    for e in tiny["events"].as_array().unwrap() {
        // The fields that say what an event was about (not its random ids).
        let text = format!("{} {} {} {}", e["org"], e["target"], e["op"], e["detail"]);
        assert!(
            !text.contains("big") && !text.contains("token.mint"),
            "tiny's log leaked big's confirmation: {e}"
        );
    }

    let (st, big) = h
        .cookie("GET", "/v1/orgs/big/security/events?limit=200", None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{big}");
    let confirmed: Vec<&Value> = big["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "step_up.confirmed" && e["op"] == "token.mint")
        .collect();
    assert_eq!(confirmed.len(), 1, "{big}");
    assert_eq!(confirmed[0]["org"], "big");
    assert!(
        confirmed[0]["target"].as_str().unwrap().contains("big"),
        "{}",
        confirmed[0]
    );

    let (st, mine) = h
        .cookie("GET", "/v1/me/security/events?limit=200", None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{mine}");
    let own = mine["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "step_up.confirmed" && e["op"] == "token.mint")
        .expect("amy's own confirmation");
    assert!(own["detail"]["summary"]["target"].is_string(), "{own}");
}

#[tokio::test]
async fn a_confirmation_stays_in_its_own_org_in_memory() {
    a_confirmation_stays_in_its_own_org(Backend::Memory).await;
}

#[tokio::test]
async fn a_confirmation_stays_in_its_own_org_on_postgres() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    a_confirmation_stays_in_its_own_org(Backend::Pg(pg)).await;
    tdb.cleanup().await;
}

/// The Org summary: who among its admins has no passkey, recent refusals
/// (24 hours), waiting requests — what the banner reads.
#[tokio::test]
async fn the_org_summary_counts_admins_without_a_passkey() {
    let h = harness();
    let (amy, _) = member(&h, "amy", "acme", Role::Owner).await;
    h.grant("bob", Scope::Org("acme".into()), Role::Admin).await;
    h.grant(
        "erin",
        Scope::Project {
            org: "acme".into(),
            name: "web".into(),
        },
        Role::Admin,
    )
    .await;
    let (st, b) = h
        .cookie("POST", "/v1/secrets", Some(secret("acme", "v")), &amy)
        .await;
    assert_step_up(st, &b, "window");
    // A token of amy's raises a request in acme.
    let plaintext = "scarab_pat_t1_0123456789abcdef0123456789abcdef";
    let now = h.now().await;
    h.tokens
        .put(
            &ApiToken {
                id: "t1".into(),
                name: "ci".into(),
                owner_subject: "amy".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Admin,
                expires_at: now + 24 * HOUR,
                created_by: "amy".into(),
                created_at: now,
                last_used_at: None,
                use_count: 0,
                revoked_at: None,
                kind: scarab_identity::PrincipalTokenKind::Issued,
                operations: None,
                audience: None,
                oauth_client: None,
            },
            &api_token_hash(plaintext),
        )
        .await
        .unwrap();
    let (st, b) = h
        .bearer("POST", "/v1/secrets", Some(secret("acme", "v")), plaintext)
        .await;
    assert!(b["request_id"].is_string(), "{st} {b}");

    let (st, sum) = h
        .cookie("GET", "/v1/orgs/acme/security/summary", None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{sum}");
    assert_eq!(sum["enforced"], true);
    assert_eq!(sum["caller_role"], "owner");
    assert_eq!(sum["admins_total"], 2, "Org-scope Admin/Owner bindings");
    assert_eq!(sum["admins_without_passkey"], json!(["bob"]));
    assert_eq!(sum["pending_requests"], 1);
    let refusals = sum["recent_refusals"].as_array().unwrap();
    assert_eq!(refusals.len(), 2, "{sum}");
    assert!(refusals.iter().all(|e| e["kind"] == "step_up.refused"));

    h.clock.advance(25 * HOUR);
    // Sessions live 24 hours, so a day later Amy signs in again.
    let amy = h.browser_session(scoped("amy")).await;
    let (st, sum) = h
        .cookie("GET", "/v1/orgs/acme/security/summary", None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{sum}");
    assert!(sum["recent_refusals"].as_array().unwrap().is_empty());
    assert_eq!(sum["pending_requests"], 0, "expired requests do not wait");
}

// ---------------------------------------------------------------------------
// What the guard records of a change nobody confirms.
// ---------------------------------------------------------------------------

/// A Policy that only denies: adding it needs no passkey.
fn deny_all() -> Value {
    json!({
        "policy": {
            "name": "deny-all",
            "checkpoint": "run.create",
            "mode": "enforce",
            "rules": [{ "when": "true", "effect": "deny", "message": "Nothing runs." }]
        },
        "reason": "freeze"
    })
}

/// The one record of each change, by the person who made it, in the Org's
/// log: of a tightening while step-up is on, and of that and a crown jewel
/// while it is off. A refused request leaves none, and nothing in the log
/// holds the secret's value or the person's email. Kills: a record of what
/// was refused; one written twice, or by nobody; a body put in the target as
/// it was sent.
#[tokio::test]
async fn the_guard_records_who_changed_what_once_and_no_secret() {
    let policies =
        |st: scarab_server::AppState| st.with_policies(Arc::new(InMemoryPolicies::new()));
    let on = harness_with(policies);
    let (off, _) = harness_off(policies);
    let policy = ("/v1/orgs/acme/policies", deny_all());
    let password = ("/v1/secrets", secret("acme", "hunter2"));
    for (h, changes) in [
        (&on, vec![("policy.create", "acme/deny-all", &policy)]),
        (
            &off,
            vec![
                ("policy.create", "acme/deny-all", &policy),
                ("secret.put", "acme/DB_PASSWORD", &password),
            ],
        ),
    ] {
        h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
        let amy = h
            .browser_session(scarab_identity::Principal {
                handle: "amy@example.com".into(),
                display_name: Some("amy@example.com".into()),
                ..scoped("amy")
            })
            .await;
        let mallory = h.browser_session(scoped("mallory")).await;
        for (n, (op, target, (uri, body))) in changes.into_iter().enumerate() {
            let (st, b) = h.cookie("POST", uri, Some(body.clone()), &mallory).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{op}: {b}");
            assert_eq!(h.events_of("op.completed").len(), n, "{op}, refused");

            let (st, b) = h.cookie("POST", uri, Some(body.clone()), &amy).await;
            assert!(st.is_success(), "{op}: {st} {b}");
            let completed = h.events_of("op.completed");
            assert_eq!(completed.len(), n + 1, "{op}");
            let event = &completed[n];
            assert_eq!(event.op.as_deref(), Some(op));
            assert_eq!(event.target.as_deref(), Some(target), "{op}");
            assert_eq!(event.org.as_deref(), Some("acme"), "{op}");
            assert_eq!(event.subject, "amy", "{op}");
            assert_eq!(event.caller, "session:cookie", "{op}");
            assert_eq!(event.confirmation_id, None, "{op}");
        }
        let log = format!("{:?}", h.mem_events().all());
        assert!(!log.contains("hunter2"), "{log}");
        assert!(!log.contains("amy@example.com"), "{log}");
    }
}

/// A secret store whose delete waits until the test lets it go.
struct HeldDelete {
    inner: FakeSecrets,
    reached: Notify,
    go: Notify,
}

#[async_trait::async_trait]
impl SecretProvider for HeldDelete {
    async fn get(&self, scope: &SecretScope, key: &str) -> Result<Secret, SecretError> {
        self.inner.get(scope, key).await
    }

    async fn put(&self, scope: &SecretScope, secret: Secret) -> Result<(), SecretError> {
        self.inner.put(scope, secret).await
    }

    async fn put_if_absent(
        &self,
        scope: &SecretScope,
        secret: Secret,
    ) -> Result<bool, SecretError> {
        self.inner.put_if_absent(scope, secret).await
    }

    async fn list_scoped(&self, scope: &SecretScope) -> Result<Vec<String>, SecretError> {
        self.inner.list_scoped(scope).await
    }

    async fn delete(&self, scope: &SecretScope, key: &str) -> Result<(), SecretError> {
        self.reached.notify_one();
        self.go.notified().await;
        self.inner.delete(scope, key).await
    }
}

/// A client that hangs up while its change is being made: the change is made
/// and recorded all the same, and the server's shutdown waits for both.
/// Kills: the handler and its record run in the request's own future, which
/// is dropped with the connection.
#[tokio::test]
async fn a_client_that_hangs_up_leaves_the_change_and_its_record() {
    let held = Arc::new(HeldDelete {
        inner: FakeSecrets::new(),
        reached: Notify::new(),
        go: Notify::new(),
    });
    let wired = held.clone();
    let (h, st) = harness_off(move |st| st.with_secrets(wired));
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let amy = h.browser_session(scoped("amy")).await;
    let acme = SecretScope::Org { org: "acme".into() };
    let password = Secret {
        key: "DB_PASSWORD".into(),
        value: b"v".to_vec(),
    };
    held.put(&acme, password).await.unwrap();

    let uri = "/v1/secrets?org=acme&name=DB_PASSWORD";
    let client = tokio::spawn(h.app.clone().oneshot(cookie_req("DELETE", uri, None, &amy)));
    let wait = Duration::from_secs(10);
    tokio::time::timeout(wait, held.reached.notified())
        .await
        .expect("the handler reaches the store");
    client.abort();
    assert!(client.await.unwrap_err().is_cancelled());
    assert!(h.events_of("op.completed").is_empty(), "not made yet");

    held.go.notify_one();
    assert_eq!(scarab_server::drain_request_tasks(&st, wait).await, 0);
    assert!(held.get(&acme, "DB_PASSWORD").await.is_err(), "deleted");
    let completed = h.events_of("op.completed");
    assert_eq!(completed.len(), 1, "{completed:?}");
    assert_eq!(completed[0].op.as_deref(), Some("secret.delete"));
    assert_eq!(completed[0].subject, "amy");
}

/// An event is an Org's when the person held a role there as they asked.
/// Someone with none who revokes a token of their own is in no Org's log;
/// an admin who removes their own role is in the Org's.
#[tokio::test]
async fn a_record_is_an_orgs_when_its_maker_held_a_role_there() {
    let h = harness();
    let (amy, _) = member(&h, "amy", "acme", Role::Owner).await;
    let eve = h.browser_session(scoped("eve")).await;
    let now = h.now().await;
    let token = ApiToken {
        id: "t-eve".into(),
        name: "ci".into(),
        owner_subject: "eve".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Member,
        expires_at: now + 24 * HOUR,
        created_by: "eve".into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: scarab_identity::PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    };
    h.tokens
        .put(&token, &api_token_hash("scarab_pat_eve"))
        .await
        .unwrap();
    let (st, b) = h.cookie("DELETE", "/v1/me/tokens/t-eve", None, &eve).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    let completed = h.events_of("op.completed");
    assert_eq!(completed.len(), 1, "{completed:?}");
    assert_eq!(completed[0].op.as_deref(), Some("token.revoke_own"));
    assert_eq!(completed[0].org, None);
    let page = "/v1/orgs/acme/security/events?limit=200";
    let (st, acme) = h.cookie("GET", page, None, &amy).await;
    assert_eq!(st, StatusCode::OK, "{acme}");
    assert!(events_about(&acme, "eve").is_empty(), "{acme}");

    let (h, _) = harness_off(|st| st);
    for person in ["amy", "bob"] {
        h.grant(person, Scope::Org("acme".into()), Role::Owner)
            .await;
    }
    let amy = h.browser_session(scoped("amy")).await;
    let bob = h.browser_session(scoped("bob")).await;
    let own = "/v1/orgs/acme/bindings?subject=amy";
    let (st, b) = h.cookie("DELETE", own, None, &amy).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    let (st, acme) = h.cookie("GET", page, None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{acme}");
    let about_amy = events_about(&acme, "amy");
    assert_eq!(about_amy.len(), 1, "{acme}");
    assert_eq!(about_amy[0]["op"], "binding.delete");
}

// ---------------------------------------------------------------------------
// Logged, or not done (ADR-0073 §7: every confirmation and enrollment is
// recorded) — with the log made unreachable by the fake's fault toggle.
// ---------------------------------------------------------------------------

fn with_secrets() -> (Harness, Arc<scarab_testkit::FakeSecrets>) {
    let secrets = Arc::new(scarab_testkit::FakeSecrets::new());
    let wired = secrets.clone();
    (harness_with(move |st| st.with_secrets(wired)), secrets)
}

async fn acme_secret(secrets: &scarab_testkit::FakeSecrets) -> Option<Vec<u8>> {
    secrets
        .get(&SecretScope::Org { org: "acme".into() }, "DB_PASSWORD")
        .await
        .ok()
        .map(|s| s.value)
}

/// (a) A step-up whose confirmation cannot be recorded is not made: 503,
/// and once the log is back the session still has no window.
#[tokio::test]
async fn an_unrecorded_step_up_opens_no_window() {
    let (h, secrets) = with_secrets();
    let (amy, mut soft) = member(&h, "amy", "acme", Role::Owner).await;
    let (st, ch) = h.cookie("POST", "/v1/me/step-up/options", None, &amy).await;
    assert_eq!(st, StatusCode::OK, "{ch}");
    h.mem_events().fail_appends(true);
    let (st, b) = h.answer(&amy, &mut soft, &ch).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    h.mem_events().fail_appends(false);
    let (st, b) = h
        .cookie("POST", "/v1/secrets", Some(secret("acme", "v")), &amy)
        .await;
    assert_step_up(st, &b, "window");
    assert_eq!(acme_secret(&secrets).await, None);
}

/// (b) An enrollment that cannot be recorded is undone: 503, no passkey.
#[tokio::test]
async fn an_unrecorded_enrollment_leaves_no_passkey() {
    let h = harness();
    let s = h.browser_session(scoped("amy")).await;
    let (st, opts) = h
        .cookie(
            "POST",
            "/v1/me/passkeys/registration/options",
            Some(json!({"label": "Laptop"})),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{opts}");
    let mut soft = passkey();
    let cred = soft.register(&opts["public_key"], ORIGIN).unwrap();
    h.mem_events().fail_appends(true);
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/me/passkeys/registration",
            Some(json!({"challenge_id": opts["id"], "credential": cred})),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    h.mem_events().fail_appends(false);
    let (st, me) = h.cookie("GET", "/v1/me/security", None, &s).await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["passkeys"], json!([]), "{me}");
}

/// (c) A request whose confirmation cannot be recorded does not run: it
/// settles `failed` and the secret is never written.
#[tokio::test]
async fn an_unrecorded_request_confirmation_runs_nothing() {
    let (h, secrets) = with_secrets();
    let (amy, mut soft) = member(&h, "amy", "acme", Role::Owner).await;
    let plaintext = "scarab_pat_t1_0123456789abcdef0123456789abcdef";
    let now = h.now().await;
    h.tokens
        .put(
            &ApiToken {
                id: "t1".into(),
                name: "ci".into(),
                owner_subject: "amy".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Admin,
                expires_at: now + 24 * HOUR,
                created_by: "amy".into(),
                created_at: now,
                last_used_at: None,
                use_count: 0,
                revoked_at: None,
                kind: scarab_identity::PrincipalTokenKind::Issued,
                operations: None,
                audience: None,
                oauth_client: None,
            },
            &api_token_hash(plaintext),
        )
        .await
        .unwrap();
    let (st, b) = h
        .bearer("POST", "/v1/secrets", Some(secret("acme", "v")), plaintext)
        .await;
    assert!(is_step_up(st, &b), "{st} {b}");
    let id = b["request_id"].as_str().expect("a request").to_string();
    let (st, ch) = h
        .cookie(
            "POST",
            &format!("/v1/step-up/requests/{id}/options"),
            None,
            &amy,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{ch}");
    let cred = soft.assert(&ch["public_key"], ORIGIN).unwrap();
    h.mem_events().fail_appends(true);
    let (st, done) = h
        .cookie(
            "POST",
            &format!("/v1/step-up/requests/{id}/confirm"),
            Some(json!({"challenge_id": ch["id"], "credential": cred})),
            &amy,
        )
        .await;
    h.mem_events().fail_appends(false);
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["state"], "failed", "{done}");
    assert_eq!(acme_secret(&secrets).await, None, "the secret was written");
}

/// (d) A crown jewel whose authorisation cannot be recorded does not run,
/// even inside a window: 503, nothing written.
#[tokio::test]
async fn an_unrecorded_authorisation_runs_nothing() {
    let (h, secrets) = with_secrets();
    let (amy, mut soft) = member(&h, "amy", "acme", Role::Owner).await;
    h.open_window(&amy, &mut soft).await;
    h.mem_events().fail_appends(true);
    let (st, b) = h
        .cookie("POST", "/v1/secrets", Some(secret("acme", "v")), &amy)
        .await;
    h.mem_events().fail_appends(false);
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert_eq!(acme_secret(&secrets).await, None, "the secret was written");
}

// ---------------------------------------------------------------------------
// The org event log (in Settings > Security): cursor paging and filters
// ---------------------------------------------------------------------------

/// A seeded event: `at` in ms, an id that names it.
fn seeded(
    id: &str,
    org: Option<&str>,
    at: i64,
    kind: &str,
    subject: &str,
    target: &str,
) -> scarab_identity::SecurityEvent {
    scarab_identity::SecurityEvent {
        seq: 0,
        id: id.into(),
        org: org.map(str::to_string),
        at,
        kind: kind.into(),
        subject: subject.into(),
        caller: "session:cookie".into(),
        op: Some("secret.put".into()),
        target: Some(target.into()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: json!({}),
    }
}

fn ids_of(page: &Value) -> Vec<String> {
    page["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap().to_string())
        .collect()
}

/// Every page of `uri` (which carries its own query), followed by
/// `next_cursor` until the last: the ids in order, and how many pages.
async fn all_pages(h: &Harness, s: &Sess, uri: &str) -> (Vec<String>, usize) {
    let mut ids = Vec::new();
    let mut pages = 0;
    let mut cursor: Option<String> = None;
    loop {
        let u = match &cursor {
            None => uri.to_string(),
            Some(c) => format!("{uri}&cursor={c}"),
        };
        let (st, page) = h.cookie("GET", &u, None, s).await;
        assert_eq!(st, StatusCode::OK, "{u}: {page}");
        pages += 1;
        assert!(pages < 100, "the cursor never ran out: {u}");
        ids.extend(ids_of(&page));
        match page["next_cursor"].as_str() {
            Some(c) => {
                assert!(
                    !page["events"].as_array().unwrap().is_empty(),
                    "a cursor after an empty page"
                );
                cursor = Some(c.to_string());
            }
            None => break,
        }
    }
    (ids, pages)
}

/// acme's admin pages the Org log three at a time: every acme event comes
/// back once, newest first, with no gap and no repeat, and the last page
/// carries no cursor. Each filter (kind, actor, target, time range) narrows
/// every page, alone and combined; beta's events — which name acme in their
/// targets — never show; an Org-less confirmation about a member shows in
/// the log but is never found by its (redacted) target.
async fn the_event_log_pages_by_cursor_and_filters(backend: Backend) {
    let h = harness_on(backend, |st| st);
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    h.grant("cat", Scope::Org("acme".into()), Role::Member)
        .await;
    let amy = h.browser_session(scoped("amy")).await;

    // (id, org, at, kind, subject, target), appended oldest first.
    type Seed = (
        &'static str,
        Option<&'static str>,
        i64,
        &'static str,
        &'static str,
        &'static str,
    );
    let seeds: Vec<Seed> = vec![
        (
            "a1",
            Some("acme"),
            1_000,
            "op.authorised",
            "amy",
            "acme/web/DB_PASSWORD",
        ),
        (
            "b1",
            Some("beta"),
            1_500,
            "op.authorised",
            "amy",
            "acme/web/DB_PASSWORD",
        ),
        (
            "a2",
            Some("acme"),
            2_000,
            "step_up.refused",
            "cat",
            "acme/api/TOKEN",
        ),
        (
            "a3",
            Some("acme"),
            3_000,
            "op.authorised",
            "cat",
            "run-7f3a/deploy",
        ),
        (
            "o1",
            None,
            3_500,
            "step_up.confirmed",
            "amy",
            "acme/web/HIDDEN",
        ),
        (
            "a4",
            Some("acme"),
            4_000,
            "step_up.refused",
            "amy",
            "acme/web/API_KEY",
        ),
        (
            "b2",
            Some("beta"),
            4_500,
            "step_up.refused",
            "cat",
            "acme/web/X",
        ),
        (
            "a5",
            Some("acme"),
            5_000,
            "step_up.refused",
            "cat",
            "run-7f3a/build",
        ),
        (
            "a6",
            Some("acme"),
            6_000,
            "op.authorised",
            "amy",
            "acme/api/DB_PASSWORD",
        ),
        (
            "a7",
            Some("acme"),
            7_000,
            "step_up.refused",
            "cat",
            "acme/web/DB_PASSWORD",
        ),
    ];
    for (id, org, at, kind, subject, target) in &seeds {
        h.log
            .append(&seeded(id, *org, *at, kind, subject, target))
            .await
            .unwrap();
    }
    let ours = |ids: Vec<String>| -> Vec<String> {
        ids.into_iter()
            .filter(|i| seeds.iter().any(|s| s.0 == i.as_str()))
            .collect()
    };
    let expect = |keep: &dyn Fn(&Seed) -> bool| {
        seeds
            .iter()
            .rev()
            .filter(|s| keep(s))
            .map(|s| s.0.to_string())
            .collect::<Vec<_>>()
    };
    let base = "/v1/orgs/acme/security/events";

    // The whole log in one page, then three at a time: the same rows.
    let (st, whole) = h
        .cookie("GET", &format!("{base}?limit=200"), None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{whole}");
    assert!(whole["next_cursor"].is_null(), "one page holds it all");
    let whole = ids_of(&whole);
    let (paged, pages) = all_pages(&h, &amy, &format!("{base}?limit=3")).await;
    assert_eq!(paged, whole, "paging repeats or skips nothing");
    assert_eq!(pages, whole.len().div_ceil(3));
    assert_eq!(
        ours(paged),
        vec!["a7", "a6", "a5", "a4", "o1", "a3", "a2", "a1"],
        "acme's own events and its member's confirmation, newest first; never beta's"
    );

    // Each filter, paged two at a time.
    let cases: Vec<(&str, Vec<String>)> = vec![
        (
            "kind=step_up.refused",
            expect(&|s| s.1 == Some("acme") && s.3 == "step_up.refused"),
        ),
        (
            "actor=cat",
            expect(&|s| s.1 == Some("acme") && s.4 == "cat"),
        ),
        (
            "kind=step_up.refused&actor=cat",
            expect(&|s| s.1 == Some("acme") && s.3 == "step_up.refused" && s.4 == "cat"),
        ),
        (
            "from=3000&to=6000",
            expect(&|s| s.1 != Some("beta") && (3_000..6_000).contains(&s.2)),
        ),
        (
            // Ignores case; the Org-less confirmation's target is redacted
            // in this view, so the filter never finds it either.
            "target=WEB",
            expect(&|s| s.1 == Some("acme") && s.5.contains("web")),
        ),
        ("target=run-7f3a", vec!["a5".into(), "a3".into()]),
        (
            "kind=step_up.refused,op.authorised&actor=amy&from=1000&to=7000&target=acme/",
            vec!["a6".into(), "a4".into(), "a1".into()],
        ),
    ];
    for (q, want) in cases {
        let (got, _) = all_pages(&h, &amy, &format!("{base}?limit=2&{q}")).await;
        assert_eq!(ours(got), want, "?{q}");
    }

    // The older `before` pages the same as the cursor.
    let (_, p1) = h
        .cookie("GET", &format!("{base}?limit=3"), None, &amy)
        .await;
    let before = p1["next_before"].as_i64().expect("a next page");
    let cursor = p1["next_cursor"].as_str().expect("a next page").to_string();
    let (_, by_before) = h
        .cookie(
            "GET",
            &format!("{base}?limit=3&before={before}"),
            None,
            &amy,
        )
        .await;
    let (_, by_cursor) = h
        .cookie(
            "GET",
            &format!("{base}?limit=3&cursor={cursor}"),
            None,
            &amy,
        )
        .await;
    assert_eq!(ids_of(&by_before), ids_of(&by_cursor));

    // A cursor this server did not issue, or both forms at once: refused.
    for q in [
        "cursor=42".to_string(),
        "cursor=not-a-cursor".to_string(),
        format!("cursor={cursor}&before={before}"),
    ] {
        let (st, b) = h.cookie("GET", &format!("{base}?{q}"), None, &amy).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "?{q}: {b}");
    }
}

#[tokio::test]
async fn the_event_log_pages_by_cursor_and_filters_in_memory() {
    the_event_log_pages_by_cursor_and_filters(Backend::Memory).await;
}

#[tokio::test]
async fn the_event_log_pages_by_cursor_and_filters_on_postgres() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    the_event_log_pages_by_cursor_and_filters(Backend::Pg(pg)).await;
    tdb.cleanup().await;
}
