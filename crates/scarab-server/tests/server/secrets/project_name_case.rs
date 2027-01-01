//! A secret's Project is matched by its name ignoring ASCII case (owner
//! decision 2026-12-06), as overlays, grants, eligibility and Policies are
//! (flow audit B16). Real router, real Postgres (the envelope-encrypting
//! secret store), a real forge registry binding `acme/Web-API`.
//!
//! Before the fix a value stored for `web-api` was never delivered to a
//! step of `Web-API`, and a write for `WEB-API` stored a second value next
//! to it.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::common::fresh_pg;
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{ExecHandle, ExecState, Executor};
use scarab_engine::stores::*;
use scarab_engine::{Db, DeployContext, ExecError, RunId, StepId, StepRun, StepSpec, StepStatus};
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_secrets::{Secret, SecretProvider, SecretScope};
use scarab_secrets_postgres::PostgresSecrets;
use scarab_server::{router, AppState, LogService, SecretInjectingExecutor};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

/// Secrets as a Step gets them, `(name, value)`.
type Secrets = Vec<(String, Vec<u8>)>;

/// An inner executor that keeps the secrets of the last spec it launched.
#[derive(Default)]
struct CapturingExec {
    last_secrets: Mutex<Option<Secrets>>,
}

#[async_trait]
impl Executor for CapturingExec {
    async fn results_delivery_failure(&self, _: &ExecHandle) -> Result<Option<String>, ExecError> {
        Ok(None)
    }
    async fn gate_refusal(&self, _: &StepRun) -> Result<Option<String>, ExecError> {
        Ok(None)
    }

    async fn plugin_wait_refusal(&self, _: &StepRun) -> Result<Option<String>, ExecError> {
        Ok(None)
    }
    async fn check_condition(
        &self,
        _gate: &scarab_engine::StepRun,
        _condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        Ok(Default::default())
    }
    async fn infra_condition(
        &self,
        _: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        Ok(None)
    }
    async fn delete_unit_secrets(&self, _: &ExecHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn refresh_identity_tokens(
        &self,
        _step: &scarab_engine::StepRun,
        _spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, scarab_engine::ExecError> {
        Ok(scarab_engine::IdentityRefresh::Gone)
    }
    async fn log_source_state(
        &self,
        _: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, ExecError> {
        Ok(scarab_engine::LogSourceState::Gone)
    }
    async fn workspace_provisioning(
        &self,
        _: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        Ok(None)
    }
    async fn launch(&self, _: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        *self.last_secrets.lock().unwrap() = Some(spec.resolved_secrets.0.clone());
        Ok(ExecHandle("h".into()))
    }
    async fn poll(&self, _: &ExecHandle) -> Result<ExecState, ExecError> {
        Ok(ExecState::Running)
    }
    async fn cancel(&self, _: &ExecHandle) -> Result<(), ExecError> {
        Ok(())
    }
    fn unit_handle(&self, _: &StepRun) -> Option<ExecHandle> {
        None
    }
    async fn torn_down(&self, _: &ExecHandle) -> Result<bool, ExecError> {
        Ok(true)
    }
}

fn spec_with_secret() -> StepSpec {
    StepSpec {
        image: "busybox".into(),
        command: vec!["true".into()],
        env: vec![],
        secrets: vec!["TOKEN".into()],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}

struct Setup {
    _tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    secrets: Arc<PostgresSecrets>,
    app: axum::Router,
}

/// `acme/Web-API` enabled (its Project spelled as the forge reports it),
/// Environment `prod`, and the secret store on the same database.
async fn setup() -> Option<Setup> {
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
        name: "Web-API".into(),
    };
    pg.bind_repo("gh", &repo, "acme", "Web-API").await.unwrap();
    let secrets = Arc::new(PostgresSecrets::with_master(tdb.pool.clone(), [7u8; 32]));
    secrets.migrate().await.unwrap();
    let db: Arc<dyn Db> = pg.clone();
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let app = router(
        AppState::new(db, Arc::new(FakeClock::new(1_000)), logs)
            .with_org_environments(pg.clone())
            .with_environment_governance(pg.clone())
            .with_forge_connections(pg.clone())
            .with_secrets(secrets.clone()),
    );
    let (status, msg) = send(
        &app,
        "PUT",
        "/v1/orgs/acme/environments/prod",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    Some(Setup {
        _tdb: tdb,
        pg,
        secrets,
        app,
    })
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// What a step of `Web-API` in `prod` is handed for `TOKEN` at launch.
async fn delivered_to_web_api(secrets: Arc<PostgresSecrets>) -> Vec<(String, Vec<u8>)> {
    let db = Arc::new(InMemoryDb::new());
    db.set_run_deploy_context(
        &RunId("r1".into()),
        &DeployContext {
            org: "acme".into(),
            project: "Web-API".into(),
            environment: "prod".into(),
            git_ref: "refs/heads/main".into(),
            locked_out: false,
            environment_id: None,
        },
    )
    .await
    .unwrap();
    let inner = Arc::new(CapturingExec::default());
    let exec = SecretInjectingExecutor::new(
        inner.clone(),
        db.clone() as Arc<dyn Db>,
        secrets,
        Arc::new(LogService::new(Arc::new(InMemoryObjectStore::new()), db)),
    );
    let step = StepRun {
        check_lane: None,
        key: None,
        run: RunId("r1".into()),
        step: StepId("s1".into()),
        status: StepStatus::Running,
        attempts: vec![],
        needs: vec![],
        gate_kind: None,
    };
    exec.launch(&step, &spec_with_secret()).await.unwrap();
    let secrets = inner.last_secrets.lock().unwrap().clone();
    secrets.expect("the inner executor was launched")
}

async fn stored_scopes(pg: &PostgresDb) -> Vec<String> {
    sqlx::query_scalar("SELECT scope FROM secrets ORDER BY scope COLLATE \"C\"")
        .fetch_all(pg.pool_for_tests())
        .await
        .unwrap()
}

/// A value stored for `web-api` (as a server before the fix stored what
/// was typed) is delivered to a step of `Web-API`, and a write for
/// `WEB-API` through the API overwrites that one value, under the spelling
/// it was sealed with, so it still opens.
/// Kills: the exact-scope read (nothing delivered: the launch fails on a
/// missing secret), or a write that adds a second row.
#[tokio::test]
async fn a_value_stored_in_another_case_is_delivered_and_overwritten_in_place() {
    let Some(s) = setup().await else {
        return;
    };
    s.secrets
        .put(
            &SecretScope::EnvironmentProject {
                org: "acme".into(),
                project: "web-api".into(),
                environment: "prod".into(),
            },
            Secret {
                key: "TOKEN".into(),
                value: b"first".to_vec(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        delivered_to_web_api(s.secrets.clone()).await,
        [("TOKEN".to_string(), b"first".to_vec())]
    );

    let (status, msg) = send(
        &s.app,
        "POST",
        "/v1/secrets",
        Some(serde_json::json!({
            "org": "acme", "repo": "WEB-API", "environment": "prod",
            "name": "TOKEN", "value": "second",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");
    assert_eq!(stored_scopes(&s.pg).await, ["env:acme/web-api/prod"]);
    assert_eq!(
        delivered_to_web_api(s.secrets.clone()).await,
        [("TOKEN".to_string(), b"second".to_vec())]
    );

    // Listed and deleted through any spelling.
    let (status, listed) = send(
        &s.app,
        "GET",
        "/v1/secrets?org=acme&repo=web-API&environment=prod",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert!(listed.contains("TOKEN"), "{listed}");
    let (status, msg) = send(
        &s.app,
        "DELETE",
        "/v1/secrets?org=acme&repo=Web-API&environment=prod&name=TOKEN",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");
    assert!(stored_scopes(&s.pg).await.is_empty());
}

/// A new value typed for `web-api` is stored as the Project is spelled
/// and delivered; a repository the org has no Project for is refused,
/// naming it, and nothing is stored.
/// Kills: storing the typed spelling (the org's list would show a
/// repository that does not exist), or a write for no Project that
/// answers 204 and is never read.
#[tokio::test]
async fn a_new_value_is_stored_as_the_project_is_spelled_and_no_project_is_refused() {
    let Some(s) = setup().await else {
        return;
    };
    let (status, msg) = send(
        &s.app,
        "POST",
        "/v1/secrets",
        Some(serde_json::json!({
            "org": "acme", "repo": "web-api", "name": "TOKEN", "value": "repo-default",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{msg}");
    assert_eq!(stored_scopes(&s.pg).await, ["repo:acme/Web-API"]);
    assert_eq!(
        delivered_to_web_api(s.secrets.clone()).await,
        [("TOKEN".to_string(), b"repo-default".to_vec())]
    );

    let (status, msg) = send(
        &s.app,
        "POST",
        "/v1/secrets",
        Some(serde_json::json!({
            "org": "acme", "repo": "web-ap", "name": "TOKEN", "value": "typo",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{msg}");
    assert!(msg.contains("web-ap"), "{msg}");
    assert_eq!(stored_scopes(&s.pg).await, ["repo:acme/Web-API"]);
}

/// The org's secret list names a repository that sets its own value as
/// the registry spells it, whatever spelling the value is stored under.
/// Kills: listing the stored spelling (`web-api`, a repository the org's
/// Repositories page does not show).
#[tokio::test]
async fn the_org_list_names_the_repository_as_it_is_spelled() {
    let Some(s) = setup().await else {
        return;
    };
    s.secrets
        .put(
            &SecretScope::Repo {
                org: "acme".into(),
                repo: "web-api".into(),
            },
            Secret {
                key: "TOKEN".into(),
                value: b"own".to_vec(),
            },
        )
        .await
        .unwrap();
    let (status, msg) = send(
        &s.app,
        "POST",
        "/v1/secrets",
        Some(serde_json::json!({ "org": "acme", "name": "TOKEN", "value": "org" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{msg}");
    let stored: serde_json::Value = serde_json::from_str(&msg).unwrap();
    assert_eq!(
        stored,
        serde_json::json!({ "repositories_with_own": ["Web-API"] })
    );
    let (status, body) = send(&s.app, "GET", "/v1/orgs/acme/secrets/matrix", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["keys"][0]["repos_with_own"][""],
        serde_json::json!(["Web-API"]),
        "{body}"
    );
}

/// The secrets left under an Environment that no longer exists name a
/// repository as the registry spells it, whatever spellings its values are
/// stored under; a repository that is no Project keeps the stored spelling
/// first in byte order, and the list is sorted by the names it shows.
/// Kills: listing the stored spelling first in byte order (`WEB-API`, a
/// repository the org's Repositories page does not show), or keeping the
/// store's order after naming them (`Web-API` before `WEC`).
#[tokio::test]
async fn the_orphaned_list_names_the_repository_as_it_is_spelled() {
    let Some(s) = setup().await else {
        return;
    };
    for (project, key) in [
        ("web-api", "TOKEN"),
        ("WEB-API", "OTHER"),
        ("WEC", "X"),
        ("zeta", "B"),
        ("Zeta", "A"),
    ] {
        s.secrets
            .put(
                &SecretScope::EnvironmentProject {
                    org: "acme".into(),
                    project: project.into(),
                    environment: "staging".into(),
                },
                Secret {
                    key: key.into(),
                    value: b"left".to_vec(),
                },
            )
            .await
            .unwrap();
    }
    let (status, body) = send(&s.app, "GET", "/v1/orgs/acme/secrets/orphaned", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body,
        serde_json::json!([
            { "environment": "staging", "project": "WEC", "keys": ["X"] },
            { "environment": "staging", "project": "Web-API", "keys": ["OTHER", "TOKEN"] },
            { "environment": "staging", "project": "Zeta", "keys": ["A", "B"] },
        ])
    );
}

/// An Environment's delete, refused while a Project holds secrets in it,
/// and a new Environment refused while secrets of an earlier one of its
/// name are left, both name the repository as the registry spells it.
/// Kills: naming the stored spelling first in byte order (`WEB-API`).
#[tokio::test]
async fn the_environment_refusals_name_the_repository_as_it_is_spelled() {
    let Some(s) = setup().await else {
        return;
    };
    for (project, environment, key) in [
        ("web-api", "prod", "TOKEN"),
        ("WEB-API", "prod", "OTHER"),
        ("WEB-API", "staging", "LEFT"),
    ] {
        s.secrets
            .put(
                &SecretScope::EnvironmentProject {
                    org: "acme".into(),
                    project: project.into(),
                    environment: environment.into(),
                },
                Secret {
                    key: key.into(),
                    value: b"held".to_vec(),
                },
            )
            .await
            .unwrap();
    }

    let (status, body) = send(&s.app, "DELETE", "/v1/orgs/acme/environments/prod", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        body["secrets"],
        serde_json::json!([{ "project": "Web-API", "keys": ["OTHER", "TOKEN"] }]),
        "{body}"
    );

    let (status, body) = send(
        &s.app,
        "PUT",
        "/v1/orgs/acme/environments/staging",
        Some(serde_json::json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("(projects: Web-API)"), "{body}");
}

/// A Duplicate of an Environment copies a Project's values stored under
/// another spelling of its name to the new Environment under the
/// repository's spelling, and the copies open and are delivered.
/// Kills: copying under the store's spelling first in byte order
/// (`WEB-API`), which the org's pages would show as another repository.
#[tokio::test]
async fn a_duplicate_writes_the_copies_under_the_repositorys_spelling() {
    let Some(s) = setup().await else {
        return;
    };
    for (project, key) in [("web-api", "TOKEN"), ("WEB-API", "OTHER")] {
        s.secrets
            .put(
                &SecretScope::EnvironmentProject {
                    org: "acme".into(),
                    project: project.into(),
                    environment: "prod".into(),
                },
                Secret {
                    key: key.into(),
                    value: format!("{project}-value").into_bytes(),
                },
            )
            .await
            .unwrap();
    }
    let (status, body) = send(
        &s.app,
        "POST",
        "/v1/orgs/acme/environments/prod/duplicate",
        Some(serde_json::json!({ "name": "prod2" })),
    )
    .await;
    assert!(status.is_success(), "{status} {body}");
    let copies: Vec<String> = stored_scopes(&s.pg)
        .await
        .into_iter()
        .filter(|scope| scope.ends_with("/prod2"))
        .collect();
    assert_eq!(copies, ["env:acme/Web-API/prod2"; 2]);
    let token = s
        .secrets
        .get(
            &SecretScope::EnvironmentProject {
                org: "acme".into(),
                project: "Web-API".into(),
                environment: "prod2".into(),
            },
            "TOKEN",
        )
        .await
        .unwrap();
    assert_eq!(token.value, b"web-api-value");
}

/// A request as `s` that confirms with `key` when the step-up guard asks.
async fn stepped(
    h: &crate::step_up_harness::Harness,
    s: &crate::step_up_harness::Sess,
    key: &mut scarab_webauthn::soft::SoftPasskey,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let (st, answer) = h.cookie(method, uri, body.clone(), s).await;
    if !crate::step_up_harness::is_step_up(st, &answer) {
        return (st, answer);
    }
    let (st, conf) = h.answer(s, key, &answer["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    h.cookie(method, uri, body, s).await
}

/// With authorization enforced, a role on `web-api` is a role on `Web-API`
/// (flow audit 0.14.0 M7): its holder writes, lists, reads the matrix of
/// and deletes `Web-API`'s values under either spelling, as `Web-API`'s
/// own admin does. A role on another Project reaches none of them.
/// Kills: a role binding matched by the exact name, and authorizing on a
/// Project other than the one the value is stored under.
#[tokio::test]
async fn a_role_on_another_spelling_reaches_the_projects_secrets() {
    use crate::step_up_harness::*;
    use scarab_identity::{Role, Scope};

    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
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
        name: "Web-API".into(),
    };
    pg.bind_repo("gh", &repo, "acme", "Web-API").await.unwrap();
    let secrets = Arc::new(PostgresSecrets::with_master(tdb.pool.clone(), [7u8; 32]));
    secrets.migrate().await.unwrap();
    let (store, connections, governance) = (secrets.clone(), pg.clone(), pg.clone());
    let h = harness_on(Backend::Pg(pg.clone()), move |st| {
        st.with_secrets(store)
            .with_forge_connections(connections)
            .with_environment_governance(governance)
    });
    let project = |name: &str| Scope::Project {
        org: "acme".into(),
        name: name.into(),
    };
    h.grant("pat", project("Web-API"), Role::Admin).await;
    h.grant("xavier", project("web-api"), Role::Admin).await;
    h.grant("olga", project("Mobile"), Role::Admin).await;
    let pat = h.browser_session(scoped("pat")).await;
    let mut pat_key = passkey();
    h.enroll(&pat, &mut pat_key, "pat's key").await;
    let xavier = h.browser_session(scoped("xavier")).await;
    let mut xavier_key = passkey();
    h.enroll(&xavier, &mut xavier_key, "xavier's key").await;
    let olga = h.browser_session(scoped("olga")).await;
    let mut olga_key = passkey();
    h.enroll(&olga, &mut olga_key, "olga's key").await;

    let write = |repo: &str, value: &str| serde_json::json!({ "org": "acme", "repo": repo, "name": "TOKEN", "value": value });
    let (st, b) = stepped(
        &h,
        &pat,
        &mut pat_key,
        "POST",
        "/v1/secrets",
        Some(write("Web-API", "pat's")),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    // Its own admin writes it under any spelling.
    let (st, b) = stepped(
        &h,
        &pat,
        &mut pat_key,
        "POST",
        "/v1/secrets",
        Some(write("web-api", "pat's")),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");

    let (st, b) = stepped(
        &h,
        &xavier,
        &mut xavier_key,
        "POST",
        "/v1/secrets",
        Some(write("web-api", "xavier's")),
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    for uri in [
        "/v1/secrets?org=acme&repo=web-api",
        "/v1/repos/acme/web-api/secrets/matrix",
    ] {
        let (st, b) = h.cookie("GET", uri, None, &xavier).await;
        assert_eq!(st, StatusCode::OK, "{uri}: {b}");
        let (st, b) = h.cookie("GET", uri, None, &olga).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{uri}: {b}");
    }
    for repo in ["Web-API", "web-api"] {
        let (st, b) = stepped(
            &h,
            &olga,
            &mut olga_key,
            "POST",
            "/v1/secrets",
            Some(write(repo, "olga's")),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{repo}: {b}");
    }

    let kept = secrets
        .get(
            &SecretScope::Repo {
                org: "acme".into(),
                repo: "Web-API".into(),
            },
            "TOKEN",
        )
        .await
        .unwrap();
    assert_eq!(kept.value, b"xavier's");
    let (st, b) = stepped(
        &h,
        &xavier,
        &mut xavier_key,
        "DELETE",
        "/v1/secrets?org=acme&repo=web-api&name=TOKEN",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    tdb.cleanup().await;
}
