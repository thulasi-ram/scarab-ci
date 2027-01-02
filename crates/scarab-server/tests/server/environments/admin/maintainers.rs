//! The maintainer of an Environment (ADR-0103), through the real router on
//! Postgres with step-up enforced: what bob may do on `prod` of acme, how
//! each change is confirmed and recorded, and all he may not do.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use scarab_identity::{api_token_hash, ApiToken, ApiTokenStore, LoginKind, Role, Scope};
use scarab_project::EnvironmentGovernanceStore;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeAuthenticator, InMemoryObjectStore};
use scarab_webauthn::soft::SoftPasskey;
use serde_json::{json, Value};
use tower::ServiceExt;

use super::groups_api::{world, World};
use crate::step_up_harness::*;

const PROD: &str = "/v1/orgs/acme/environments/prod";
const RULES: &str = "/v1/orgs/acme/environments/prod/protection";
const MAINTAINERS: &str = "/v1/orgs/acme/environments/prod/maintainers";

/// acme of [`world`], where amy made bob, a Viewer of the org, a maintainer
/// of `prod`; bob in his browser, with a passkey.
async fn with_bob() -> Option<(World, Sess, SoftPasskey)> {
    let mut w = world().await?;
    w.h.grant("bob", Scope::Org("acme".into()), Role::Viewer)
        .await;
    w.confirms().await;
    let (st, b) = w
        .amy("POST", MAINTAINERS, Some(json!({ "person": "bob" })))
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let bob = w.h.browser_session(scoped("bob")).await;
    let mut key = passkey();
    w.h.enroll(&bob, &mut key, "Laptop").await;
    Some((w, bob, key))
}

fn approvers(names: &[&str]) -> Option<Value> {
    Some(json!({ "approvers": names }))
}

/// What the confirmation in the refusal `b` lists.
fn changes(b: &Value) -> Vec<&str> {
    let listed = b["summary"]["changes"].as_array().unwrap();
    listed.iter().map(|c| c.as_str().unwrap()).collect()
}

/// The tag of `prod` as it is stored now.
async fn tag(w: &World) -> String {
    let prod = w.pg.org_environment("acme", "prod").await.unwrap();
    prod.unwrap().etag()
}

fn rules_req(tag: &str, body: Option<Value>, s: &Sess) -> Request<Body> {
    let mut req = cookie_req("PUT", RULES, body, s);
    let tag = tag.parse().unwrap();
    req.headers_mut().insert("if-match", tag);
    req
}

/// `s` replaces the rules of `prod`, having just read them.
async fn put_rules(w: &World, body: Option<Value>, s: &Sess) -> (StatusCode, Value) {
    w.h.send(rules_req(&tag(w).await, body, s)).await
}

async fn stored_approvers(w: &World) -> Vec<String> {
    let prod = w.pg.org_environment("acme", "prod").await.unwrap();
    prod.unwrap().protection.approvers
}

/// Bob's change is confirmed on its own, whether it tightens or loosens and
/// whatever window is open, says what it does, and opens no window. Each is
/// one event with the rules before and after.
/// Kills: a tightening let through unasked, a window that covers his edit,
/// and a Save that changes nothing written as a change.
#[tokio::test]
async fn a_maintainer_confirms_every_change_of_the_rules() {
    let Some((w, bob, mut key)) = with_bob().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let (_, me) = w.h.cookie("GET", "/v1/me", None, &bob).await;
    assert_eq!(
        me["maintained_environments"],
        json!([{ "org": "acme", "environment": "prod" }]),
        "{me}"
    );
    assert_eq!(me["admin_orgs"], json!([]), "{me}");

    // What is stored: nothing to confirm, nothing to record.
    let (st, b) = put_rules(&w, Some(json!({})), &bob).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(w
        .h
        .events("environment_maintainer.rules_changed")
        .await
        .is_empty());

    let (st, b) = put_rules(&w, approvers(&["bob"]), &bob).await;
    assert_step_up(st, &b, "action");
    assert_eq!(changes(&b), ["adds you, `bob`, as an approver"]);
    let (st, c) = w.h.answer(&bob, &mut key, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{c}");
    let (st, b) = put_rules(&w, approvers(&["bob"]), &bob).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(stored_approvers(&w).await, ["bob"]);
    let (_, security) = w.h.cookie("GET", "/v1/me/security", None, &bob).await;
    assert_eq!(security["window_expires_at"], Value::Null, "{security}");

    w.h.open_window(&bob, &mut key).await;
    let looser = Some(json!({ "approvers": ["ada"], "wait_timer_s": 60 }));
    let (st, b) = put_rules(&w, looser.clone(), &bob).await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        changes(&b),
        [
            "removes approver `bob`",
            "adds approver `ada`",
            "sets the wait timer to 60 s"
        ]
    );
    w.h.answer(&bob, &mut key, &b["challenge"]).await;
    // The confirmation is for that request, not for another.
    let (st, b) = put_rules(&w, approvers(&["vic"]), &bob).await;
    assert_step_up(st, &b, "action");
    let (st, b) = put_rules(&w, looser, &bob).await;
    assert_eq!(st, StatusCode::OK, "{b}");

    let events = w.h.events("environment_maintainer.rules_changed").await;
    assert_eq!(events.len(), 2, "{events:?}");
    let last = &events[1];
    assert_eq!(last.subject, "bob");
    assert_eq!(last.target.as_deref(), Some("prod"));
    assert!(last.confirmation_id.is_some(), "{last:?}");
    assert_eq!(last.detail["old"]["approvers"], json!(["bob"]), "{last:?}");
    assert_eq!(last.detail["new"]["approvers"], json!(["ada"]), "{last:?}");
    assert_eq!(last.detail["new"]["wait_timer_s"], 60, "{last:?}");

    let group = w.group("deployers").await;
    w.has(&group, &["bob"]).await;
    let his = Some(json!({ "approvers": ["ada", group], "wait_timer_s": 60 }));
    let (st, b) = put_rules(&w, his, &bob).await;
    assert_step_up(st, &b, "action");
    assert_eq!(changes(&b), ["adds group `deployers`, which you are in"]);

    // Who may approve their own Run, both ways.
    let own = |setting: &str| {
        Some(json!({
            "approvers": ["ada"], "wait_timer_s": 60,
            "approval_gate": { "self_approval": setting },
        }))
    };
    let (st, b) = put_rules(&w, own("refuse"), &bob).await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        changes(&b),
        ["no longer lets the person who started a Run approve it"]
    );
    w.h.answer(&bob, &mut key, &b["challenge"]).await;
    let (st, b) = put_rules(&w, own("refuse"), &bob).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = put_rules(&w, own("allow"), &bob).await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        changes(&b),
        ["lets the person who started a Run approve it"]
    );

    // And what an unknown starter needs, both ways.
    let unknown = |setting: &str| {
        Some(json!({
            "approvers": ["ada"], "wait_timer_s": 60,
            "approval_gate": { "unknown_starter": setting },
        }))
    };
    let (st, b) = put_rules(&w, unknown("usual_approvals"), &bob).await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        changes(&b),
        ["no longer needs two approvals when it is not known who started a Run"]
    );
    w.h.answer(&bob, &mut key, &b["challenge"]).await;
    let (st, b) = put_rules(&w, unknown("usual_approvals"), &bob).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = put_rules(&w, unknown("two_approvals"), &bob).await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        changes(&b),
        ["needs two approvals when it is not known who started a Run"]
    );
}

/// Bob confirms adding vic; amy adds rita before he sends it again. His body
/// now also removes rita, which he was not shown.
/// Kills: a confirmation bound to the request alone, and a change of rules
/// the maintainer did not say they had read.
#[tokio::test]
async fn a_confirmation_covers_only_the_changes_it_showed() {
    let Some((w, bob, mut key)) = with_bob().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let read = tag(&w).await;
    let body = || approvers(&["vic"]);
    let (st, b) = w.h.send(rules_req(&read, body(), &bob)).await;
    assert_step_up(st, &b, "action");
    assert_eq!(changes(&b), ["adds approver `vic`"]);
    let (st, c) = w.h.answer(&bob, &mut key, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{c}");
    let (st, b) = w.amy("PUT", RULES, approvers(&["rita"])).await;
    assert_eq!(st, StatusCode::OK, "{b}");

    let (st, b) = w.h.send(rules_req(&read, body(), &bob)).await;
    assert_eq!(st, StatusCode::PRECONDITION_FAILED, "{b}");
    let (st, b) = put_rules(&w, body(), &bob).await;
    assert_step_up(st, &b, "action");
    assert!(changes(&b).contains(&"removes approver `rita`"), "{b}");
    let (st, b) = w.h.cookie("PUT", RULES, body(), &bob).await;
    assert_eq!(st, StatusCode::PRECONDITION_REQUIRED, "{b}");
    let (st, b) = w.h.send(rules_req("*", body(), &bob)).await;
    assert_eq!(st, StatusCode::PRECONDITION_REQUIRED, "{b}");
    assert_eq!(stored_approvers(&w).await, ["rita"]);
}

/// Everything else about the Environment, and every other Environment, stays
/// with acme's admins.
/// Kills: a maintainer taken for an admin of the Environment.
#[tokio::test]
async fn a_maintainer_changes_nothing_else() {
    let Some((w, bob, mut key)) = with_bob().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let staging = "/v1/orgs/acme/environments/staging";
    let (st, b) = w.amy("PUT", staging, Some(json!({}))).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    w.h.open_window(&bob, &mut key).await;
    let at = |tail: &str| format!("{PROD}{tail}");
    let secret = json!({
        "org": "acme", "environment": "prod", "name": "TOKEN", "value": "x",
    });
    for (method, uri, body) in [
        ("PUT", PROD.to_string(), Some(json!({ "description": "x" }))),
        ("DELETE", PROD.to_string(), None),
        ("POST", at("/duplicate"), Some(json!({ "name": "copy" }))),
        (
            "PUT",
            at("/eligibility"),
            Some(json!({ "all_projects": false, "projects": ["web"] })),
        ),
        ("PUT", at("/projects/web/overlay"), approvers(&["bob"])),
        (
            "PUT",
            at("/projects/web/privilege-grant"),
            Some(json!({ "permit_k8s_overlay": true })),
        ),
        ("GET", at("/maintainers"), None),
        ("POST", at("/maintainers"), Some(json!({ "person": "vic" }))),
        ("DELETE", at("/maintainers/bob"), None),
        ("POST", "/v1/secrets".into(), Some(secret)),
        ("GET", "/v1/secrets?org=acme&environment=prod".into(), None),
        ("GET", "/v1/orgs/acme/principals?q=a".into(), None),
        ("PUT", format!("{staging}/protection"), approvers(&["bob"])),
    ] {
        let (st, b) = w.h.cookie(method, &uri, body, &bob).await;
        assert_eq!(
            (st, b),
            (
                StatusCode::FORBIDDEN,
                Value::String("insufficient role".into())
            ),
            "{method} {uri}"
        );
    }
}

/// Only bob's own browser carries it: a token of his, a CLI session, a
/// request another site makes and a server without step-up are refused, and
/// none asks him to confirm.
/// Kills: a grant read without looking at how the caller signed in.
#[tokio::test]
async fn a_maintainer_acts_only_from_the_browser() {
    let Some((w, bob, _)) = with_bob().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let token = "scarab_pat_bob_0123456789abcdef0123456789abcdef";
    let now = w.h.now().await;
    w.h.tokens
        .put(
            &ApiToken {
                id: "bob-ci".into(),
                name: "ci".into(),
                owner_subject: "bob".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Viewer,
                expires_at: now + 86_400_000,
                created_by: "bob".into(),
                created_at: now,
                last_used_at: None,
                use_count: 0,
                revoked_at: None,
                kind: scarab_identity::PrincipalTokenKind::Issued,
                operations: None,
                audience: None,
                oauth_client: None,
            },
            &api_token_hash(token),
        )
        .await
        .unwrap();
    let cli = w.h.session(scoped("bob"), LoginKind::Api).await;
    for bearer in [token, &cli.id] {
        let (st, me) = w.h.bearer("GET", "/v1/me", None, bearer).await;
        assert_eq!(st, StatusCode::OK, "{me}");
        assert_eq!(me["maintained_environments"], json!([]), "{me}");
        let answer = w.h.bearer("PUT", RULES, approvers(&["bob"]), bearer).await;
        let refused = Value::String("insufficient role".into());
        assert_eq!(answer, (StatusCode::FORBIDDEN, refused));
    }
    let forged = Sess {
        csrf: "guessed".into(),
        ..bob.clone()
    };
    let (st, b) = w.h.cookie("PUT", RULES, approvers(&["bob"]), &forged).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert!(!is_step_up(st, &b), "{b}");
    assert!(w.h.events("step_up.refused").await.is_empty());

    let logs = LogService::new(Arc::new(InMemoryObjectStore::new()), w.h.db.clone());
    let without_step_up = router(
        AppState::new(w.h.db.clone(), w.h.clock.clone(), Arc::new(logs))
            .with_auth(Arc::new(FakeAuthenticator::new()), w.h.sessions.clone())
            .with_rbac(w.pg.clone())
            .with_identities(w.pg.clone())
            .with_org_environments(w.pg.clone())
            .with_environment_governance(w.pg.clone())
            .with_environment_maintainers(w.pg.clone()),
    );
    // He maintains `prod` there too: only the change is refused.
    let read = tag(&w).await;
    let unchanged = rules_req(&read, Some(json!({})), &bob);
    let answer = without_step_up.clone().oneshot(unchanged).await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    let request = rules_req(&read, approvers(&["bob"]), &bob);
    let answer = without_step_up.oneshot(request).await.unwrap();
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);
    assert_eq!(stored_approvers(&w).await, [""; 0]);
}

/// Amy confirms whom she makes a maintainer; the person needs a role on the
/// org itself. Removing one takes effect at the next request.
#[tokio::test]
async fn an_admin_grants_and_removes_a_maintainer() {
    let Some(mut w) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let person = |who: &str| Some(json!({ "person": who }));
    // rita reads Project `web` alone. Said before any passkey.
    for who in ["rita", "bob"] {
        let (st, b) = w.amy("POST", MAINTAINERS, person(who)).await;
        assert_eq!(st, StatusCode::CONFLICT, "{who}: {b}");
        assert!(b.to_string().contains("no role on the org"), "{b}");
    }
    let group = w.group("deployers").await;
    let (st, b) = w.amy("POST", MAINTAINERS, person(&group)).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    let (st, b) = w.amy("POST", MAINTAINERS, person("vic")).await;
    assert_step_up(st, &b, "window");
    let said = changes(&b).join(" ");
    assert!(said.contains("`vic`") && said.contains("`prod`"), "{said}");
    w.confirms().await;
    let (st, b) = w.amy("POST", MAINTAINERS, person("vic")).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = w.amy("GET", MAINTAINERS, None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b[0]["person"]["handle"], "vic", "{b}");
    assert_eq!(b[0]["granted_by"], "amy", "{b}");

    let vic = w.h.browser_session(scoped("vic")).await;
    let (st, b) = put_rules(&w, Some(json!({})), &vic).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let hers = format!("{MAINTAINERS}/vic");
    let (st, b) = w.amy("DELETE", &hers, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    let (st, _) = put_rules(&w, Some(json!({})), &vic).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _) = w.amy("DELETE", &hers, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    for kind in [
        "environment_maintainer.granted",
        "environment_maintainer.revoked",
    ] {
        let events = w.h.events(kind).await;
        assert_eq!(events.len(), 1, "{kind}: {events:?}");
        assert_eq!(events[0].subject, "amy", "{kind}");
        assert_eq!(events[0].target.as_deref(), Some("prod"), "{kind}");
        assert_eq!(events[0].detail["person_id"], "vic", "{kind}");
    }
}
