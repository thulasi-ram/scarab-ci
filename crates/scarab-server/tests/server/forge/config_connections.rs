//! Feature acceptance for declarative (IaC) forge connections — ADR-0060 part D.
//!
//! The user-visible claims under test, in the ticket's own words:
//!
//!  1. **A config-declared Forgejo connection boots, resolves its credential
//!     from an env var, and is read-only via the API.** The secret store is
//!     deliberately left EMPTY: if the connection reports a healthy credential
//!     anyway, the env-override leg of the one resolution path is genuinely wired
//!     — not shadowed by a `SecretProvider` lookup that happened to succeed.
//!  2. **A connection is owned by exactly one source.** Declaring in config an id
//!     the database already owns refuses the boot instead of picking a winner,
//!     and undeclaring *releases* ownership rather than deleting a connection
//!     (Projects, Environments, secrets and RBAC hang off its repo bindings).
//!  3. **Credential resolution is one path**: deployment override →
//!     `SecretProvider`. Where both exist, the override wins, for GitHub and
//!     Forgejo alike.
//!
//! Hermetic: `InMemoryDb` doubles as the connection registry (it mirrors the
//! Postgres `owned_by_config` column), `FakeSecrets` as the secret store. The
//! YAML→specs step runs through the real config parser with an injected
//! environment, so the block under test is the one an operator would write.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use scarab_forge::{DeclaredRefusal, ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{Principal, Role};
use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};
use scarab_server::config::{connections_from_env, ConnectionSpec};
use scarab_server::forge::connections_config::{
    keep, provision, resolve_connection_credential, without_connections, CredentialOverrides,
    ProvisionError,
};
use scarab_server::{router, AppState, LogService, FORGE_CREDENTIALS_ORG};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeForge, FakeSecrets, InMemoryDb, InMemoryObjectStore,
    InMemoryRbac, InMemorySessions,
};

/// What an operator writes in Helm values / a mounted ConfigMap: a self-hosted
/// Forgejo whose token is delivered by the deployment, plus the repos it owns
/// (each binding *is* a Project, ADR-0046).
const BLOCK: &str = r#"
connections:
  - id: forgejo-main
    kind: forgejo
    base_url: https://git.example.com
    credential:
      env: FORGEJO_CI_TOKEN
    repos:
      - acme/widgets
"#;

/// The declarative block as the config gate resolves it, with the credential
/// env var supplied by the deployment.
fn specs_from_block(block: &'static str) -> Vec<ConnectionSpec> {
    connections_from_env(&move |k: &str| match k {
        "SCARAB_CONNECTIONS" => Some(block.to_string()),
        "FORGEJO_CI_TOKEN" => Some("tok-from-env".to_string()),
        _ => None,
    })
    .expect("the block is valid")
    .expect("the block has a list")
}

/// An API stack over `db`, with auth on (an Owner token) and an empty secret
/// store unless `seed` says otherwise.
async fn app(
    db: Arc<InMemoryDb>,
    overrides: CredentialOverrides,
    seeded: Option<&str>,
) -> axum::Router {
    let secrets = Arc::new(FakeSecrets::new());
    if let Some(value) = seeded {
        secrets
            .put(
                &SecretScope::Org {
                    org: FORGE_CREDENTIALS_ORG.into(),
                },
                Secret {
                    key: "forgejo-main".into(),
                    value: value.as_bytes().to_vec(),
                },
            )
            .await
            .unwrap();
    }
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let auth = Arc::new(FakeAuthenticator::new().with_credential(
        "root-code",
        Principal {
            subject: "root".into(),
            handle: String::new(),
            display_name: None,
            roles: vec![Role::Owner],
        },
    ));
    router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(0)), logs)
            .with_auth(auth, Arc::new(InMemorySessions::new()))
            .with_rbac(Arc::new(InMemoryRbac::new()))
            .with_secrets(secrets)
            .with_forge(Arc::new(FakeForge::new()))
            .with_forge_connections(db)
            .with_credential_overrides(Arc::new(overrides)),
    )
}

async fn login(app: &axum::Router) -> String {
    let res = app
        .clone()
        .oneshot(
            Request::post("/v1/auth/login")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"credential":"root-code"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    body["session"]
        .as_str()
        .expect("a session token")
        .to_string()
}

async fn list(app: &axum::Router, token: &str) -> serde_json::Value {
    let res = app
        .clone()
        .oneshot(
            Request::get("/v1/connections")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), 256 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()
}

/// `GET /v1/repos`: the Projects, each with the connection it is bound through.
async fn repos(app: &axum::Router, token: &str) -> serde_json::Value {
    let res = app
        .clone()
        .oneshot(
            Request::get("/v1/repos")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), 256 * 1024)
            .await
            .unwrap(),
    )
    .unwrap()
}

/// The ticket's acceptance criterion, end to end.
#[tokio::test]
async fn a_config_declared_forgejo_connection_is_provisioned_healthy_and_read_only() {
    let specs = specs_from_block(BLOCK);
    let db = Arc::new(InMemoryDb::new());

    let provisioned = provision(db.as_ref(), &FakeSecrets::new(), &specs)
        .await
        .unwrap();
    assert_eq!(provisioned.owned, vec!["forgejo-main".to_string()]);
    assert_eq!(
        provisioned.bound,
        vec![RepoRef {
            owner: "acme".into(),
            name: "widgets".into(),
        }]
    );

    // It is a real registry row, so every existing consumer (forge router,
    // clone-step enricher, webhook resolution) sees it with no special case.
    let resolved = db
        .resolve(&RepoRef {
            owner: "acme".into(),
            name: "widgets".into(),
        })
        .await
        .unwrap()
        .expect("the config-declared repo resolves to a Project");
    assert_eq!(resolved.connection.id, "forgejo-main");
    assert_eq!(
        (resolved.org.as_str(), resolved.project.as_str()),
        ("acme", "widgets")
    );

    // Note the empty secret store: nothing but the env override can make this
    // credential report healthy.
    let app = app(db.clone(), CredentialOverrides::from_specs(&specs), None).await;
    let token = login(&app).await;
    let body = list(&app, &token).await;
    let c = &body[0];
    assert_eq!(c["id"], "forgejo-main");
    assert_eq!(c["kind"], "forgejo");
    assert_eq!(c["base_url"], "https://git.example.com");
    // Read-only, and labelled as such.
    assert_eq!(c["managed_by_config"], true);
    // Credential health tells the truth about a config-supplied credential…
    assert_eq!(c["credential_present"], true);
    // …without ever echoing the material.
    assert!(!body.to_string().contains("tok-from-env"), "{body}");
    // No mutating affordance is offered.
    assert_eq!(c["supports_resync"], false);
    // The declared repo shows up as the Project it created, bound through
    // this connection.
    assert_eq!(c["enabled_repos"], 1);
    let projects = repos(&app, &token).await;
    assert_eq!(projects[0]["org"], "acme");
    assert_eq!(projects[0]["project"], "widgets");
    assert_eq!(projects[0]["connection_id"], "forgejo-main");

    // …and the one mutating endpoint that exists refuses it outright, rather
    // than writing a binding whose home is the config.
    let res = app
        .clone()
        .oneshot(
            Request::post("/v1/connections/forgejo-main/resync")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let msg = String::from_utf8(
        axum::body::to_bytes(res.into_body(), 64 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(msg.contains("managed by configuration"), "{msg}");
}

/// The repositories a start binds from `scarab.connections` get their
/// `on: cron` schedules indexed, as the enable API indexes those of a
/// repository it enables (review, flow audit 0.18.0). A repository the forge
/// cannot be read for is skipped and the rest are indexed.
/// Kills: a config-declared nightly Pipeline that starts no Run until
/// someone pushes to its default branch.
#[tokio::test]
async fn a_start_indexes_the_schedules_of_config_declared_repos() {
    use scarab_engine::ScheduleStore;
    use scarab_testkit::InMemorySchedules;

    const SHA: &str = "2222222222222222222222222222222222222222";
    let specs = specs_from_block(BLOCK);
    let db = Arc::new(InMemoryDb::new());
    let provisioned = provision(db.as_ref(), &FakeSecrets::new(), &specs)
        .await
        .unwrap();
    let forge = Arc::new(
        FakeForge::new()
            .with_file(
                ".scarab/nightly.yaml",
                "on: { cron: { schedule: \"0 3 * * *\" } }\n\
                 steps: [{ id: a, image: busybox, command: [\"true\"] }]\n",
            )
            .with_commit("main", SHA),
    );
    let schedules = Arc::new(InMemorySchedules::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let state = AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
        .with_forge(forge.clone())
        .with_forge_connections(db.clone())
        .with_schedules(schedules.clone());

    // A repository the start did not bind is skipped, and does not stop the
    // declared one from being indexed.
    let mut repos = vec![RepoRef {
        owner: "acme".into(),
        name: "not-bound".into(),
    }];
    repos.extend(provisioned.bound.iter().cloned());
    let indexed =
        scarab_server::schedules::index_declared_repos(&state.launch_ports(), &repos).await;
    assert_eq!(indexed, 1);
    let rows: Vec<_> = schedules
        .project_schedules("acme", "widgets")
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.pipeline, r.schedule, r.source_sha))
        .collect();
    assert_eq!(
        rows,
        vec![(
            ".scarab/nightly.yaml".to_string(),
            "0 3 * * *".to_string(),
            SHA.to_string()
        )]
    );
}

/// **Every** mutating endpoint refuses a config-owned connection — not just the
/// one that existed when part D was written.
///
/// Slices 4/5 added connection create/delete and repo bind/unbind/webhook in
/// parallel with slice 6, so each arrived without the ownership guard. That is
/// the integration hazard worth a test rather than a code review: a UI write
/// that lands on a config-owned row is either reverted by the next deploy or
/// silently diverges from the source that is authoritative for it. Read paths
/// stay open, because seeing the connection is how an admin confirms the deploy
/// took effect.
#[tokio::test]
async fn every_mutating_endpoint_refuses_a_config_owned_connection() {
    let specs = specs_from_block(BLOCK);
    let db = Arc::new(InMemoryDb::new());
    let provisioned = provision(db.as_ref(), &FakeSecrets::new(), &specs)
        .await
        .unwrap();
    assert_eq!(provisioned.owned, vec!["forgejo-main".to_string()]);
    let app = app(db.clone(), CredentialOverrides::from_specs(&specs), None).await;
    let token = login(&app).await;

    let bearer =
        |r: axum::http::request::Builder| r.header("authorization", format!("Bearer {token}"));
    // Each of these would write to a row whose contents the `connections:` block
    // owns. `available-repos` is deliberately absent: it only reads.
    let writes: Vec<(&str, Request<Body>)> = vec![
        (
            "delete connection",
            bearer(Request::delete("/v1/connections/forgejo-main"))
                .body(Body::empty())
                .unwrap(),
        ),
        (
            "bind repo",
            bearer(Request::post("/v1/connections/forgejo-main/repos"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "owner": "acme", "name": "extra" }).to_string(),
                ))
                .unwrap(),
        ),
        (
            "unbind repo",
            bearer(Request::delete(
                "/v1/connections/forgejo-main/repos/acme/widgets",
            ))
            .body(Body::empty())
            .unwrap(),
        ),
        (
            "register webhook",
            bearer(Request::post(
                "/v1/connections/forgejo-main/repos/acme/widgets/webhook",
            ))
            .body(Body::empty())
            .unwrap(),
        ),
    ];

    for (what, req) in writes {
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            res.status(),
            StatusCode::CONFLICT,
            "{what} must be refused on a config-owned connection"
        );
        let msg = String::from_utf8(
            axum::body::to_bytes(res.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        // The refusal has to say where the change belongs, or the admin is stuck.
        assert!(
            msg.contains("managed by configuration") && msg.contains("connections:"),
            "{what}: refusal must name the config block — got {msg}"
        );
    }

    // The declared binding survived every attempt above.
    let body = list(&app, &token).await;
    assert_eq!(body[0]["enabled_repos"], 1);
    assert_eq!(repos(&app, &token).await[0]["project"], "widgets");

    // And a READ of the pick-list is still allowed.
    let res = app
        .clone()
        .oneshot(
            bearer(Request::get("/v1/connections/forgejo-main/available-repos"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(
        res.status(),
        StatusCode::CONFLICT,
        "reading a config-owned connection must stay allowed"
    );
}

/// A DB-owned connection is never silently taken over: two owners is the drift
/// hazard part D exists to remove, so the boot refuses and says which is which.
#[tokio::test]
async fn declaring_a_database_owned_connection_in_config_refuses_the_boot() {
    let db = Arc::new(InMemoryDb::new());
    // As the UI (or the GitHub installation webhook) would have created it.
    db.put_connection(&ForgeConnection {
        id: "forgejo-main".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://typed-by-hand.example.com".into(),
        credential_ref: "hand-made".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();

    let err = provision(db.as_ref(), &FakeSecrets::new(), &specs_from_block(BLOCK))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ProvisionError::Refused(vec![DeclaredRefusal::OwnershipCollision {
            id: "forgejo-main".into()
        }])
    );
    let msg = err.to_string();
    assert!(msg.contains("delete it in Settings first"), "{msg}");

    // Refused BEFORE any write: the existing connection is untouched, so a
    // failed boot cannot leave a half-applied registry behind.
    let conn = db.get_connection("forgejo-main").await.unwrap().unwrap();
    assert_eq!(conn.base_url, "https://typed-by-hand.example.com");
    assert_eq!(conn.credential_ref, "hand-made");
    assert!(db.config_owned_connection_ids().await.unwrap().is_empty());
}

/// Restarts must be boring, and config must stay authoritative: re-provisioning
/// the same block is a no-op, and an edited `base_url` in config wins over the
/// row it wrote last time.
#[tokio::test]
async fn re_provisioning_is_idempotent_and_config_stays_authoritative() {
    let db = Arc::new(InMemoryDb::new());
    let specs = specs_from_block(BLOCK);
    provision(db.as_ref(), &FakeSecrets::new(), &specs)
        .await
        .unwrap();
    // Second boot: same block, no collision with the row the first boot wrote.
    let again = provision(db.as_ref(), &FakeSecrets::new(), &specs)
        .await
        .unwrap();
    assert_eq!(db.list_connections().await.unwrap().len(), 1);
    assert!(again.rehosted.is_empty(), "{again:?}");
    // The startup move registered its hook on the first host.
    let widgets = scarab_forge::RepoRef {
        owner: "acme".into(),
        name: "widgets".into(),
    };
    db.set_repo_hook("forgejo-main", &widgets, scarab_forge::RepoHook::Shared)
        .await
        .unwrap();
    db.set_repo_hook("forgejo-main", &widgets, scarab_forge::RepoHook::Own)
        .await
        .unwrap();

    // Third boot with the URL changed in config.
    let moved = specs_from_block(
        r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git2.example.com
    credential:
      env: FORGEJO_CI_TOKEN
"#,
    );
    let rehosted = provision(db.as_ref(), &FakeSecrets::new(), &moved)
        .await
        .unwrap();
    let conn = db.get_connection("forgejo-main").await.unwrap().unwrap();
    assert_eq!(conn.base_url, "https://git2.example.com");
    // Its hook is on the old host, which holds its webhook secret (flow
    // audit L32): the hook is forgotten, so the startup move registers one
    // on the new host, and the caller replaces the secret.
    assert_eq!(rehosted.rehosted, vec!["forgejo-main".to_string()]);
    assert_eq!(
        db.repo_hooks("forgejo-main").await.unwrap(),
        vec![(widgets, None)]
    );
    assert_eq!(
        db.config_owned_connection_ids().await.unwrap(),
        vec!["forgejo-main".to_string()]
    );
}

/// A block is applied whole or not at all (git-bug 1231d53): a clash on the
/// second connection leaves the first one as it was, here a move to another
/// host, whose webhook secret then still signs the old host's hooks, and a
/// connection the block no longer declares stays the config's. Every clash
/// is named at once. Mutation killed: the first connection written, or its
/// secret deleted, before the second is looked at.
#[tokio::test]
async fn a_clash_on_a_later_connection_leaves_the_earlier_ones_as_they_were() {
    let db = Arc::new(InMemoryDb::new());
    let secrets = FakeSecrets::new();
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    provision(
        db.as_ref(),
        &secrets,
        &specs_from_block(
            r#"
connections:
  - id: forgejo-main
    kind: forgejo
    base_url: https://git.example.com
    credential: { env: FORGEJO_CI_TOKEN }
    repos: [acme/widgets]
  - id: forgejo-old
    kind: forgejo
    org: acme
    base_url: https://old.example.com
    credential: { env: FORGEJO_CI_TOKEN }
"#,
        ),
    )
    .await
    .unwrap();
    // The secret the startup move made and gave the first host.
    secrets
        .put(
            &scope,
            Secret {
                key: "forgejo-main-webhook-secret".into(),
                value: b"the-first-hosts-secret".to_vec(),
            },
        )
        .await
        .unwrap();
    for id in ["forgejo-y", "forgejo-z"] {
        db.put_connection(&ForgeConnection {
            id: id.into(),
            kind: ForgeKind::Forgejo,
            base_url: "https://typed-by-hand.example.com".into(),
            credential_ref: "hand-made".into(),
            org: None,
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
    }
    let moved = r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git2.example.com
    credential: { env: FORGEJO_CI_TOKEN }
  - id: forgejo-y
    kind: forgejo
    org: acme
    base_url: https://typed-by-hand.example.com
    credential: { env: FORGEJO_CI_TOKEN }
  - id: forgejo-z
    kind: forgejo
    org: acme
    base_url: https://typed-by-hand.example.com
    credential: { env: FORGEJO_CI_TOKEN }
"#;
    let err = provision(db.as_ref(), &secrets, &specs_from_block(moved))
        .await
        .unwrap_err();
    let collision = |id: &str| DeclaredRefusal::OwnershipCollision { id: id.into() };
    assert_eq!(
        err,
        ProvisionError::Refused(vec![collision("forgejo-y"), collision("forgejo-z")])
    );
    assert_eq!(err.to_string().lines().count(), 2, "{err}");

    let main = db.get_connection("forgejo-main").await.unwrap().unwrap();
    assert_eq!(main.base_url, "https://git.example.com");
    assert_eq!(
        db.config_owned_connection_ids().await.unwrap(),
        ["forgejo-main", "forgejo-old"]
    );
    let secret = secrets.get(&scope, "forgejo-main-webhook-secret").await;
    assert_eq!(secret.unwrap().value, b"the-first-hosts-secret");
}

/// A secret store that cannot delete.
struct DeleteFails;

#[async_trait::async_trait]
impl SecretProvider for DeleteFails {
    async fn get(&self, _: &SecretScope, _: &str) -> Result<Secret, SecretError> {
        Err(SecretError::NotFound)
    }
    async fn put(&self, _: &SecretScope, _: Secret) -> Result<(), SecretError> {
        Ok(())
    }
    async fn put_if_absent(&self, _: &SecretScope, _: Secret) -> Result<bool, SecretError> {
        Ok(true)
    }
    async fn list_scoped(&self, _: &SecretScope) -> Result<Vec<String>, SecretError> {
        Ok(Vec::new())
    }
    async fn delete(&self, _: &SecretScope, _: &str) -> Result<(), SecretError> {
        Err(SecretError::Backend("the store is down".into()))
    }
}

/// A config-declared connection moved to another host gets a new webhook
/// secret even when the start fails around the write (pre-release review
/// 0.14.0 C-1): the secret the old host holds is deleted before the row
/// takes the new URL. Otherwise the next start would see no change of host,
/// and the startup move would sign the new host's hooks with it. Mutation
/// killed: the secret deleted after the block is applied.
#[tokio::test]
async fn a_moved_connection_keeps_its_old_url_until_the_old_webhook_secret_is_gone() {
    let db = Arc::new(InMemoryDb::new());
    provision(db.as_ref(), &FakeSecrets::new(), &specs_from_block(BLOCK))
        .await
        .unwrap();
    let moved = r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git2.example.com
    credential: { env: FORGEJO_CI_TOKEN }
"#;
    let err = provision(db.as_ref(), &DeleteFails, &specs_from_block(moved))
        .await
        .unwrap_err();
    assert!(matches!(err, ProvisionError::Secret { .. }), "{err}");
    let main = db.get_connection("forgejo-main").await.unwrap().unwrap();
    assert_eq!(main.base_url, "https://git.example.com");

    let secrets = FakeSecrets::new();
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    secrets
        .put(
            &scope,
            Secret {
                key: "forgejo-main-webhook-secret".into(),
                value: b"the-old-hosts-secret".to_vec(),
            },
        )
        .await
        .unwrap();
    provision(db.as_ref(), &secrets, &specs_from_block(moved))
        .await
        .unwrap();
    let gone = secrets.get(&scope, "forgejo-main-webhook-secret").await;
    assert!(
        matches!(gone, Err(scarab_secrets::SecretError::NotFound)),
        "the old host's secret is kept: {gone:?}"
    );
}

/// Undeclaring hands ownership back instead of deleting: governance hangs off
/// the repo bindings, and the operator gets an editable connection they can
/// remove deliberately.
#[tokio::test]
async fn undeclaring_a_connection_releases_ownership_without_deleting_it() {
    let db = Arc::new(InMemoryDb::new());
    provision(db.as_ref(), &FakeSecrets::new(), &specs_from_block(BLOCK))
        .await
        .unwrap();

    // Without a list nothing changes: values that lost the key look the same.
    let kept = keep(db.as_ref()).await.unwrap().kept;
    assert_eq!(kept, ["forgejo-main"]);
    assert!(without_connections(&kept)
        .unwrap()
        .contains("scarab.connections: []"));
    assert_eq!(
        db.config_owned_connection_ids().await.unwrap(),
        ["forgejo-main"]
    );

    let provisioned = provision(db.as_ref(), &FakeSecrets::new(), &[])
        .await
        .unwrap();
    assert_eq!(provisioned.released, vec!["forgejo-main".to_string()]);
    let kept = keep(db.as_ref()).await.unwrap().kept;
    assert_eq!(without_connections(&kept), None);
    assert!(db.get_connection("forgejo-main").await.unwrap().is_some());
    // The repo binding — the Project — survives.
    assert_eq!(db.repos_of("forgejo-main").await.unwrap().len(), 1);

    // And the API now offers it for editing again: exactly one owner, the DB.
    let app = app(db.clone(), CredentialOverrides::new(), Some("tok-in-store")).await;
    let token = login(&app).await;
    let body = list(&app, &token).await;
    assert_eq!(body[0]["managed_by_config"], false);
}

/// One path, one precedence: where a connection has BOTH a deployment-supplied
/// credential and a stored one, the deployment wins — the generalization of
/// `SCARAB_GITHUB_APP_PEM` overriding the DB `_forge` credential.
#[tokio::test]
async fn the_deployment_override_wins_over_the_secret_store() {
    let secrets = FakeSecrets::new();
    let conn = ForgeConnection {
        id: "forgejo-main".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://git.example.com".into(),
        credential_ref: "forgejo-main".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    };
    secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            Secret {
                key: "forgejo-main".into(),
                value: b"stale-stored-token".to_vec(),
            },
        )
        .await
        .unwrap();

    let store: Option<&dyn scarab_secrets::SecretProvider> = Some(&secrets);
    let overrides = CredentialOverrides::from_specs(&specs_from_block(BLOCK));
    let material = resolve_connection_credential(&overrides, store, &conn)
        .await
        .unwrap();
    assert_eq!(material, b"tok-from-env");

    // With no override the same call falls through to the store — the second and
    // last step of the path.
    let material = resolve_connection_credential(&CredentialOverrides::new(), store, &conn)
        .await
        .unwrap();
    assert_eq!(material, b"stale-stored-token");
}

/// The kind-wide App PEM (`SCARAB_GITHUB_APP_PEM[_FILE]`) is now just an entry in
/// the same override table — and it applies only in App mode, since in token mode
/// a PEM would be used as a bearer token and fail bafflingly.
#[tokio::test]
async fn the_github_app_pem_is_an_override_in_the_same_table() {
    let github = ForgeConnection {
        id: "gh-1".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    };
    let forgejo = ForgeConnection {
        id: "forgejo-main".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://git.example.com".into(),
        credential_ref: "forgejo-main".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    };

    let app_mode = CredentialOverrides::new().with_github_app_pem(Some("PEM".into()), true);
    assert_eq!(app_mode.material_for(&github), Some("PEM"));
    // Kind-wide means GitHub-wide, not everything-wide.
    assert_eq!(app_mode.material_for(&forgejo), None);

    let token_mode = CredentialOverrides::new().with_github_app_pem(Some("PEM".into()), false);
    assert_eq!(token_mode.material_for(&github), None);

    // A per-connection override from config beats the kind-wide PEM.
    let both = CredentialOverrides::new()
        .with_connection("gh-1", "explicit")
        .with_github_app_pem(Some("PEM".into()), true);
    assert_eq!(both.material_for(&github), Some("explicit"));
}

/// git-bug 19b0a45: config does not move a connection to another Org. Its
/// bindings would stay, so the new Org's admins would hold the old Org's
/// Projects, and could later remove them. A changed `org:` refuses the boot
/// with what to do instead, case-only changes included (`Acme` is another
/// Org than `acme`), and the row is left as it was. Before the fix the boot
/// rewrote the connection's org and kept acme's binding on it.
#[tokio::test]
async fn changing_a_config_connections_org_refuses_the_boot() {
    let db = Arc::new(InMemoryDb::new());
    provision(db.as_ref(), &FakeSecrets::new(), &specs_from_block(BLOCK))
        .await
        .unwrap();
    assert_eq!(
        db.get_connection("forgejo-main")
            .await
            .unwrap()
            .unwrap()
            .org
            .as_deref(),
        Some("acme")
    );

    for (block, to) in [
        (
            r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: globex
    base_url: https://git.example.com
    credential:
      env: FORGEJO_CI_TOKEN
"#,
            "globex",
        ),
        (
            r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: Acme
    base_url: https://git.example.com
    credential:
      env: FORGEJO_CI_TOKEN
"#,
            "Acme",
        ),
    ] {
        let err = provision(db.as_ref(), &FakeSecrets::new(), &specs_from_block(block))
            .await
            .unwrap_err();
        assert_eq!(
            err,
            ProvisionError::Refused(vec![DeclaredRefusal::OrgChanged {
                id: "forgejo-main".into(),
                from: "acme".into(),
                to: to.into(),
            }])
        );
        assert!(
            err.to_string()
                .contains("remove `forgejo-main` from the config"),
            "{err}"
        );
    }
    let conn = db.get_connection("forgejo-main").await.unwrap().unwrap();
    assert_eq!(conn.org.as_deref(), Some("acme"));
    assert_eq!(
        db.repos_of("forgejo-main").await.unwrap(),
        vec![RepoRef {
            owner: "acme".into(),
            name: "widgets".into()
        }]
    );
}

/// git-bug 19b0a45: a config-owned connection the upgrade left unassigned
/// (its bindings span owners) is not assigned by config while it holds a
/// repo of another owner: the boot is refused and names the repo.
#[tokio::test]
async fn config_does_not_assign_a_connection_holding_another_owners_repo() {
    let db = Arc::new(InMemoryDb::new());
    provision(db.as_ref(), &FakeSecrets::new(), &specs_from_block(BLOCK))
        .await
        .unwrap();
    // What the upgrade leaves: unassigned, holding a globex repo too.
    let mut conn = db.get_connection("forgejo-main").await.unwrap().unwrap();
    conn.org = None;
    db.put_connection(&conn).await.unwrap();
    let globex = RepoRef {
        owner: "globex".into(),
        name: "site".into(),
    };
    db.bind_repo("forgejo-main", &globex, "globex", "site")
        .await
        .unwrap();

    let err = provision(db.as_ref(), &FakeSecrets::new(), &specs_from_block(BLOCK))
        .await
        .unwrap_err();
    assert_eq!(
        err,
        ProvisionError::Refused(vec![DeclaredRefusal::ForeignBinding {
            id: "forgejo-main".into(),
            org: "acme".into(),
            repo: "globex/site".into(),
        }])
    );
    assert_eq!(
        db.get_connection("forgejo-main")
            .await
            .unwrap()
            .unwrap()
            .org,
        None
    );
}
