//! The Environments and Policies the Helm chart owns (ADR-0101), through the
//! real router on Postgres with step-up enforced: every write is refused and
//! touches no secret, and an approver the chart names who was not known
//! approves only after an admin's passkey.

use axum::http::StatusCode;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_identity::{Binding, BindingOrigin, Role, Scope};
use scarab_org_settings::OrgSettings;
use scarab_secrets::{Secret, SecretProvider, SecretScope};
use scarab_testkit::SeedRoles;
use serde_json::{json, Value};

use super::groups_api::{world, World, GITHUB};
use crate::common::seed_principal;
use crate::step_up_harness::*;

/// The server starts with acme's `prod` from the chart, `approvers` as a YAML
/// flow list, `live`, and a Policy.
async fn chart(w: &World, approvers: &str) {
    let settings = OrgSettings::parse(&format!(
        "org_settings: [{{org: acme, environments: [\
           {{name: prod, take_over: true, eligibility: {{all_projects: true}}, \
             approvers: [{approvers}], protection: {{allowed_refs: []}}}}, \
           {{name: live, approvers: [], protection: {{allowed_refs: []}}}}], \
         policies: [{{name: no-forks, checkpoint: run.create, \
           rules: [{{when: 'false', effect: deny, message: no}}]}}]}}]"
    ))
    .unwrap();
    let now = w.h.now().await;
    scarab_server::serve::boot::apply_org_settings(&w.pg, Some(&settings), "0.28.0", None, now)
        .await
        .unwrap();
}

const PROD: &str = "/v1/orgs/acme/environments/prod";

/// The names of the approvers of `prod` nobody can approve as.
fn waiting(prod: &Value) -> Vec<&str> {
    let waiting = prod["managed_by_chart"]["waiting"].as_array();
    let named = waiting.into_iter().flatten();
    named.map(|a| a["name"].as_str().unwrap()).collect()
}

/// Kills: a write path the refusal is missing on, and a cascade delete that
/// deletes the secrets before the store refuses.
#[tokio::test]
async fn nobody_changes_a_chart_item_through_the_api() {
    let Some(mut w) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let scope = SecretScope::OrgEnvironment {
        org: "acme".into(),
        environment: "prod".into(),
    };
    let secret = Secret {
        key: "DEPLOY_ROLE".into(),
        value: b"role".to_vec(),
    };
    w.secrets.put(&scope, secret).await.unwrap();
    chart(&w, "").await;
    let (st, b) = w.amy("GET", "/v1/orgs/acme/policies", None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(b[0]["managed_by_chart"]["changed_at"].is_i64(), "{b}");
    let policy = format!("/v1/orgs/acme/policies/{}", b[0]["id"].as_str().unwrap());
    let edited = json!({
        "name": "no-forks", "checkpoint": "run.create",
        "rules": [{ "when": "true", "effect": "deny", "message": "no" }],
    });
    let grant = format!("{PROD}/projects/web/privilege-grant");
    let at = |tail: &str| format!("{PROD}{tail}");
    let (_, before) = w.amy("GET", PROD, None).await;

    w.confirms().await;
    for (method, uri, body) in [
        ("PUT", PROD.to_string(), Some(json!({ "description": "x" }))),
        (
            "PUT",
            at("/eligibility"),
            Some(json!({ "all_projects": false, "projects": ["web"] })),
        ),
        (
            "PUT",
            at("/protection"),
            Some(json!({ "approvers": ["ada"], "allowed_refs": [] })),
        ),
        ("DELETE", grant, None),
        ("POST", at("/maintainers"), Some(json!({ "person": "vic" }))),
        ("DELETE", at("?cascade=true"), None),
        (
            "POST",
            "/v1/orgs/acme/environments/prod/duplicate".into(),
            Some(json!({ "name": "live" })),
        ),
        (
            "POST",
            "/v1/orgs/acme/policies".into(),
            Some(json!({ "policy": edited })),
        ),
        (
            "PUT",
            policy.clone(),
            Some(json!({ "policy": edited, "expected_version": 1 })),
        ),
        ("DELETE", format!("{policy}?expected_version=1"), None),
    ] {
        let (st, b) = w.amy(method, &uri, body).await;
        assert_eq!(st, StatusCode::CONFLICT, "{method} {uri}: {b}");
        assert!(
            b.to_string().contains("managed by configuration"),
            "{method} {uri}: {b}"
        );
    }
    let (_, after) = w.amy("GET", PROD, None).await;
    assert_eq!(after, before);
    assert!(w.secrets.get(&scope, "DEPLOY_ROLE").await.is_ok());
}

/// The chart names zoe before her first sign-in. Then a person of that name
/// signs in: nobody counts until acme's admin says with a passkey that it is
/// her, and only for the person the page showed.
#[tokio::test]
async fn an_admin_confirms_the_person_the_chart_names() {
    let Some(mut w) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    // ada is a member of acme, so she counts at once.
    let member = Binding {
        subject: "ada".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Viewer,
    };
    w.pg.grant(&member, BindingOrigin::Native).await.unwrap();
    chart(&w, "{kind: person, name: zoe}, {kind: person, name: ada}").await;
    seed_principal(&w.pg, "github", "9", "zoe").await;
    chart(&w, "{kind: person, name: zoe}, {kind: person, name: ada}").await;
    let (_, b) = w.amy("GET", PROD, None).await;
    assert_eq!(waiting(&b), ["zoe"], "{b}");
    let zoe = &b["managed_by_chart"]["waiting"][0];
    assert_eq!(zoe["why"], "not_found", "{b}");
    assert_eq!(zoe["person"]["id"], "zoe", "{b}");
    assert_eq!(b["approver_details"][0]["name"], "zoe", "{b}");
    assert_eq!(b["approver_details"][0]["size"], 0, "{b}");

    let confirm = format!("{PROD}/approvers/confirm");
    let body = |name: &str, person: &str| Some(json!({ "name": name, "person": person }));
    let vic = w.h.browser_session(scoped("vic")).await;
    let asked = w.h.cookie("POST", &confirm, body("zoe", "zoe"), &vic).await;
    assert_eq!(asked.0, StatusCode::FORBIDDEN, "{}", asked.1);
    assert!(!is_step_up(asked.0, &asked.1), "{}", asked.1);
    let (st, b) = w.amy("POST", &confirm, body("zoe", "zoe")).await;
    assert_step_up(st, &b, "window");
    let summary = b["summary"].to_string();
    assert!(
        summary.contains("zoe") && summary.contains("prod"),
        "{summary}"
    );

    w.confirms().await;
    for (name, person, status) in [
        ("zoe", "bob", StatusCode::CONFLICT),
        ("ada", "ada", StatusCode::NOT_FOUND),
        ("bob", "bob", StatusCode::NOT_FOUND),
        ("zoe", "zoe", StatusCode::OK),
        ("zoe", "zoe", StatusCode::NOT_FOUND),
    ] {
        let (st, b) = w.amy("POST", &confirm, body(name, person)).await;
        assert_eq!(st, status, "{name} as {person}: {b}");
    }
    let (_, b) = w.amy("GET", PROD, None).await;
    assert!(waiting(&b).is_empty(), "{b}");
    assert_eq!(b["protection"]["approvers"], json!(["zoe", "ada"]), "{b}");
    let events = w.h.events("chart_item.approver_confirmed").await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].subject, "amy");
    assert_eq!(events[0].detail["person_id"], "zoe");
    assert!(events[0].confirmation_id.is_some(), "{events:?}");
}

/// Renaming a group, or picking a forge team, to a name the chart names
/// makes its people approvers, so each asks for a passkey; a name nothing
/// waits for does not.
#[tokio::test]
async fn taking_a_name_the_chart_waits_for_asks_for_a_passkey() {
    let Some(mut w) = world().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    w.pg.put_connection(&ForgeConnection {
        id: "acme-gh".into(),
        kind: ForgeKind::GitHub,
        base_url: GITHUB.into(),
        credential_ref: "ref".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: Some(900),
        account_login: Some("acme".into()),
    })
    .await
    .unwrap();
    w.forge.set_team(900, 1, "acme/platform", &[("4", "ada")]);
    chart(
        &w,
        "{kind: group, name: release-managers}, {kind: forge_group, name: acme/platform}",
    )
    .await;
    let group = format!("/v1/orgs/acme/groups/{}", w.group("deployers").await);
    let rename = |to: &str| Some(json!({ "name": to }));
    let (st, b) = w.amy("PUT", &group, rename("ops")).await;
    assert_eq!(st, StatusCode::OK, "{b}");

    let teams = "/v1/orgs/acme/forge-groups";
    let team = Some(json!({ "connection": "acme-gh", "team_id": 1 }));
    let (st, b) = w.amy("PUT", &group, rename("release-managers")).await;
    assert_step_up(st, &b, "window");
    assert!(b["summary"].to_string().contains("prod"), "{b}");
    let (st, b) = w.amy("POST", teams, team.clone()).await;
    assert_step_up(st, &b, "window");
    let (_, b) = w.amy("GET", PROD, None).await;
    assert_eq!(waiting(&b), ["release-managers", "acme/platform"], "{b}");

    w.confirms().await;
    let (st, b) = w.amy("PUT", &group, rename("release-managers")).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = w.amy("POST", teams, team).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let (_, b) = w.amy("GET", PROD, None).await;
    assert!(waiting(&b).is_empty(), "{b}");
    assert_eq!(b["approver_details"][1]["size"], 1, "{b}");
}
