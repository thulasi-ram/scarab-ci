//! Scoped RBAC + tenancy (ADR-0049 C2), hermetic: runs stamped with their
//! owning tenant are readable/writable only by principals whose bindings
//! grant a role in that Org/Project (Org inherits down); cross-tenant access
//! is denied; list_runs filters to the caller's tenants; the forge import
//! seeds bindings without clobbering native decisions.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_engine::RunId;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{
    Binding, BindingOrigin, IdentityStore, Placeholder, Principal, ProviderIdentity, RbacStore,
    Role, Scope,
};
use scarab_server::config::OAuthConfig;
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeForge, InMemoryApiTokens, InMemoryDb, InMemoryIdentities,
    InMemoryObjectStore, InMemoryRbac, InMemorySessions, SeedRoles,
};

/// A principal with NO global roles — only scoped bindings decide.
fn scoped_principal(subject: &str) -> Principal {
    Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles: vec![],
    }
}

struct Harness {
    app: axum::Router,
    db: Arc<InMemoryDb>,
    rbac: Arc<InMemoryRbac>,
    identities: Arc<InMemoryIdentities>,
    forge: Arc<FakeForge>,
}

/// The login provider whose accounts ARE the GitHub forge (ADR-0069 §5) —
/// the legacy bare-id one. Never asked to exchange anything here: sign-in is
/// the `FakeAuthenticator`'s job; this only answers "which provider's
/// identities does an import from `https://api.github.com` resolve through".
fn github_provider(forge_url: Option<&str>) -> Arc<OAuthAuthenticator> {
    Arc::new(OAuthAuthenticator::new(OAuthConfig {
        client_id: "cid".into(),
        client_secret: "s".into(),
        authorize_url: "https://github.invalid/authorize".into(),
        token_url: "https://github.invalid/token".into(),
        userinfo_url: "https://github.invalid/user".into(),
        oidc_issuer: None,
        scopes: String::new(),
        owners: vec!["root".into()],
        provider_id: "default".into(),
        unqualified_ids: true,
        name: "GitHub".into(),
        forge_url: forge_url.map(String::from),
        login: true,
    }))
}

/// A forge account as an import (or a sign-in) presents it.
fn account(external_id: &str, login: &str) -> ProviderIdentity {
    ProviderIdentity {
        provider: "default".into(),
        external_id: external_id.into(),
        handle: login.into(),
        email: None,
        email_verified: false,
        display_name: None,
    }
}

fn harness() -> Harness {
    harness_with(Some("https://api.github.com"))
}

fn harness_with(forge_url: Option<&str>) -> Harness {
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(1_000));
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential(
                "root-code",
                Principal {
                    subject: "root".into(),
                    handle: String::new(),
                    display_name: None,
                    roles: vec![Role::Owner], // global bootstrap owner
                },
            )
            .with_credential("amy-code", scoped_principal("amy"))
            .with_credential("eve-code", scoped_principal("eve")),
    );
    let rbac = Arc::new(InMemoryRbac::new());
    let identities = Arc::new(InMemoryIdentities::new());
    let forge = Arc::new(FakeForge::new());
    // acme/app is served by a GitHub connection — the forge an import asks.
    futures::executor::block_on(async {
        db.put_connection(&ForgeConnection {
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
            name: "app".into(),
        };
        db.bind_repo("gh", &repo, "acme", "app").await.unwrap();
        // The scoped principals have signed in, so a native grant may name them.
        // Their ids are their handles, so the sessions above name them.
        for (id, who) in [("1", "amy"), ("2", "eve")] {
            identities.seed(who, &account(id, who));
        }
    });
    let app = router(
        AppState::new(db.clone(), clock, logs)
            .with_auth(auth, Arc::new(InMemorySessions::new()))
            .with_rbac(rbac.clone())
            .with_identities(identities.clone())
            .with_forge(forge.clone())
            .with_forge_connections(db.clone())
            .with_oauth_login(github_provider(forge_url))
            // Tokens only for the identity requests contract.
            .with_api_tokens(Arc::new(InMemoryApiTokens::new())),
    );
    Harness {
        app,
        db,
        rbac,
        identities,
        forge,
    }
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn login(app: &axum::Router, credential: &str) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "credential": credential }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    body_json(resp).await["session"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Create a run as the global owner, then stamp its tenant.
async fn seed_run(h: &Harness, root: &str, org: &str, project: &str) -> String {
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/runs")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {root}"))
                .body(Body::from(
                    serde_json::json!({
                        "pipeline": {
                            "ir_version": 1,
                            "steps": [{ "id": "b", "image": "busybox", "command": ["true"] }]
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let id = body_json(resp).await["id"].as_str().unwrap().to_string();
    h.db.set_run_tenant(&RunId(id.clone()), org, project)
        .await
        .unwrap();
    id
}

fn get(uri: &str, session: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("authorization", format!("Bearer {session}"))
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn run_reads_are_tenant_scoped_and_cross_tenant_is_denied() {
    let h = harness();
    let root = login(&h.app, "root-code").await;
    let acme_run = seed_run(&h, &root, "acme", "app").await;
    let evil_run = seed_run(&h, &root, "evil", "app").await;

    // amy is a Viewer of org acme (org role inherits to the project).
    h.rbac
        .grant(
            &Binding {
                subject: "amy".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Viewer,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    let amy = login(&h.app, "amy-code").await;

    // amy reads acme's run — and every read surface of it.
    for uri in [
        format!("/v1/runs/{acme_run}"),
        format!("/v1/runs/{acme_run}/events"),
        format!("/v1/runs/{acme_run}/logs"),
    ] {
        let resp = h.app.clone().oneshot(get(&uri, &amy)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    }

    // CROSS-TENANT DENIAL: the other org's run is forbidden for amy.
    let resp = h
        .app
        .clone()
        .oneshot(get(&format!("/v1/runs/{evil_run}"), &amy))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // eve (no bindings at all) is denied both.
    let eve = login(&h.app, "eve-code").await;
    for run in [&acme_run, &evil_run] {
        let resp = h
            .app
            .clone()
            .oneshot(get(&format!("/v1/runs/{run}"), &eve))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }

    // The global owner still sees everything.
    let resp = h
        .app
        .clone()
        .oneshot(get(&format!("/v1/runs/{evil_run}"), &root))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn list_runs_filters_to_the_callers_tenants() {
    let h = harness();
    let root = login(&h.app, "root-code").await;
    let acme_run = seed_run(&h, &root, "acme", "app").await;
    let evil_run = seed_run(&h, &root, "evil", "app").await;

    h.rbac
        .grant(
            &Binding {
                subject: "amy".into(),
                scope: Scope::Project {
                    org: "acme".into(),
                    name: "app".into(),
                },
                role: Role::Viewer,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    let amy = login(&h.app, "amy-code").await;

    let v = body_json(h.app.clone().oneshot(get("/v1/runs", &amy)).await.unwrap()).await;
    let ids: Vec<String> = v["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    assert!(
        ids.contains(&acme_run),
        "amy sees her tenant's run: {ids:?}"
    );
    assert!(
        !ids.contains(&evil_run),
        "the other tenant's run is filtered out: {ids:?}"
    );

    // The global owner sees both.
    let v = body_json(h.app.clone().oneshot(get("/v1/runs", &root)).await.unwrap()).await;
    let ids: Vec<String> = v["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&acme_run) && ids.contains(&evil_run));
}

#[tokio::test]
async fn scoped_writes_respect_role_and_tenant() {
    let h = harness();
    let root = login(&h.app, "root-code").await;
    let acme_run = seed_run(&h, &root, "acme", "app").await;
    let evil_run = seed_run(&h, &root, "evil", "app").await;

    // amy is a Member (Write) of acme.
    h.rbac
        .grant(
            &Binding {
                subject: "amy".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Member,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    let amy = login(&h.app, "amy-code").await;

    let rerun = |run: &str, session: &str| {
        Request::builder()
            .method("POST")
            .uri(format!("/v1/runs/{run}/steps/b/rerun"))
            .header("authorization", format!("Bearer {session}"))
            .body(Body::empty())
            .unwrap()
    };
    // Write inside her tenant is allowed…
    let resp = h.app.clone().oneshot(rerun(&acme_run, &amy)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    // …a cross-tenant write is forbidden.
    let resp = h.app.clone().oneshot(rerun(&evil_run, &amy)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn bindings_api_grants_lists_revokes_and_imports() {
    let h = harness();
    let root = login(&h.app, "root-code").await;

    // Native grant via the API.
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/v1/orgs/acme/bindings")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {root}"))
                .body(Body::from(
                    serde_json::json!({ "subject": "amy", "role": "member", "project": "app" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // ADR-0069: the import lists the forge's collaborators and resolves each
    // by its IMMUTABLE id. Nobody has signed in as carol or dan yet, so each
    // becomes an unclaimed Principal under the legacy provider's bare id.
    h.forge.set_collaborators(&[
        ("3003", "carol", "admin"),
        ("4004", "dan", "read"),
        ("5005", "nobody", "none"),
    ]);
    let import = |subjects: serde_json::Value| {
        Request::builder()
            .method("POST")
            .uri("/v1/repos/acme/app/bindings/import")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {root}"))
            .body(Body::from(
                serde_json::json!({ "subjects": subjects }).to_string(),
            ))
            .unwrap()
    };
    let resync = || import(serde_json::json!([]));
    let resp = h.app.clone().oneshot(resync()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let imported = body_json(resp).await;
    // Each imported person is a new Principal: a minted id, the handle
    // people read (ADR-0080).
    let id_of = |handle: &str| {
        let ids = h.identities.clone();
        let handle = handle.to_string();
        async move { ids.by_handle(&handle).await.unwrap()[0].id.clone() }
    };
    let (carol, dan_id) = (id_of("carol").await, id_of("dan").await);
    assert_eq!(
        imported,
        serde_json::json!([
            { "id": carol, "handle": "carol", "role": "admin", "project": "app", "claimed": false },
            { "id": dan_id, "handle": "dan", "role": "viewer", "project": "app", "claimed": false },
        ]),
        "no-access collaborators are not seeded"
    );
    let app_scope = Scope::Project {
        org: "acme".into(),
        name: "app".into(),
    };
    assert_eq!(
        h.rbac.role_of(&carol, &app_scope).await.unwrap(),
        Some(Role::Admin)
    );
    let dan = h.identities.principal(&dan_id).await.unwrap().unwrap();
    assert_eq!(dan.claimed_at, None, "imported, not yet signed into");
    // Signing in with THAT forge account claims it — same Principal.
    assert_eq!(
        h.identities
            .sign_in(
                &account("4004", "dan"),
                "dan",
                scarab_identity::Placeholder::Never,
                9
            )
            .await
            .unwrap()
            .id,
        dan_id
    );

    // Native revoke via the API…
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/v1/orgs/acme/bindings?subject=carol&project=app")
                .header("authorization", format!("Bearer {root}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert_eq!(h.rbac.role_of(&carol, &app_scope).await.unwrap(), None);
    // …and a re-sync does NOT resurrect the grant (native override wins).
    let resp = h.app.clone().oneshot(resync()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(h.rbac.role_of(&carol, &app_scope).await.unwrap(), None);

    // A listing that fails part-way changes NOTHING — never a partial prune.
    h.forge.fail_collaborators("page 2: 403 rate limited");
    let resp = h.app.clone().oneshot(resync()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        h.rbac.role_of(&dan_id, &app_scope).await.unwrap(),
        Some(Role::Viewer)
    );

    // dan leaves the forge: a re-sync removes the role it seeded. A FILTERED
    // import is no claim about anyone else, so it would not have.
    h.forge.set_collaborators(&[("3003", "carol", "admin")]);
    let resp = h
        .app
        .clone()
        .oneshot(import(serde_json::json!(["carol"])))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        h.rbac.role_of(&dan_id, &app_scope).await.unwrap(),
        Some(Role::Viewer),
        "a filtered import never prunes"
    );
    let resp = h.app.clone().oneshot(resync()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(h.rbac.role_of(&dan_id, &app_scope).await.unwrap(), None);
    // amy's NATIVE grant is not the forge's to remove.
    assert_eq!(
        h.rbac.role_of("amy", &app_scope).await.unwrap(),
        Some(Role::Member)
    );

    // A stranger takes over the released login `carol`: a different forge id,
    // so a different Principal — the role lands on `carol~2`, never on the
    // person whose grant was explicitly revoked as `carol`.
    h.forge.set_collaborators(&[("6006", "carol", "admin")]);
    let resp = h.app.clone().oneshot(resync()).await.unwrap();
    assert_eq!(body_json(resp).await[0]["handle"], "carol~2");
    assert_eq!(h.rbac.role_of(&carol, &app_scope).await.unwrap(), None);

    // Listing shows the live bindings.
    let v = body_json(
        h.app
            .clone()
            .oneshot(get("/v1/orgs/acme/bindings", &root))
            .await
            .unwrap(),
    )
    .await;
    let subjects: Vec<&str> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["handle"].as_str().unwrap())
        .collect();
    assert!(subjects.contains(&"amy"));
    assert!(
        !subjects.contains(&"carol"),
        "tombstoned carol is not listed"
    );
    // Each row says who wrote it: amy's grant is native, carol~2's role came
    // from the forge.
    let origin_of = |subject: &str| {
        v.as_array()
            .unwrap()
            .iter()
            .find(|b| b["handle"] == subject && b["project"] == "app")
            .map(|b| b["origin"].as_str().unwrap().to_string())
    };
    assert_eq!(origin_of("amy").as_deref(), Some("native"));
    assert_eq!(origin_of("carol~2").as_deref(), Some("import"));

    // A non-admin cannot manage bindings.
    let amy = login(&h.app, "amy-code").await;
    let resp = h
        .app
        .clone()
        .oneshot(get("/v1/orgs/acme/bindings", &amy))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

/// An import through a forge that no login provider IS refuses loudly (409)
/// instead of seeding roles nobody could ever sign into — the generic-OIDC
/// gap of ADR-0069 problem (1), made visible.
#[tokio::test]
async fn an_import_with_no_provider_for_the_forge_is_a_409() {
    let h = harness_with(None);
    h.forge.set_collaborators(&[("3003", "carol", "admin")]);
    let root = login(&h.app, "root-code").await;
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/repos/acme/app/bindings/import")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {root}"))
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let msg = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(msg.contains("SCARAB_OAUTH_FORGE_URL"), "{msg}");
    assert!(h.identities.by_handle("carol").await.unwrap().is_empty());
}

/// A scope key the bindings API does not read is 400 naming it (review
/// RT-M1). `repo` for `project` was dropped, so the grant made amy admin of
/// the whole org and the revoke removed her org-wide role; `subject` for
/// `subjects` turned a one-person import into a re-sync of everyone.
#[tokio::test]
async fn a_misnamed_scope_key_grants_revokes_and_imports_nothing() {
    let h = harness();
    let root = login(&h.app, "root-code").await;
    let send = |method: &str, uri: &str, body: Option<serde_json::Value>| {
        let b = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {root}"));
        match body {
            Some(body) => b
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
            None => b.body(Body::empty()).unwrap(),
        }
    };
    let text = |resp: axum::response::Response| async move {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    };

    let resp = h
        .app
        .clone()
        .oneshot(send(
            "PUT",
            "/v1/orgs/acme/bindings",
            Some(serde_json::json!({ "subject": "amy", "role": "admin", "repo": "app" })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let msg = text(resp).await;
    assert!(msg.contains("`repo`"), "{msg}");
    assert!(h.rbac.bindings_of("amy").await.unwrap().is_empty());

    // amy's org role, then a revoke that names `repo`.
    h.rbac
        .grant(
            &Binding {
                subject: "amy".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Viewer,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    let resp = h
        .app
        .clone()
        .oneshot(send(
            "DELETE",
            "/v1/orgs/acme/bindings?subject=amy&repo=app",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        h.rbac
            .role_of("amy", &Scope::Org("acme".into()))
            .await
            .unwrap(),
        Some(Role::Viewer)
    );

    h.forge.set_collaborators(&[("3003", "carol", "admin")]);
    let resp = h
        .app
        .clone()
        .oneshot(send(
            "POST",
            "/v1/repos/acme/app/bindings/import",
            Some(serde_json::json!({ "subject": ["dan"] })),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let msg = text(resp).await;
    assert!(msg.contains("`subject`"), "{msg}");
    assert!(h.identities.by_handle("carol").await.unwrap().is_empty());
}

/// A `_`-prefixed org holds Scarab's own records (`_forge` keeps the forge
/// credentials), not people: a role binding there is refused, as every
/// other write that names an org is (flow audit 0.14.0 L32). Before the fix
/// a global admin's PUT answered 204 and stored the binding.
#[tokio::test]
async fn a_role_binding_in_a_reserved_org_is_refused() {
    let h = harness();
    let root = login(&h.app, "root-code").await;
    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/v1/orgs/_forge/bindings")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {root}"))
                .body(Body::from(
                    serde_json::json!({ "subject": "amy", "role": "admin" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let msg = String::from_utf8_lossy(&bytes);
    assert!(msg.contains("reserved org name"), "{msg}");
    assert!(h.rbac.bindings_of("amy").await.unwrap().is_empty());
}

/// The requests Organization settings sends for role bindings and API
/// tokens, from the fixture the web UI's suite checks it sends
/// (`ui/scarab-web-ui/src/fixtures/identity-requests.json`, flow audit
/// 0.14.0 L31): each is sent in order with the UI's method, path, body and
/// content type, and answers the status the fixture names. `{token}` is the
/// id of the token the last mint made; one more is minted before the admin
/// revoke, since the own revoke ended the first.
#[tokio::test]
async fn identity_requests_contract() {
    let contract: serde_json::Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../ui/scarab-web-ui/src/fixtures/identity-requests.json"
    )))
    .unwrap();
    let h = harness();
    // The forge lists one collaborator for the import, and root holds a role
    // in the org, which a mint needs.
    h.forge.set_collaborators(&[("3003", "carol", "read")]);
    h.rbac
        .grant(
            &Binding {
                subject: "root".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Owner,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    let root = login(&h.app, "root-code").await;
    let send = |method: &str, path: &str, body: &serde_json::Value, ct: Option<&str>| {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {root}"));
        if let Some(ct) = ct {
            req = req.header("content-type", ct);
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        req.body(body).unwrap()
    };
    let mint = serde_json::json!({ "org": "acme", "name": "ci", "role": "viewer", "expires_in_days": 30, "used_by": "me" });
    let mut token = String::new();
    for case in contract["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        if name == "revoke a token as admin" {
            let resp = h
                .app
                .clone()
                .oneshot(send(
                    "POST",
                    "/v1/me/tokens",
                    &mint,
                    Some("application/json"),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::CREATED);
            token = body_json(resp).await["record"]["id"]
                .as_str()
                .unwrap()
                .to_string();
        }
        let path = case["path"].as_str().unwrap().replace("{token}", &token);
        let resp = h
            .app
            .clone()
            .oneshot(send(
                case["method"].as_str().unwrap(),
                &path,
                &case["body"],
                case["content_type"].as_str(),
            ))
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            status,
            case["status"].as_u64().unwrap() as u16,
            "{name}: {}",
            String::from_utf8_lossy(&bytes)
        );
        if name == "mint a token" {
            let minted: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            token = minted["record"]["id"].as_str().unwrap().to_string();
        }
    }
}

/// One role change over HTTP: `role: None` revokes. The status and the text
/// of the answer.
async fn change_role(
    h: &Harness,
    session: &str,
    org: &str,
    subject: &str,
    role: Option<&str>,
    project: Option<&str>,
) -> (StatusCode, String) {
    let uri = format!("/v1/orgs/{org}/bindings");
    let req = Request::builder().header("authorization", format!("Bearer {session}"));
    let req = match role {
        Some(role) => req
            .method("PUT")
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({ "subject": subject, "role": role, "project": project })
                    .to_string(),
            )),
        None => req
            .method("DELETE")
            .uri(format!("{uri}?subject={subject}"))
            .body(Body::empty()),
    };
    let resp = h.app.clone().oneshot(req.unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn org_role(h: &Harness, subject: &str) -> Option<Role> {
    h.rbac
        .role_of(subject, &Scope::Org("acme".into()))
        .await
        .unwrap()
}

/// An org Admin made herself an Owner, or took the Owner's role away, with
/// one request (git-bug 7637936). An Owner can still do all of it.
#[tokio::test]
async fn nobody_grants_changes_or_revokes_a_role_above_their_own() {
    let h = harness();
    for (subject, role) in [("eve", Role::Owner), ("amy", Role::Admin)] {
        h.rbac
            .grant(
                &Binding {
                    subject: subject.into(),
                    scope: Scope::Org("acme".into()),
                    role,
                },
                BindingOrigin::Native,
            )
            .await
            .unwrap();
    }
    let amy = login(&h.app, "amy-code").await;
    for (what, subject, role, project) in [
        ("herself Owner", "amy", Some("owner"), None),
        ("Owner of a project", "amy", Some("owner"), Some("app")),
        ("an Owner lowered", "eve", Some("viewer"), None),
        ("an Owner revoked", "eve", None, None),
    ] {
        let (status, why) = change_role(&h, &amy, "acme", subject, role, project).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{what}: {why}");
        assert!(why.contains("you act as `admin`"), "{what}: {why}");
    }
    assert_eq!(org_role(&h, "amy").await, Some(Role::Admin));
    assert_eq!(org_role(&h, "eve").await, Some(Role::Owner));

    let eve = login(&h.app, "eve-code").await;
    let (status, why) = change_role(&h, &eve, "acme", "amy", Some("owner"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{why}");
    let amy_as_owner = change_role(&h, &amy, "acme", "eve", None, None).await;
    assert_eq!(amy_as_owner.0, StatusCode::NO_CONTENT, "{}", amy_as_owner.1);
    assert_eq!(org_role(&h, "eve").await, None);
}

/// The server's own admin, who holds no role in the org, cannot take its last
/// Owner away either; once there is another Owner the change goes through.
#[tokio::test]
async fn an_org_keeps_its_last_owner() {
    let h = harness();
    let root = login(&h.app, "root-code").await;
    let (status, why) = change_role(&h, &root, "acme", "eve", Some("owner"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{why}");
    for role in [None, Some("admin")] {
        let (status, why) = change_role(&h, &root, "acme", "eve", role, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{role:?}: {why}");
        assert!(why.contains("only owner"), "{role:?}: {why}");
        assert_eq!(org_role(&h, "eve").await, Some(Role::Owner));
    }

    change_role(&h, &root, "acme", "amy", Some("owner"), None).await;
    let (status, why) = change_role(&h, &root, "acme", "eve", Some("admin"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{why}");
}

/// The web UI names a person by id. A refusal names them by handle.
#[tokio::test]
async fn a_refused_role_change_names_the_person_by_handle() {
    let h = harness();
    // Signed in, so her id is a minted one and not her handle.
    let olga = h
        .identities
        .sign_in(&account("3", "olga"), "olga", Placeholder::Never, 1)
        .await
        .unwrap()
        .id;
    let root = login(&h.app, "root-code").await;
    for (subject, role) in [(olga.as_str(), "owner"), ("amy", "admin")] {
        let (status, why) = change_role(&h, &root, "acme", subject, Some(role), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{why}");
    }
    let amy = login(&h.app, "amy-code").await;
    for (session, refused) in [(&root, StatusCode::CONFLICT), (&amy, StatusCode::FORBIDDEN)] {
        let (status, why) = change_role(&h, session, "acme", &olga, None, None).await;
        assert_eq!(status, refused, "{why}");
        assert!(why.contains("`olga` is") && !why.contains(&olga), "{why}");
    }
}

/// `ACME` is `acme` typed in another case: the role is written there, and no
/// second org appears. The caller's authority is read there too.
#[tokio::test]
async fn an_org_typed_in_another_case_is_the_known_org() {
    let h = harness();
    h.rbac
        .grant(
            &Binding {
                subject: "amy".into(),
                scope: Scope::Org("acme".into()),
                role: Role::Admin,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    let amy = login(&h.app, "amy-code").await;
    let (status, why) = change_role(&h, &amy, "ACME", "eve", Some("member"), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{why}");
    assert_eq!(org_role(&h, "eve").await, Some(Role::Member));
    assert!(h.rbac.bindings("ACME").await.unwrap().is_empty());
    assert_eq!(h.db.list_orgs().await.unwrap(), vec!["acme".to_string()]);

    for uri in ["/v1/orgs/ACME/bindings", "/v1/orgs/ACME/members/eve"] {
        let resp = h.app.clone().oneshot(get(uri, &amy)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    }
    h.forge.set_collaborators(&[("3003", "carol", "write")]);
    let import = Request::builder()
        .method("POST")
        .uri("/v1/repos/ACME/app/bindings/import")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {amy}"))
        .body(Body::from("{}"))
        .unwrap();
    let resp = h.app.clone().oneshot(import).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let imported = body_json(resp).await;
    assert_eq!(imported[0]["project"], "app", "{imported}");
    let carol = imported[0]["id"].as_str().unwrap();
    let held = h.rbac.bindings_of(carol).await.unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0].scope.org(), "acme");
    let (status, why) = change_role(&h, &amy, "ACME", "eve", None, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{why}");
    assert_eq!(org_role(&h, "eve").await, None);
}
