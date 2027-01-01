//! Cloud identity API acceptance (ADR-0090): define → read → change →
//! delete, with the scope and form rules, and who may write at each
//! scope. Real Postgres (`fresh_pg`; skipped without
//! `SCARAB_TEST_DATABASE_URL`).

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::fresh_pg;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore, InMemorySecurityEvents};

const BASE: &str = "/v1/orgs/acme/cloud-identities";

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    session: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(session) = session {
        req = req.header("authorization", format!("Bearer {session}"));
    }
    let req = req
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// The API over `pg` with no login, its operations recorded in `log`.
fn open_app(
    pg: std::sync::Arc<scarab_db_postgres::PostgresDb>,
    log: std::sync::Arc<InMemorySecurityEvents>,
) -> axum::Router {
    let db = std::sync::Arc::new(InMemoryDb::new());
    let logs = std::sync::Arc::new(LogService::new(
        std::sync::Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    router(
        AppState::new(db, std::sync::Arc::new(FakeClock::new(5)), logs)
            .with_cloud_identities(pg.clone())
            .with_org_environments(pg.clone())
            .with_environment_governance(pg)
            .with_security_events(log),
    )
}

/// Kills: a PUT that lets the form or name change, a token that takes a
/// plugin, an Environment scope with no Environment, two identities of one
/// name in one scope.
#[tokio::test]
async fn define_read_change_delete_under_the_scope_and_form_rules() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let app = open_app(pg, std::sync::Arc::new(InMemorySecurityEvents::new()));
    let token = json!({"name": "deploy", "form": "token", "audience": "sts.example"});

    let (st, made) = call(&app, "POST", BASE, Some(token.clone()), None).await;
    assert_eq!(st, StatusCode::CREATED, "{made}");
    let id = made["id"].as_str().unwrap().to_string();
    assert!(id.starts_with("ci") && id.len() == 26, "{id}");
    assert_eq!(made["project"], Value::Null);

    let (st, b) = call(&app, "POST", BASE, Some(token), None).await;
    assert_eq!(st, StatusCode::CONFLICT, "one name per scope: {b}");

    let (st, b) = call(
        &app,
        "POST",
        BASE,
        Some(json!({"name": "deploy", "form": "token", "audience": "a", "environment": "prod"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "no Environment prod: {b}");

    let (st, b) = call(
        &app,
        "POST",
        BASE,
        Some(json!({"name": "other", "form": "token", "audience": "a", "plugin": "aws"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    let one = format!("{BASE}/{id}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"form": "certificate"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "the form is fixed: {b}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"name": "x", "audience": "b"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "the name is fixed: {b}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"audience": "b", "plugin": "aws"})),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "a token takes no plugin: {b}");
    let (st, b) = call(&app, "PUT", &one, Some(json!({"audience": "b"})), None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["audience"], "b");
    assert_eq!(b["id"], id.as_str(), "a change keeps the id");

    let (st, b) = call(&app, "GET", &one, None, None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["audience"], "b");
    let (st, b) = call(&app, "GET", BASE, None, None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b.as_array().unwrap().len(), 1, "{b}");

    let (st, _) = call(&app, "DELETE", &one, None, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, _) = call(&app, "GET", &one, None, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    tdb.cleanup().await;
}

/// A PUT with `If-Match` replaces only the identity whose tag it names, so of
/// two admins who opened one identity the second to save is told to reload.
/// Kills: a PUT that takes a stale tag and puts back what the first one
/// changed; a tag that leaves the targets out; a PUT that asks a client for a
/// header it did not have to send before.
#[tokio::test]
async fn a_put_with_a_stale_tag_is_refused() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let app = open_app(pg, std::sync::Arc::new(InMemorySecurityEvents::new()));
    let targets = |data: &str| json!({"web": {"audience": "w"}, "data": {"audience": data}});
    let body = json!({"name": "deploy", "form": "token", "targets": targets("wide")});
    let (st, made) = call(&app, "POST", BASE, Some(body), None).await;
    assert_eq!(st, StatusCode::CREATED, "{made}");
    let one = format!("{BASE}/{}", made["id"].as_str().unwrap());
    let put = |tag: Option<&Value>, data: &str| {
        let mut req = Request::builder()
            .method("PUT")
            .uri(&one)
            .header("content-type", "application/json");
        if let Some(tag) = tag {
            req = req.header("if-match", tag.as_str().expect("a tag"));
        }
        let body = Body::from(json!({ "targets": targets(data) }).to_string());
        let sent = app.clone().oneshot(req.body(body).unwrap());
        async move { sent.await.unwrap().status() }
    };

    let (_, opened) = call(&app, "GET", &one, None, None).await;
    assert_eq!(opened["etag"], made["etag"], "nothing changed");
    assert_eq!(put(Some(&opened["etag"]), "narrow").await, StatusCode::OK);
    assert_eq!(
        put(Some(&opened["etag"]), "wide").await,
        StatusCode::PRECONDITION_FAILED
    );
    let (_, now) = call(&app, "GET", &one, None, None).await;
    assert_eq!(now["targets"], targets("narrow"), "{now}");

    assert_eq!(put(Some(&now["etag"]), "third").await, StatusCode::OK);
    assert_eq!(put(None, "fourth").await, StatusCode::OK, "no header");
    tdb.cleanup().await;
}

/// ADR 0105: an identity's targets are read whole or refused, naming the one
/// that is wrong; two that are for the same place are refused, naming both. A
/// client that does not know of targets cannot remove them. Each change is
/// recorded with the names it added, changed and removed, and no audience.
/// Kills: a PUT from an older client that makes an identity with targets a
/// plain one; two names for one account, which a cloud's rule that pins one
/// refuses at random; a record that says "changed" and not what.
#[tokio::test]
async fn targets_are_changed_only_on_purpose_and_recorded_by_name() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let log = std::sync::Arc::new(InMemorySecurityEvents::new());
    let app = open_app(pg, log.clone());
    let a = |audience: &str| json!({ "audience": audience });
    let role = json!({ "role": "role/deploy" });
    for (body, says) in [
        (
            json!({"form": "token", "targets": {"data": a("d.example"), "web": a("w x")}}),
            &["target `web`", "audience must be"][..],
        ),
        (
            json!({"form": "token", "targets": {"Data": a("d.example")}}),
            &["`Data`"][..],
        ),
        (
            json!({"form": "token", "targets": {}}),
            &["1-32 targets"][..],
        ),
        (
            json!({"form": "token", "audience": "x", "targets": {"data": a("d.example")}}),
            &["leave `audience` and `settings` out"][..],
        ),
        (
            json!({"form": "token", "targets": {"data": a("d.example"), "web": a("d.example")}}),
            &["targets `data` and `web` have the same audience"][..],
        ),
        (
            json!({"form": "certificate", "plugin": "cloud",
                   "targets": {"data": role, "web": role}}),
            &["targets `data` and `web` have the same settings"][..],
        ),
    ] {
        let mut body = body;
        body["name"] = "deploy".into();
        let (st, b) = call(&app, "POST", BASE, Some(body.clone()), None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}: {b}");
        for part in says {
            assert!(b.to_string().contains(part), "{body}: {b}");
        }
    }

    let two = json!({"name": "deploy", "form": "token",
                     "targets": {"data": a("d.example"), "web": a("w.example")}});
    let (st, made) = call(&app, "POST", BASE, Some(two.clone()), None).await;
    assert_eq!(st, StatusCode::CREATED, "{made}");
    assert_eq!(made["targets"], two["targets"]);
    assert_eq!(made["audience"], Value::Null);
    let one = format!("{BASE}/{}", made["id"].as_str().unwrap());
    let old_client = json!({"audience": "x"});
    let (st, b) = call(&app, "PUT", &one, Some(old_client), None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("has targets (`data`, `web`)"), "{b}");

    for body in [
        json!({"targets": {"data": a("new.example"), "ops": a("o.example")}}),
        json!({"audience": "plain.example", "targets": null}),
        json!({"targets": {"data": a("d.example")}}),
    ] {
        let (st, b) = call(&app, "PUT", &one, Some(body.clone()), None).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(b["targets"], body["targets"], "{b}");
        let audience = body.get("audience").cloned().unwrap_or_default();
        assert_eq!(b["audience"], audience, "{b}");
        let (_, stored) = call(&app, "GET", &one, None, None).await;
        assert_eq!(stored, b);
    }
    let (st, _) = call(&app, "DELETE", &one, None, None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    let recorded: Vec<Value> = log
        .all()
        .into_iter()
        .filter(|e| e.kind == "op.completed")
        .map(|e| {
            assert!(!e.detail.to_string().contains(".example"), "{}", e.detail);
            let names = |key: &str| e.detail.get(key).cloned().unwrap_or(json!([]));
            json!([
                names("targets_added"),
                names("targets_changed"),
                names("targets_removed")
            ])
        })
        .collect();
    assert_eq!(
        json!(recorded),
        json!([
            [["data", "web"], [], []],
            [["ops"], ["data"], ["web"]],
            [[], [], ["data", "ops"]],
            [["data"], [], []],
            [[], [], ["data"]]
        ])
    );
    tdb.cleanup().await;
}

/// ADR 0107: the mark is set when an identity is defined for an Environment,
/// shown, and kept by a change, which may not name it. Each operation on a
/// marked identity says so in its audit record.
/// Kills: a mark on an identity of a Run with no Environment, where nobody
/// ever approves; a change that takes the mark, or drops it; a target added to
/// a marked identity with nothing in the log that says who can reach it.
#[tokio::test]
async fn a_mark_needs_an_environment_and_stays_and_is_recorded() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let log = std::sync::Arc::new(InMemorySecurityEvents::new());
    let app = open_app(pg, log.clone());
    let prod = "/v1/orgs/acme/environments/prod";
    let (st, b) = call(&app, "PUT", prod, Some(json!({})), None).await;
    assert!(st.is_success(), "{b}");

    let targets = json!({"data": {"audience": "d"}});
    let mut plan = json!({"name": "aws-plan", "form": "token", "targets": targets,
                          "usable_before_approval": true});
    let (st, b) = call(&app, "POST", BASE, Some(plan.clone()), None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("only an identity with an"), "{b}");

    plan["environment"] = json!("prod");
    let (st, made) = call(&app, "POST", BASE, Some(plan), None).await;
    assert_eq!(st, StatusCode::CREATED, "{made}");
    assert_eq!(made["usable_before_approval"], true);
    let one = format!("{BASE}/{}", made["id"].as_str().unwrap());

    let more = json!({"targets": {"data": {"audience": "d"}, "web": {"audience": "w"}}});
    let mut unmark = more.clone();
    unmark["usable_before_approval"] = json!(false);
    let (st, b) = call(&app, "PUT", &one, Some(unmark), None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("usable_before_approval"), "{b}");
    let (st, b) = call(&app, "PUT", &one, Some(more), None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["usable_before_approval"], true);

    let recorded: Vec<_> = log
        .all()
        .into_iter()
        .filter(|e| e.kind == "op.completed")
        .filter(|e| e.op.as_deref().unwrap_or("").starts_with("cloud_identity."))
        .map(|e| {
            let added = e.detail["targets_added"].clone();
            (added, e.detail["usable_before_approval"].clone())
        })
        .collect();
    assert_eq!(
        recorded,
        [
            (json!(["data"]), json!(true)),
            (json!(["web"]), json!(true))
        ]
    );
    tdb.cleanup().await;
}

/// ADR 0107: whoever confirms the change of a marked identity is told what the
/// request does not say, that Runs nobody approved reach its targets.
/// Kills: an account added to a marked identity with a passkey prompt that
/// shows a list of targets and no more.
#[tokio::test]
async fn the_passkey_prompt_for_a_change_says_the_identity_needs_no_approval() {
    use crate::step_up_harness::{assert_step_up, harness_on, owner, passkey, Backend};
    use scarab_cloud_identity::{
        CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
        CloudIdentityStore,
    };
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let wired = pg.clone();
    let h = harness_on(Backend::Memory, move |st| st.with_cloud_identities(wired));
    let acme = scarab_identity::Scope::Org("acme".into());
    h.grant("amy", acme, scarab_identity::Role::Owner).await;
    let amy = h.browser_session(owner("amy")).await;
    h.enroll(&amy, &mut passkey(), "Laptop").await;
    let form = CloudIdentityForm::Token;
    let targets = json!({ "data": { "audience": "d" }, "web": { "audience": "w" } });
    let line = "approval = NOT needed: every run of infra that Environment prod allows gets it, \
                for any of its targets (data, web), before anyone approves";
    for (seed, name, marked) in [(1, "aws-plan", true), (2, "aws-apply", false)] {
        let identity = CloudIdentity {
            usable_before_approval: marked,
            only_library: None,
            id: CloudIdentityId::from_random_bytes([seed; 24]),
            scope: scarab_secrets::SecretScope::EnvironmentProject {
                org: "acme".into(),
                project: "infra".into(),
                environment: "prod".into(),
            },
            name: CloudIdentityName::parse(name).unwrap(),
            service: CloudIdentityService::new(form, Some("d".into()), None, None).unwrap(),
            created_at: 1,
            updated_at: 1,
            created_by: "amy".into(),
        };
        assert!(pg.insert_cloud_identity(&identity).await.unwrap());
        let one = format!("{BASE}/{}", identity.id);
        let body = json!({ "targets": targets });
        let (st, b) = h.cookie("PUT", &one, Some(body), &amy).await;
        assert_step_up(st, &b, "window");
        assert_eq!(b["summary"]["changes"][0] == line, marked, "{name}: {b}");
    }
    tdb.cleanup().await;
}

/// `pam` administers Project `acme/web`, `ada` the org `acme`. `acme/web`
/// is enabled and `prod`'s own `deploy` identity exists; `acme/web` may not
/// deploy into `prod`. Installation `cloud` provides step credentials.
async fn scoped_app() -> Option<(crate::common::TestDb, axum::Router, String)> {
    use scarab_cloud_identity::{
        CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
        CloudIdentityStore,
    };
    use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
    use scarab_identity::{Binding, BindingOrigin, Principal, Role, Scope};
    use scarab_testkit::{FakeAuthenticator, InMemoryRbac, InMemorySessions, SeedRoles};
    use std::sync::Arc;

    let (tdb, pg) = fresh_pg().await?;
    use scarab_plugin::PluginStore;
    pg.install(&step_credential_plugin()).await.unwrap();
    let db = Arc::new(InMemoryDb::new());
    db.put_connection(&ForgeConnection {
        id: "gh".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "gh-token".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let web = RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    };
    db.bind_repo("gh", &web, "acme", "web").await.unwrap();
    let prod_deploy = CloudIdentity {
        usable_before_approval: false,
        only_library: None,
        id: CloudIdentityId::from_random_bytes([7; 24]),
        scope: scarab_secrets::SecretScope::OrgEnvironment {
            org: "acme".into(),
            environment: "prod".into(),
        },
        name: CloudIdentityName::parse("deploy").unwrap(),
        service: CloudIdentityService::new(
            CloudIdentityForm::Token,
            Some("sts.example".into()),
            None,
            None,
        )
        .unwrap(),
        created_at: 1,
        updated_at: 1,
        created_by: "seed".into(),
    };
    assert!(pg.insert_cloud_identity(&prod_deploy).await.unwrap());
    let scoped = |subject: &str| Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles: vec![],
    };
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("pam-code", scoped("pam"))
            .with_credential("ada-code", scoped("ada")),
    );
    let rbac = Arc::new(InMemoryRbac::new());
    for (subject, scope) in [
        (
            "pam",
            Scope::Project {
                org: "acme".into(),
                name: "web".into(),
            },
        ),
        ("ada", Scope::Org("acme".into())),
    ] {
        rbac.grant(
            &Binding {
                subject: subject.into(),
                scope,
                role: Role::Admin,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    }
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(5)), logs)
            .with_auth(auth, Arc::new(InMemorySessions::new()))
            .with_rbac(rbac)
            .with_cloud_identities(pg.clone())
            .with_secrets(Arc::new(scarab_testkit::FakeSecrets::new()))
            .with_environment_governance(Arc::new(
                scarab_testkit::InMemoryEnvironmentGovernance::new().with_environment(
                    "acme",
                    "prod",
                    scarab_project::EnvironmentProjectEligibility::Projects(Vec::new()),
                ),
            ))
            .with_plugins(
                pg,
                scarab_server::plugin::policy::PluginPolicy {
                    enabled: true,
                    namespace: "scarab-plugins".into(),
                    dev_allow_tag: false,
                    trusted_publishers: Vec::new(),
                },
            )
            .with_forge_connections(db),
    );
    Some((tdb, app, prod_deploy.id.to_string()))
}

/// What the plugins read must not show: the image, a config value, the
/// passthrough connection and the exchange request's path.
const PLUGIN_IMAGE: &str = "ghcr.io/acme/cloud-sessions@sha256:aaaa";
const PLUGIN_CONFIG_VALUE: &str = "config-value-only-org-admins-see";
const EXCHANGE_PATH: &str = "/sessions-only-org-admins-see";

/// Installation `cloud` of `acme`: it provides step credentials, with one
/// required and one optional setting.
fn step_credential_plugin() -> scarab_plugin::PluginInstallation {
    use scarab_plugin::{InstallationState, PluginInstallation, PluginManifest, RuntimeStatus};
    let manifest: PluginManifest = serde_json::from_value(json!({
        "plugin": "cloud-sessions",
        "capabilities": ["use_connection", "provide_step_credentials"],
        "connections": [{"name": "sessions", "auth_schemes": ["none"]}],
        "config_keys": ["ACCOUNT"],
        "extensions": [{
            "point": "step_credential",
            "settings": {
                "role": {"pattern": "role/[a-z0-9-]+"},
                "session_name": {"pattern": "[a-z]{2,8}", "optional": true}
            },
            "exchange": {
                "connection": "sessions",
                "requests": {
                    "create_session": {
                        "method": "POST",
                        "path": EXCHANGE_PATH,
                        "body": {"roleArn": {"setting": "role"}}
                    }
                }
            },
            "env": {"CLOUD_CREDENTIALS_URI": "credential_server_url"}
        }]
    }))
    .unwrap();
    PluginInstallation {
        id: "00000000c6".into(),
        org: "acme".into(),
        name: "cloud".into(),
        plugin: "cloud-sessions".into(),
        image: PLUGIN_IMAGE.into(),
        manifest,
        manifest_sha256: "0".repeat(64),
        source: None,
        source_connection: None,
        config: [("ACCOUNT".to_string(), PLUGIN_CONFIG_VALUE.to_string())].into(),
        state: InstallationState::Enabled,
        state_version: 0,
        runtime_status: RuntimeStatus::Pending,
        runtime_message: String::new(),
        probe_passed_at: None,
        approved_by: "amy".into(),
        approved_at: 0,
        killed_by: None,
        killed_at: None,
        storage: None,
    }
}

async fn login(app: &axum::Router, credential: &str) -> String {
    let (st, b) = call(
        app,
        "POST",
        "/v1/auth/login",
        Some(json!({ "credential": credential })),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    b["session"].as_str().unwrap().to_string()
}

/// Kills: a Project admin defining an Environment+Project identity, which
/// wins over the Environment's own in that Environment's Runs, and so
/// sending an approved deploy to an account they own; or changing or
/// deleting the Environment's identity.
#[tokio::test]
async fn a_scope_naming_an_environment_is_the_org_admins() {
    let Some((tdb, app, prod_deploy)) = scoped_app().await else {
        return;
    };
    let pam = login(&app, "pam-code").await;
    let ada = login(&app, "ada-code").await;
    let shadow = json!({
        "name": "deploy", "form": "token", "audience": "sts.example",
        "project": "web", "environment": "prod",
    });
    let (st, b) = call(&app, "POST", BASE, Some(shadow.clone()), Some(&pam)).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "Environment+Project: {b}");
    let env_only = json!({
        "name": "other", "form": "token", "audience": "a", "environment": "prod",
    });
    let (st, b) = call(&app, "POST", BASE, Some(env_only), Some(&pam)).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "Environment: {b}");
    let one = format!("{BASE}/{prod_deploy}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"audience": "x"})),
        Some(&pam),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "change: {b}");
    let (st, b) = call(&app, "DELETE", &one, None, Some(&pam)).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "delete: {b}");

    // Project scope stays the Project admin's.
    let project = json!({"name": "cache", "form": "token", "audience": "a", "project": "web"});
    let (st, b) = call(&app, "POST", BASE, Some(project), Some(&pam)).await;
    assert_eq!(st, StatusCode::CREATED, "Project scope: {b}");
    let mine = format!("{BASE}/{}", b["id"].as_str().unwrap());
    let (st, b) = call(
        &app,
        "PUT",
        &mine,
        Some(json!({"audience": "b"})),
        Some(&pam),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let (st, b) = call(&app, "DELETE", &mine, None, Some(&pam)).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");

    // The org admin defines the Environment+Project identity.
    let (st, b) = call(&app, "POST", BASE, Some(shadow), Some(&ada)).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let (st, b) = call(
        &app,
        "PUT",
        &one,
        Some(json!({"audience": "x"})),
        Some(&ada),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    tdb.cleanup().await;
}

/// Kills: a Project admin putting their own value in place of the org's for an
/// Environment, which its approved Runs then get, or taking away the one an org
/// admin gave the Project, which brings the shared one back; a repository's name
/// typed in another case that gets past the rule; and a rule so wide that it
/// takes from the Project admin what is theirs: a default, and a value for an
/// Environment that the org has none of its own for; and an org admin who is not
/// told that a repository goes on using its own value.
#[tokio::test]
async fn a_secret_in_place_of_the_orgs_for_an_environment_is_the_org_admins() {
    let Some((tdb, app, _)) = scoped_app().await else {
        return;
    };
    let pam = login(&app, "pam-code").await;
    let ada = login(&app, "ada-code").await;
    let at = |repo: Option<&str>, environment: Option<&str>, name: &str| {
        let mut body = json!({ "org": "acme", "name": name, "value": "v" });
        if let Some(repo) = repo {
            body["repo"] = json!(repo);
        }
        if let Some(environment) = environment {
            body["environment"] = json!(environment);
        }
        body
    };
    let put = |body: Value, who: &str| {
        let (app, who) = (app.clone(), who.to_string());
        async move { call(&app, "POST", "/v1/secrets", Some(body), Some(&who)).await }
    };
    let own = "/v1/secrets?org=acme&repo=web&environment=prod&name=KEY";

    // Before the org has one for prod, the Environment's value is the
    // repository's own, and the org's default does not change that. The org's
    // for prod is stored behind it, and the answer says so.
    for (body, who) in [
        (at(None, None, "KEY"), &ada),
        (at(Some("web"), Some("prod"), "KEY"), &pam),
    ] {
        let (st, b) = put(body.clone(), who).await;
        assert_eq!(st, StatusCode::NO_CONTENT, "{body}: {b}");
    }
    let (st, b) = put(at(None, Some("prod"), "KEY"), &ada).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b, json!({ "repositories_with_own": ["web"] }));
    for repo in ["web", "WEB"] {
        let (st, b) = put(at(Some(repo), Some("prod"), "KEY"), &pam).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{repo}: {b}");
        assert!(b.to_string().contains("only an org admin"), "{b}");
    }
    let (st, b) = call(&app, "DELETE", own, None, Some(&pam)).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");

    for body in [
        at(Some("web"), None, "KEY"),
        at(Some("web"), Some("prod"), "OTHER"),
    ] {
        let (st, b) = put(body.clone(), &pam).await;
        assert_eq!(st, StatusCode::NO_CONTENT, "{body}: {b}");
    }
    let (st, b) = put(at(Some("web"), Some("prod"), "KEY"), &ada).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    let (st, b) = call(&app, "DELETE", own, None, Some(&ada)).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    tdb.cleanup().await;
}

/// Kills: the identity form's plugin read held to the org admin, which
/// left a Project admin unable to define a `certificate` identity; or held
/// to nothing, which shows another Project's admin, or a Project admin
/// asking for an Environment scope, what the org runs; or showing what only
/// the org's plugin list shows (image, config, connections, exchange
/// requests).
#[tokio::test]
async fn the_plugins_read_is_for_whoever_may_write_the_identity() {
    let Some((tdb, app, _)) = scoped_app().await else {
        return;
    };
    let pam = login(&app, "pam-code").await;
    let ada = login(&app, "ada-code").await;
    let read = |q: &str| format!("{BASE}/plugins{q}");

    let (st, b) = call(&app, "GET", &read("?project=WEB"), None, Some(&pam)).await;
    assert_eq!(st, StatusCode::OK, "the Project admin, any spelling: {b}");
    assert_eq!(
        b,
        json!([{
            "name": "cloud",
            "plugin": "cloud-sessions",
            "state": "connection_not_passthrough",
            "settings": [
                {"name": "role", "pattern": "role/[a-z0-9-]+", "optional": false},
                {"name": "session_name", "pattern": "[a-z]{2,8}", "optional": true}
            ]
        }]),
        "names, state and settings only"
    );
    let text = b.to_string();
    for withheld in [
        PLUGIN_IMAGE,
        PLUGIN_CONFIG_VALUE,
        EXCHANGE_PATH,
        // The exchange connection's name as a whole JSON string; the
        // plugin's own name, `cloud-sessions`, ends in it.
        "\"sessions\"",
    ] {
        assert!(!text.contains(withheld), "{withheld} shown: {text}");
    }

    for (q, why) in [
        ("", "the Org scope"),
        ("?environment=prod", "an Environment scope"),
        (
            "?project=web&environment=prod",
            "an Environment+Project scope",
        ),
        ("?project=api", "another Project"),
    ] {
        let (st, b) = call(&app, "GET", &read(q), None, Some(&pam)).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{why}: {b}");
    }
    let (st, b) = call(&app, "GET", &read(""), None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "not signed in: {b}");

    let (st, b) = call(&app, "GET", &read("?environment=prod"), None, Some(&ada)).await;
    assert_eq!(st, StatusCode::OK, "the org admin: {b}");
    assert_eq!(b.as_array().unwrap().len(), 1, "{b}");
    tdb.cleanup().await;
}

/// The plugins read says a plugin serves by the rule Run creation, launches
/// and refreshes apply (review, flow audit 0.18.0): its exchange connection
/// bound as passthrough. Kills: a form that offers a plugin as serving while
/// every Run naming it is refused because the connection is not bound, or
/// is bound with a credential.
#[tokio::test]
async fn the_plugins_read_says_when_the_exchange_connection_is_not_passthrough() {
    use scarab_plugin::{PluginConnection, PluginConnectionAuthScheme, PluginStore};
    let Some((tdb, app, _)) = scoped_app().await else {
        return;
    };
    let pg = scarab_db_postgres::PostgresDb::with_pool(tdb.pool.clone());
    let ada = login(&app, "ada-code").await;
    let state = || async {
        let (st, b) = call(&app, "GET", &format!("{BASE}/plugins"), None, Some(&ada)).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        b[0]["state"].clone()
    };
    let bind = |auth_scheme| PluginConnection {
        installation_id: step_credential_plugin().id,
        slot: "sessions".into(),
        name: "default".into(),
        base_url: "https://sessions.example".into(),
        auth_scheme,
        credential_ref: "sessions".into(),
        ca_pem: None,
        updated_by: "ada".into(),
        updated_at: 1,
        suspended: None,
    };

    assert_eq!(
        state().await,
        json!("connection_not_passthrough"),
        "unbound"
    );
    pg.put_connection(&bind(PluginConnectionAuthScheme::Bearer))
        .await
        .unwrap();
    assert_eq!(
        state().await,
        json!("connection_not_passthrough"),
        "bound with a credential"
    );
    pg.put_connection(&bind(PluginConnectionAuthScheme::None))
        .await
        .unwrap();
    assert_eq!(state().await, json!("serving"), "bound as passthrough");
    tdb.cleanup().await;
}

/// Kills: a repository's list that asks only for the Environments its
/// Project may deploy into, so an Environment+Project identity vanished
/// from every page once the Project was made ineligible and came back,
/// unseen, when it was eligible again.
#[tokio::test]
async fn an_identity_of_an_ineligible_project_stays_listed_and_says_so() {
    let Some((tdb, app, _)) = scoped_app().await else {
        return;
    };
    let pam = login(&app, "pam-code").await;
    let ada = login(&app, "ada-code").await;
    let shadow = json!({
        "name": "deploy", "form": "token", "audience": "sts.example",
        "project": "web", "environment": "prod",
    });
    let (st, b) = call(&app, "POST", BASE, Some(shadow), Some(&ada)).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    assert_eq!(b["project_eligible"], false, "{b}");
    let own = json!({"name": "cache", "form": "token", "audience": "a", "project": "web"});
    let (st, b) = call(&app, "POST", BASE, Some(own), Some(&pam)).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    assert_eq!(b["project_eligible"], Value::Null, "a Project's own: {b}");

    let (st, b) = call(
        &app,
        "GET",
        &format!("{BASE}?project=web"),
        None,
        Some(&pam),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        b.as_array().unwrap().len(),
        1,
        "exactly the Project scope: {b}"
    );
    let (st, b) = call(
        &app,
        "GET",
        &format!("{BASE}?project=web&every_environment=true"),
        None,
        Some(&pam),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let listed: Vec<(&str, &Value)> = b
        .as_array()
        .unwrap()
        .iter()
        .map(|i| (i["name"].as_str().unwrap(), &i["project_eligible"]))
        .collect();
    assert_eq!(listed.len(), 2, "{b}");
    assert!(listed.contains(&("cache", &Value::Null)), "{b}");
    assert!(listed.contains(&("deploy", &Value::Bool(false))), "{b}");

    for q in [
        "?every_environment=true",
        "?project=web&environment=prod&every_environment=true",
    ] {
        let (st, b) = call(&app, "GET", &format!("{BASE}{q}"), None, Some(&ada)).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{q}: {b}");
    }
    tdb.cleanup().await;
}
