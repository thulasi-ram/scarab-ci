//! git-bug 6eab080: `scarab config export <org>`, the real binary against the
//! REAL server router (in process, on an ephemeral port) on a real Postgres,
//! with an org seeded through the API.
//!
//! Skips when `SCARAB_TEST_DATABASE_URL` is unset, and panics then under
//! `SCARAB_TEST_REQUIRE_PG=1`, as CI sets it.

use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::PgPool;

use scarab_db_postgres::PostgresDb;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{
    Binding, BindingOrigin, IdentityStore, LoginKind, Placeholder, Principal, ProviderIdentity,
    Role, Scope, Session, SessionStore,
};
use scarab_org_settings::OrgSettings;
use scarab_plugin::{PluginConnection, PluginConnectionAuthScheme, PluginStore};
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::serve::boot::apply_org_settings;
use scarab_server::test_support::{argocd_fetcher, manifest_sha256, ARGOCD_MANIFEST};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeSecrets, InMemoryObjectStore, InMemoryRbac, InMemorySessions,
    SeedRoles,
};

const SOURCE: &str =
    "github.com/acme/plugins//argocd/manifest.json@1111111111111111111111111111111111111111";
const T0: i64 = 1_000_000_000;

// Values that must not reach a snapshot.
const SECRET: &str = "planted-secret-value";
const CONFIG: &str = "planted-config-value";
const DESCRIPTION: &str = "planted-description";
const TARGET: &str = "planted-target-audience";
const CA: &str = "planted-ca-pem";

/// Text that a terminal shows in another order, with a character it hides.
const DISGUISED: &str = "not\u{202E}as\u{200B}shown";

struct TestDb {
    pool: PgPool,
    admin_url: String,
    dbname: String,
}

impl TestDb {
    async fn cleanup(self) {
        self.pool.close().await;
        if let Ok(admin) = PgPool::connect(&self.admin_url).await {
            let _ = sqlx::query(&format!(
                "DROP DATABASE IF EXISTS {} WITH (FORCE)",
                self.dbname
            ))
            .execute(&admin)
            .await;
            admin.close().await;
        }
    }
}

/// A throwaway database (as `validate_plugin_connections.rs`).
async fn fresh_db(name: &str) -> Option<TestDb> {
    let Ok(admin_url) = std::env::var("SCARAB_TEST_DATABASE_URL") else {
        if std::env::var("SCARAB_TEST_REQUIRE_PG").is_ok_and(|v| v == "1") {
            panic!("PG-backed test skipped but SCARAB_TEST_REQUIRE_PG=1");
        }
        eprintln!(
            "SKIPPED (PG-backed test): set SCARAB_TEST_DATABASE_URL to run — `just test` wires it up"
        );
        return None;
    };
    // The shape `deploy/test-services/env.sh` drops leftovers by.
    let dbname = format!("scarab_cli_export_{name}_test_{}_0", std::process::id());
    let admin = PgPool::connect(&admin_url).await.expect("connect admin db");
    for sql in [
        format!("DROP DATABASE IF EXISTS {dbname} WITH (FORCE)"),
        format!("CREATE DATABASE {dbname}"),
    ] {
        sqlx::query(&sql).execute(&admin).await.expect("test db");
    }
    admin.close().await;
    let (base, query) = match admin_url.split_once('?') {
        Some((b, q)) => (b, format!("?{q}")),
        None => (admin_url.as_str(), String::new()),
    };
    let head = base.rsplit_once('/').map_or(base, |(h, _)| h);
    let pool = PgPool::connect(&format!("{head}/{dbname}{query}"))
        .await
        .expect("connect test db");
    Some(TestDb {
        pool,
        admin_url,
        dbname,
    })
}

/// The Argo CD manifest with one config key.
fn manifest() -> String {
    let mut m: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    m["config_keys"] = json!(["REGION"]);
    m.to_string()
}

async fn serve(st: AppState) -> String {
    serve_app(router(st)).await
}

/// The server behind something that answers `/groups` with a 404 of its own,
/// and without the routes for `/libraries` and `/project-policies`, as an
/// older server is.
async fn serve_behind_a_proxy(st: AppState) -> String {
    use axum::extract::Request;
    use axum::http::{StatusCode, Uri};
    use axum::middleware::{from_fn, Next};
    use axum::response::IntoResponse;
    let proxy = from_fn(|mut req: Request, next: Next| async move {
        match req.uri().path() {
            "/v1/orgs/acme/groups" => {
                return (StatusCode::NOT_FOUND, "404 page not found\n").into_response()
            }
            "/v1/orgs/acme/libraries" | "/v1/orgs/acme/project-policies" => {
                *req.uri_mut() = Uri::from_static("/v1/no-such-route")
            }
            _ => {}
        }
        next.run(req).await
    });
    serve_app(
        axum::Router::new()
            .fallback_service(router(st))
            .layer(proxy),
    )
    .await
}

async fn serve_app(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Every store the export reads but forge teams, on `pg`.
fn state(pg: &Arc<PostgresDb>, secrets: &Arc<FakeSecrets>) -> AppState {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let fetcher = argocd_fetcher();
    fetcher.serve(SOURCE, &manifest());
    AppState::new(pg.clone(), Arc::new(FakeClock::new(T0)), logs)
        .with_forge_connections(pg.clone())
        .with_org_environments(pg.clone())
        .with_environment_governance(pg.clone())
        .with_policies(pg.clone())
        .with_chart_items(pg.clone())
        .with_libraries(pg.clone())
        .with_member_groups(pg.clone())
        .with_fork_run_approval(pg.clone())
        .with_leak_check_limits(pg.clone())
        .with_cloud_identities(pg.clone())
        .with_oauth_server(pg.clone(), vec![7u8; 32])
        .with_secrets(secrets.clone())
        .with_plugins(
            pg.clone(),
            PluginPolicy {
                enabled: true,
                namespace: "scarab-plugins".into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_library_fetcher(Arc::new(fetcher))
}

async fn send(server: &str, method: reqwest::Method, path: &str, body: Value) -> Value {
    let resp = reqwest::Client::new()
        .request(method.clone(), format!("{server}{path}"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert!(status.is_success(), "{method} {path} ({status}): {text}");
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

/// The org `acme`, through a server with no login (each caller is an Owner).
async fn seed(pg: &PostgresDb, server: &str) {
    use reqwest::Method;
    let post = |path: &'static str, body: Value| send(server, Method::POST, path, body);
    let put = |path: &'static str, body: Value| send(server, Method::PUT, path, body);

    let gh = ForgeConnection {
        id: "gh".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "gh-token".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    };
    ForgeConnectionStore::put_connection(pg, &gh).await.unwrap();
    pg.bind_repo(
        "gh",
        &RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        "acme",
        "web",
    )
    .await
    .unwrap();

    put(
        "/v1/orgs/acme/environments/prod",
        json!({ "description": DESCRIPTION }),
    )
    .await;
    put(
        "/v1/orgs/acme/environments/dev",
        json!({ "description": DISGUISED }),
    )
    .await;
    put(
        "/v1/orgs/acme/environments/prod/eligibility",
        json!({ "all_projects": true }),
    )
    .await;
    put(
        "/v1/orgs/acme/environments/prod/protection",
        json!({
            "approvers": ["amy"],
            "allowed_refs": ["refs/tags/*", "refs/heads/main"],
            "wait_timer_s": 60,
        }),
    )
    .await;
    put(
        "/v1/orgs/acme/environments/prod/projects/web/overlay",
        json!({ "allowed_refs": ["refs/heads/main"] }),
    )
    .await;
    let setting = |name: &str| {
        json!({ "policy": {
            "name": name,
            "checkpoint": "run.create",
            "mode": "enforce",
            "setting": { "plugins_allowed": { "installations": ["argo"] } },
        }})
    };
    post("/v1/orgs/acme/policies", setting("argo-may-run")).await;
    post(
        "/v1/orgs/acme/projects/web/policies",
        setting("web-uses-argo"),
    )
    .await;
    post("/v1/orgs/acme/groups", json!({ "name": "platform" })).await;
    post(
        "/v1/orgs/acme/cloud-identities",
        json!({ "name": "registry", "form": "token", "audience": "sts.example.com" }),
    )
    .await;
    post(
        "/v1/orgs/acme/cloud-identities",
        json!({ "name": "vault", "form": "token", "targets": { "data": { "audience": TARGET } } }),
    )
    .await;
    for environment in [None, Some("prod")] {
        post(
            "/v1/secrets",
            json!({ "org": "acme", "environment": environment, "name": "DEPLOY_TOKEN", "value": SECRET }),
        )
        .await;
    }
    let installed = post(
        "/v1/orgs/acme/plugins",
        json!({
            "name": "argo",
            "image": format!("ghcr.io/thulasi-ram/scarab-plugin-argocd@sha256:{}", "a".repeat(64)),
            "source": SOURCE,
            "manifest_sha256": manifest_sha256(&manifest()),
            "config": { "REGION": CONFIG },
        }),
    )
    .await;
    let id = installed["id"].as_str().unwrap().to_string();
    PluginStore::put_connection(
        pg,
        &PluginConnection {
            installation_id: id.clone(),
            slot: "argocd".into(),
            name: "default".into(),
            base_url: "https://argocd.example.com".into(),
            auth_scheme: PluginConnectionAuthScheme::Bearer,
            credential_ref: format!("plugin-connection-{id}-argocd-default"),
            ca_pem: Some(CA.into()),
            updated_by: "amy".into(),
            updated_at: 1,
            suspended: None,
        },
    )
    .await
    .unwrap();
}

async fn export(server: &str, token: Option<&str>, args: &[&str]) -> (i32, String, String) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args(["config", "export", "--server", server])
        .args(args)
        .env_remove("SCARAB_SERVER")
        .env_remove("SCARAB_TOKEN")
        .stdin(Stdio::null());
    if let Some(t) = token {
        c.env("SCARAB_TOKEN", t);
    }
    let Output {
        status,
        stdout,
        stderr,
    } = tokio::task::spawn_blocking(move || c.output().expect("run scarab"))
        .await
        .unwrap();
    (
        status.code().expect("an exit code"),
        String::from_utf8(stdout).unwrap(),
        String::from_utf8(stderr).unwrap(),
    )
}

fn read(yaml: &str) -> Value {
    scarab_yaml::from_str(yaml).unwrap_or_else(|e| panic!("{e:?}: {yaml}"))
}

/// The parts `not_read` lists for `reason`.
fn not_read(doc: &Value, reason: &str) -> Vec<String> {
    doc["not_read"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["reason"] == reason)
        .map(|n| n["part"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_holds_the_orgs_settings_and_says_what_it_lacks() {
    let Some(tdb) = fresh_db("snapshot").await else {
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let secrets = Arc::new(FakeSecrets::new());
    let open = serve(state(&pg, &secrets)).await;
    seed(&pg, &open).await;

    // --- everything, as an admin ---
    let (code, yaml, stderr) = export(&open, None, &["acme"]).await;
    assert_eq!(code, 0, "{stderr}{yaml}");
    let doc = read(&yaml);
    assert_eq!(doc["format"], "scarab-config-snapshot/1");
    assert_eq!(doc["complete"], true, "{yaml}");
    // This server has no forge groups, so none is missing.
    assert_eq!(not_read(&doc, "not_configured"), ["forge_groups"], "{yaml}");
    let names = |part: &str| -> Vec<&str> {
        doc[part]
            .as_array()
            .unwrap_or_else(|| panic!("no {part}: {yaml}"))
            .iter()
            .map(|v| v["name"].as_str().unwrap())
            .collect()
    };
    assert_eq!(names("environments"), ["dev", "prod"]);
    let prod = &doc["environments"][1];
    assert_eq!(prod["approvers"][0]["name"], "amy", "{yaml}");
    assert_eq!(prod["protection"]["wait_timer_s"], 60);
    assert_eq!(
        prod["protection"]["allowed_refs"],
        json!(["refs/heads/main", "refs/tags/*"])
    );
    assert_eq!(prod["description"], json!({ "withheld": true }));
    assert_eq!(doc["environment_projects"][0]["environment"], "prod");
    assert_eq!(
        doc["environment_projects"][0]["projects"][0]["project"],
        "web"
    );
    assert_eq!(names("policies"), ["argo-may-run"]);
    assert_eq!(
        doc["project_policies"][0]["policies"][0]["name"],
        "web-uses-argo"
    );
    assert_eq!(names("groups"), ["platform"]);
    assert_eq!(names("cloud_identities"), ["registry", "vault"]);
    assert_eq!(
        doc["cloud_identities"][1]["targets"],
        json!({ "data": { "withheld": true } })
    );
    assert_eq!(names("plugins"), ["argo"]);
    assert_eq!(
        doc["plugins"][0]["config"]["REGION"],
        json!({ "withheld": true })
    );
    let connection = &doc["plugin_connections"][0]["slots"][0]["connections"][0];
    assert_eq!(connection["base_url"], "https://argocd.example.com");
    assert!(
        connection["ca_pem"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"),
        "{connection}"
    );
    assert_eq!(doc["libraries"]["installations"], json!([]));
    let secret = &doc["secrets"][0];
    assert_eq!(secret["name"], "DEPLOY_TOKEN");
    assert_eq!(secret["org_default"], true);
    assert_eq!(secret["environments"], json!(["prod"]));
    for planted in [SECRET, CONFIG, DESCRIPTION, TARGET, CA] {
        assert!(!yaml.contains(planted), "`{planted}` is in {yaml}");
    }

    // --- the same settings are the same bytes, and a change shows ---
    let (_, again, _) = export(&open, None, &["acme"]).await;
    assert_eq!(yaml, again);
    let (code, all, _) = export(
        &open,
        None,
        &["acme", "--include-plugin-config", "--include-free-form"],
    )
    .await;
    assert_eq!(code, 0);
    assert!(all.contains(CONFIG) && all.contains(DESCRIPTION), "{all}");
    assert!(!all.contains(SECRET) && !all.contains(CA), "{all}");
    // What a reader cannot see is written as escapes, and reads back the same.
    assert!(all.contains(r#""not\u202Eas\u200Bshown""#), "{all}");
    assert!(!all.contains(['\u{202E}', '\u{200B}']), "{all}");
    assert_eq!(read(&all)["environments"][0]["description"], DISGUISED);

    // --- a 404 that is not the server's says nothing about the setting ---
    let proxied = serve_behind_a_proxy(state(&pg, &secrets)).await;
    let (code, yaml, stderr) = export(&proxied, None, &["acme"]).await;
    assert_eq!(code, 3, "{stderr}{yaml}");
    let doc = read(&yaml);
    assert_eq!(doc["complete"], false);
    // An older server has the Policies of Projects and not the list of them.
    assert_eq!(
        not_read(&doc, "failed"),
        ["project_policies", "groups"],
        "{yaml}"
    );
    let (code, out, stderr) = export(&proxied, None, &["acme", "--chart"]).await;
    assert_eq!((code, out.as_str()), (1, ""), "{stderr}");
    assert!(stderr.contains("older than 0.28.0"), "{stderr}");
    // The server's own two: a feature it lacks, and a route it lacks.
    assert_eq!(
        not_read(&doc, "not_configured"),
        ["forge_groups", "libraries", "library_permissions"],
        "{yaml}"
    );

    // --- an org that does not exist answers like an empty one ---
    let (code, out, stderr) = export(&open, None, &["acmee"]).await;
    assert_eq!((code, out.as_str()), (1, ""), "{stderr}");
    assert!(stderr.contains("--allow-empty"), "{stderr}");
    let (code, out, _) = export(&open, None, &["acmee", "--allow-empty"]).await;
    assert_eq!(code, 0);
    assert_eq!(read(&out)["environments"], json!([]));

    // --- a Viewer: what may not be read has no key, and the exit code says so
    let sessions = Arc::new(InMemorySessions::new());
    let rbac = Arc::new(InMemoryRbac::new());
    let login = serve(
        state(&pg, &secrets)
            .with_auth(Arc::new(FakeAuthenticator::new()), sessions.clone())
            .with_rbac(rbac.clone()),
    )
    .await;
    for (subject, scope) in [
        ("rita", Scope::Org("acme".into())),
        (
            "paul",
            Scope::Project {
                org: "acme".into(),
                name: "web".into(),
            },
        ),
    ] {
        rbac.grant(
            &Binding {
                subject: subject.into(),
                scope,
                role: Role::Viewer,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
        sessions
            .put(
                &Session {
                    id: format!("sess-{subject}"),
                    principal: Principal {
                        subject: subject.into(),
                        handle: String::new(),
                        display_name: None,
                        roles: vec![],
                    },
                    expires_at: T0 + 86_400_000,
                    csrf_hash: scarab_identity::csrf_hash("csrf"),
                    created_at: T0,
                    login_kind: LoginKind::Api,
                },
                scarab_identity::SignInVia::default(),
            )
            .await
            .unwrap();
    }
    let (code, yaml, stderr) = export(&login, Some("sess-rita"), &["acme"]).await;
    assert_eq!(code, 3, "{stderr}{yaml}");
    let doc = read(&yaml);
    assert_eq!(doc["complete"], false);
    assert_eq!(doc["environments"].as_array().unwrap().len(), 2);
    assert_eq!(doc["project_policies"].as_array().unwrap().len(), 1);
    let forbidden = not_read(&doc, "forbidden");
    for part in [
        "cloud_identities",
        "plugins",
        "plugin_connections",
        "secrets",
    ] {
        assert!(forbidden.iter().any(|p| p == part), "{part}: {yaml}");
        assert!(doc.get(part).is_none(), "{part}: {yaml}");
        assert!(stderr.contains(part), "{part}: {stderr}");
    }

    // Read on one repository is not Read on the org.
    let (code, yaml, stderr) = export(&login, Some("sess-paul"), &["acme"]).await;
    assert!(code == 1 || code == 3, "{code}: {stderr}{yaml}");
    assert!(!yaml.contains("web-uses-argo"), "{yaml}");

    // A Policy stays when its repository is unbound, and so does its place
    // in the file (git-bug 07e405d).
    pg.unbind_repo(
        "gh",
        &RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
    )
    .await
    .unwrap();
    let (code, yaml, stderr) = export(&open, None, &["acme"]).await;
    assert_eq!(code, 0, "{stderr}{yaml}");
    let doc = read(&yaml);
    assert_eq!(doc["project_policies"][0]["project"], "web", "{yaml}");
    assert_eq!(
        doc["project_policies"][0]["policies"][0]["name"],
        "web-uses-argo"
    );

    // No session at all.
    let (code, out, stderr) = export(&login, Some("sess-nobody"), &["acme"]).await;
    assert_eq!((code, out.as_str()), (1, ""), "{stderr}");
    assert!(stderr.contains("not signed in"), "{stderr}");

    tdb.cleanup().await;
}

/// `--chart` prints values that change nothing: the chart takes every item
/// over as it is, and compares as equal from then on (ADR-0101 §8). Every
/// part has a value a new item does not have, since a take-over is refused
/// over one its entry leaves out. Mutations killed: a list printed sorted; a
/// grant, a gate rule or `match` left out; the approvers by id.
#[tokio::test(flavor = "multi_thread")]
async fn values_for_the_chart_put_back_change_nothing() {
    use reqwest::Method;
    let Some(tdb) = fresh_db("chart").await else {
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let amy = pg
        .sign_in(
            &ProviderIdentity {
                provider: "github".into(),
                external_id: "1001".into(),
                handle: "amy".into(),
                email: None,
                email_verified: false,
                display_name: None,
            },
            "github:amy",
            Placeholder::Never,
            T0,
        )
        .await
        .unwrap();
    let secrets = Arc::new(FakeSecrets::new());
    // The seed's `amy` is a name nobody signed in with.
    seed(&pg, &serve(state(&pg, &secrets)).await).await;
    let server = serve(state(&pg, &secrets).with_identities(pg.clone())).await;
    let put = |path: &'static str, body: Value| send(&server, Method::PUT, path, body);
    let post = |path: &'static str, body: Value| send(&server, Method::POST, path, body);
    let group = post("/v1/orgs/acme/groups", json!({ "name": "on" })).await;
    put(
        "/v1/orgs/acme/environments/prod",
        json!({ "display_name": "Production", "description": DISGUISED }),
    )
    .await;
    put(
        "/v1/orgs/acme/environments/prod/protection",
        json!({
            "approvers": [group["id"], amy.id],
            "allowed_refs": ["refs/tags/*", "refs/heads/main"],
            "wait_timer_s": 2_592_000,
            "require_reason": true,
            "approval_gate": {
                "missing_gate_mode": "refuse",
                "required_approvals": 1,
                "added_gate_expiry_s": 3600,
                "max_approval_age_s": 7200,
                "replace_waiting_runs": "refuse",
                "self_approval": "refuse",
                "unknown_starter": "usual_approvals",
            },
        }),
    )
    .await;
    put(
        "/v1/orgs/acme/environments/dev/eligibility",
        json!({ "all_projects": false, "projects": ["web", "api-*"] }),
    )
    .await;
    let image = |c: &str| format!("sha256:{}", c.repeat(64));
    put(
        "/v1/orgs/acme/environments/prod/projects/web/privilege-grant",
        json!({
            "permit_k8s_overlay": true,
            "privileged_images": [
                { "image_digest": image("b"), "privileged": true, "capabilities": [] },
                {
                    "image_digest": image("a"),
                    "privileged": false,
                    "capabilities": ["SYS_PTRACE", "NET_ADMIN"],
                },
            ],
        }),
    )
    .await;
    post(
        "/v1/orgs/acme/policies",
        json!({ "policy": {
            "name": "no-latest-images",
            "checkpoint": "step.admit",
            "mode": "audit",
            "match": { "projects": ["web"], "environments": ["prod"] },
            "rules": [{
                "when": "step.image.endsWith(':latest')",
                "effect": "deny",
                "message": "Pin the image: it's \"latest\"",
            }],
        }}),
    )
    .await;
    // Its Policy stays, and belongs in the values.
    pg.unbind_repo(
        "gh",
        &RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
    )
    .await
    .unwrap();

    let (code, yaml, stderr) = export(&server, None, &["acme", "--chart"]).await;
    assert_eq!((code, stderr.as_str()), (0, ""), "{yaml}");
    for planted in [SECRET, CONFIG, CA, "DEPLOY_TOKEN"] {
        assert!(!yaml.contains(planted), "`{planted}` is in {yaml}");
    }

    // As the chart renders them into the server's file.
    let file = json!({ "org_settings": read(&yaml)["scarab"]["orgSettings"] });
    let values = OrgSettings::parse(&scarab_yaml::to_string(&file).unwrap()).unwrap();
    let plan = pg
        .plan_chart_items(&values, &[], T0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(plan.check_failures(), [""; 0], "{yaml}");
    // Both approvers are found again by the names the values have.
    assert_eq!(plan.waiting, []);
    let mut taken: Vec<String> = plan.taken_over.iter().map(|c| c.key.to_string()).collect();
    taken.sort();
    assert_eq!(
        taken,
        [
            "acme: Environment `dev`",
            "acme: Environment `prod`",
            "acme: Policy `argo-may-run`",
            "acme: Policy `no-latest-images`",
            "acme: Policy `web-uses-argo` of project `web`",
        ]
    );
    assert_eq!(plan.changes().count(), taken.len());
    for change in &plan.taken_over {
        assert_eq!(change.old.as_ref(), Some(&change.new), "{}", change.key);
    }

    // The chart owns them now. An export says the same, and is no change.
    apply_org_settings(&pg, Some(&values), "0.28.0", None, T0)
        .await
        .unwrap();
    let (code, again, _) = export(&server, None, &["acme", "--chart"]).await;
    assert_eq!(code, 0);
    assert_eq!(yaml, again);
    let plan = pg
        .plan_chart_items(&values, &[], T0)
        .await
        .unwrap()
        .unwrap();
    assert!(plan.is_empty(), "{plan:?}");
    // The snapshot says who owns them.
    let (code, snapshot, stderr) = export(&server, None, &["acme"]).await;
    assert_eq!(code, 0, "{stderr}");
    let snapshot = read(&snapshot);
    assert_eq!(snapshot["environments"][1]["managed_by_chart"], true);
    assert_eq!(snapshot["policies"][0]["managed_by_chart"], true);

    let (code, out, stderr) = export(&server, None, &["acmee", "--chart"]).await;
    assert_eq!((code, out.as_str()), (1, ""), "{stderr}");
    assert!(stderr.contains("--allow-empty"), "{stderr}");

    tdb.cleanup().await;
}
