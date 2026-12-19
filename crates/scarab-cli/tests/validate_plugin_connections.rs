//! ADR 0097 s8: `scarab validate --server` prints each plugin gate's chosen
//! connection as the server resolved it, and a name the slot does not hold
//! is a deny that lists the names it has, exit 1.
//!
//! The real `scarab` binary against the REAL server router (in process, on
//! an ephemeral port), with a real Postgres run and plugin store: the
//! plugin is installed through the API from a manifest whose `argocd` and
//! `grafana` slots declare `multiple`, and `argocd` holds `default` and `qa`.
//! Skips when `SCARAB_TEST_DATABASE_URL` is unset, and panics then under
//! `SCARAB_TEST_REQUIRE_PG=1`, as CI sets it.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};
use sqlx::PgPool;

use scarab_db_postgres::PostgresDb;
use scarab_plugin::{PluginConnection, PluginConnectionAuthScheme, PluginStore};
use scarab_policy::policy::Policy;
use scarab_policy::store::{NewPolicy, PolicyScope, PolicyStore};
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::test_support::{argocd_fetcher, manifest_sha256, ARGOCD_MANIFEST};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryObjectStore, InMemoryPolicies};

const REPO: &str = "ghcr.io/thulasi-ram/scarab-plugin-argocd";
const SOURCE: &str =
    "github.com/acme/plugins//argocd-multi/manifest.json@1111111111111111111111111111111111111111";

// ---------------------------------------------------------------------------
// A throwaway Postgres database (as the server tests' `fresh_db`)
// ---------------------------------------------------------------------------

static COUNTER: AtomicU32 = AtomicU32::new(0);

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

async fn fresh_db() -> Option<TestDb> {
    let Ok(admin_url) = std::env::var("SCARAB_TEST_DATABASE_URL") else {
        if std::env::var("SCARAB_TEST_REQUIRE_PG").is_ok_and(|v| v == "1") {
            panic!("PG-backed test skipped but SCARAB_TEST_REQUIRE_PG=1");
        }
        eprintln!(
            "SKIPPED (PG-backed test): set SCARAB_TEST_DATABASE_URL to run — `just test` wires it up"
        );
        return None;
    };
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dbname = format!("scarab_cli_test_{}_{}", std::process::id(), n);
    let admin = PgPool::connect(&admin_url).await.expect("connect admin db");
    sqlx::query(&format!("DROP DATABASE IF EXISTS {dbname} WITH (FORCE)"))
        .execute(&admin)
        .await
        .expect("drop stale test db");
    sqlx::query(&format!("CREATE DATABASE {dbname}"))
        .execute(&admin)
        .await
        .expect("create test db");
    admin.close().await;
    let url = swap_db(&admin_url, &dbname);
    let pool = PgPool::connect(&url).await.expect("connect test db");
    Some(TestDb {
        pool,
        admin_url,
        dbname,
    })
}

/// `url` with its database name replaced by `db`, query string kept.
fn swap_db(url: &str, db: &str) -> String {
    let (base, query) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (url, None),
    };
    let head = base.rsplit_once('/').map_or(base, |(h, _)| h);
    match query {
        Some(q) => format!("{head}/{db}?{q}"),
        None => format!("{head}/{db}"),
    }
}

// ---------------------------------------------------------------------------
// The server
// ---------------------------------------------------------------------------

/// The Argo CD manifest with `multiple` on `argocd` and a second `multiple`
/// slot `grafana` with the same read rules.
fn multi_manifest() -> String {
    let mut m: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    let slots = m["connections"].as_array_mut().unwrap();
    slots[0]["multiple"] = json!(true);
    let mut grafana = slots[0].clone();
    grafana["name"] = json!("grafana");
    slots.push(grafana);
    m.to_string()
}

/// The real router on `pg`, with no login (a dev server treats every caller
/// as Owner), an enforced org Policy listing installation `argo` in
/// `plugins_allowed`, and the plugin `argo` installed from
/// [`multi_manifest`] with `argocd` holding `default` and `qa`.
async fn serve(pg: Arc<PostgresDb>) -> String {
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        pg.clone(),
    ));
    let policies = Arc::new(InMemoryPolicies::new());
    let body = Policy::from_json(json!({
        "name": "argo-may-run",
        "checkpoint": "run.create",
        "mode": "enforce",
        "setting": { "plugins_allowed": { "installations": ["argo"] } }
    }))
    .unwrap();
    policies
        .create(&NewPolicy {
            id: "pol-1".into(),
            scope: PolicyScope::Org { org: "acme".into() },
            body,
            author: "amy".into(),
            reason: "test".into(),
            at: 1,
            source: None,
            step_up_ref: None,
        })
        .await
        .unwrap();
    let fetcher = argocd_fetcher();
    fetcher.serve(SOURCE, &multi_manifest());
    let st = AppState::new(pg.clone(), Arc::new(FakeClock::new(1_000_000_000)), logs)
        .with_policies(policies)
        .with_plugins(
            pg.clone(),
            PluginPolicy {
                enabled: true,
                namespace: "scarab-plugins".into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_library_fetcher(Arc::new(fetcher));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(st);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = format!("http://{addr}");

    let resp = reqwest::Client::new()
        .post(format!("{server}/v1/orgs/acme/plugins"))
        .json(&json!({
            "name": "argo",
            "image": format!("{REPO}@sha256:{}", "a".repeat(64)),
            "source": SOURCE,
            "manifest_sha256": manifest_sha256(&multi_manifest()),
        }))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let installed: Value = resp.json().await.unwrap();
    assert_eq!(status.as_u16(), 201, "{installed}");
    let id = installed["id"].as_str().unwrap().to_string();
    for name in ["default", "qa"] {
        pg.put_connection(&PluginConnection {
            installation_id: id.clone(),
            slot: "argocd".into(),
            name: name.into(),
            base_url: format!("https://argocd-{name}.example.com"),
            auth_scheme: PluginConnectionAuthScheme::Bearer,
            credential_ref: format!("plugin-connection-{id}-argocd-{name}"),
            ca_pem: None,
            updated_by: "amy".into(),
            updated_at: 1,
            suspended: None,
        })
        .await
        .unwrap();
    }
    server
}

// ---------------------------------------------------------------------------
// The binary
// ---------------------------------------------------------------------------

/// A fresh git repository on `main` holding `.scarab/<name>.yaml` for each
/// of `files`.
fn repo(files: &[(&str, String)]) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "scarab-validate-conn-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".scarab")).unwrap();
    for (name, yaml) in files {
        std::fs::write(dir.join(format!(".scarab/{name}.yaml")), yaml).unwrap();
    }
    for args in [
        &["init", "-q"][..],
        &["symbolic-ref", "HEAD", "refs/heads/main"],
    ] {
        let mut c = Command::new("git");
        c.arg("-C").arg(&dir).args(args);
        clean_env(&mut c);
        assert!(c.status().expect("git").success(), "git {args:?}");
    }
    dir
}

fn clean_env(c: &mut Command) {
    for v in ["SCARAB_SERVER", "SCARAB_TOKEN", "GIT_DIR", "GIT_WORK_TREE"] {
        c.env_remove(v);
    }
}

async fn validate(dir: &Path, file: &str, server: &str) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args([
        "validate",
        file,
        "--server",
        server,
        "--org",
        "acme",
        "--project",
        "web",
    ])
    .current_dir(dir)
    .stdin(Stdio::null());
    clean_env(&mut c);
    tokio::task::spawn_blocking(move || c.output().expect("run scarab"))
        .await
        .unwrap()
}

/// A Pipeline whose gate `live-qa` waits on `argo/wait-live`, choosing
/// `connection` in slot `argocd` and naming none for `grafana`.
fn pipeline(connection: &str) -> String {
    format!(
        r#"
on:
  push: {{}}
steps:
  - {{ id: bump, image: busybox, command: ["true"] }}
  - id: live-qa
    needs: [bump]
    invoke: {{ plugin: argo/wait-live, connections: {{ argocd: {connection} }} }}
    with: {{ app: web, image: busybox }}
    gate: {{ expires_after: 600 }}
"#
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn with_a_server_names_resolved_connections_and_denies_an_unknown_one() {
    let Some(tdb) = fresh_db().await else {
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let server = serve(pg).await;
    let dir = repo(&[("qa", pipeline("qa")), ("qq", pipeline("qq"))]);

    // A bound name: the line gives every slot as the server resolved it,
    // `default` for the slot the step named none for.
    let out = validate(&dir, ".scarab/qa.yaml", &server).await;
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert_eq!(out.status.code(), Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains(
            "gate `live-qa`: `plugin:argo/wait-live` chooses connection `qa` in slot `argocd`, \
             connection `default` in slot `grafana`"
        ),
        "{stdout}"
    );
    assert!(!stdout.contains("in any other slot"), "{stdout}");
    assert!(stdout.contains("outcome: allow"), "{stdout}");

    // A name the slot does not hold: Run creation's refusal, listing the
    // names the slot holds, is the deny; exit 1.
    let out = validate(&dir, ".scarab/qq.yaml", &server).await;
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert_eq!(out.status.code(), Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("outcome: deny"), "{stdout}");
    assert!(!stdout.contains("chooses connection `qq`"), "{stdout}");
    assert!(
        stdout.contains(
            "step `live-qa`: plugin `argo` has no connection `qq` in slot `argocd`; the slot \
             holds `default`, `qa`"
        ),
        "{stdout}"
    );

    let _ = std::fs::remove_dir_all(&dir);
    tdb.cleanup().await;
}
