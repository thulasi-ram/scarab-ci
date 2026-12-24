mod blob_authz;
mod body_order;
mod borrow;
mod borrows;
mod claim;
mod drain;
mod expiry;
mod expiry_modes;
mod expiry_snapshots;
mod org_scope;
mod pack_cut;
mod reclaim;
mod verify;
mod warm;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;

use scarab_executor_k8s::workspace_token::{self, Fence, WORKSPACE_TOKEN_HEADER};
use scarab_storage::Cas;
use scarab_storage_s3::S3Storage;

use super::*;
use crate::base::config::{BlobAuthzMode, Config, Role, StoreConfig};
use crate::depot::workspaced::auth::{valid_address, valid_hash};
use crate::depot::workspaced::hash_hex;
use crate::depot::workspaced::health::readyz;
use scarab_storage::Snapshot;

/// An isolated, migrated throwaway database for one harness — the fence
/// rows (ADR-0067 part 2) are Postgres rows now, so the Depot's own
/// acceptance grain includes a real database. Same skip-without-env
/// pattern as `crates/scarab-db-postgres/tests/db/common.rs`: absent
/// `SCARAB_TEST_DATABASE_URL` skips (loudly), and CI sets
/// `SCARAB_TEST_REQUIRE_PG=1` so the suite can never silently lose these.
/// Migrated through `PostgresDb::migrate` — the control plane's own path;
/// the test IS the control plane here, the Depot code under test never
/// migrates.
///
/// `pool` is the control plane's login. `depot` is a login of the Depot's own
/// with the rights the server gives it (git-bug 39b9c85), and it is the one
/// the Depot under test uses: a query of the Depot that needs another right
/// fails here. A test seeds and reads rows through `pool`.
struct TestPg {
    pool: sqlx::PgPool,
    depot: sqlx::PgPool,
    admin_url: String,
    dbname: String,
}

impl TestPg {
    async fn provision() -> Option<Self> {
        use std::sync::atomic::AtomicU32;
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let Ok(admin_url) = std::env::var("SCARAB_TEST_DATABASE_URL") else {
            if std::env::var("SCARAB_TEST_REQUIRE_PG").is_ok_and(|v| v == "1") {
                panic!("PG-backed test skipped but SCARAB_TEST_REQUIRE_PG=1");
            }
            eprintln!(
                "SKIPPED (PG-backed test): set SCARAB_TEST_DATABASE_URL to run — \
                     `just test` wires it up"
            );
            return None;
        };
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dbname = format!("scarab_ws_test_{}_{}", std::process::id(), n);

        let admin = sqlx::PgPool::connect(&admin_url)
            .await
            .expect("connect admin db");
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
        let pool = sqlx::PgPool::connect(&url).await.expect("connect test db");
        let server = scarab_db_postgres::PostgresDb::with_pool(pool.clone());
        server.migrate().await.expect("migrate test db");
        // Logins are of the whole Postgres, not of one database: named after
        // this one, and dropped after it.
        for sql in [
            format!("DROP ROLE IF EXISTS {dbname}"),
            format!("CREATE ROLE {dbname} LOGIN PASSWORD 'depot'"),
        ] {
            sqlx::query(&sql)
                .execute(&pool)
                .await
                .expect("create the Depot's login");
        }
        server
            .grant_depot_login(&dbname)
            .await
            .expect("grant the Depot's rights");
        let login = url
            .parse::<sqlx::postgres::PgConnectOptions>()
            .expect("the test database's URL")
            .username(&dbname)
            .password("depot");
        let depot = sqlx::PgPool::connect_with(login)
            .await
            .expect("connect as the Depot");
        Some(Self {
            pool,
            depot,
            admin_url,
            dbname,
        })
    }
}

/// Best-effort teardown without an explicit `cleanup().await` at ~30 call
/// sites: a plain thread with its own tiny runtime, joined, so a passing
/// run leaves no `scarab_ws_test_*` databases behind. `WITH (FORCE)`
/// terminates the harness's own live connections.
impl Drop for TestPg {
    fn drop(&mut self) {
        let admin_url = self.admin_url.clone();
        let dbname = self.dbname.clone();
        let _ = std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async {
                if let Ok(admin) = sqlx::PgPool::connect(&admin_url).await {
                    let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS {dbname} WITH (FORCE)"))
                        .execute(&admin)
                        .await;
                    let _ = sqlx::query(&format!("DROP ROLE IF EXISTS {dbname}"))
                        .execute(&admin)
                        .await;
                    admin.close().await;
                }
            });
        })
        .join();
    }
}

/// The Depot serves with its own login only: with the server's URL in its
/// Secret nothing would fail, and nothing would be limited (git-bug 39b9c85).
#[tokio::test]
async fn the_depot_refuses_a_database_url_that_is_not_its_own_logins() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    check_login(&pg.depot, &pg.dbname).await.expect("its own");
    let servers = check_login(&pg.pool, &pg.dbname).await;
    let servers = servers.expect_err("the server's login");
    assert!(servers.contains("connects as"), "{servers}");
    let wrong = pg.depot.connect_options().as_ref().clone();
    let wrong = sqlx::PgPool::connect_lazy_with(wrong.username("scarab_no_such_login"));
    let nobody = check_login(&wrong, &pg.dbname).await;
    let nobody = nobody.expect_err("no such login");
    assert!(nobody.contains("does not let"), "{nobody}");
}

/// Replace the database path in a connection URL, preserving query params.
fn swap_db(url: &str, dbname: &str) -> String {
    let (base, query) = match url.split_once('?') {
        Some((b, q)) => (b, Some(q)),
        None => (url, None),
    };
    let slash = base.rfind('/').expect("url has a path");
    let mut out = format!("{}/{}", &base[..slash], dbname);
    if let Some(q) = query {
        out.push('?');
        out.push_str(q);
    }
    out
}

#[test]
fn only_a_64_char_lowercase_hex_hash_is_accepted() {
    let good = "a".repeat(64);
    assert!(valid_hash(&good).is_ok());
    for bad in [
        "",
        "abc",
        &"A".repeat(64),
        &"g".repeat(64),
        &"../../etc/passwd".to_string(),
        &"a".repeat(63),
        &"a".repeat(65),
    ] {
        assert!(valid_hash(bad).is_err(), "{bad:?} must be rejected");
    }
}

/// ADR-0067 part 12: a tagged address normalizes to the same bare hex a
/// legacy address is, an unknown algorithm is refused, and the hex rules
/// still apply behind the tag — a tag is not a way around the path guard.
#[test]
fn a_tagged_address_normalizes_and_an_unknown_algorithm_is_refused() {
    let hex = "a".repeat(64);
    assert_eq!(valid_address(&hex).unwrap(), hex);
    assert_eq!(valid_address(&format!("sha256:{hex}")).unwrap(), hex);
    for bad in [
        format!("blake3:{hex}"),
        format!("sha256:{}", "A".repeat(64)),
        "sha256:../../etc/passwd".to_string(),
        format!("sha256:sha256:{hex}"),
    ] {
        assert!(valid_address(&bad).is_err(), "{bad:?} must be rejected");
    }
}

/// This service's digest must agree with the CAS adapter's, or every PUT
/// would 400. The adapter's helper is private, so this pins the shape.
#[test]
fn the_digest_is_sha256_lowercase_hex() {
    assert_eq!(
        hash_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

/// The parent Workspace Snapshot's contents, as `(path, bytes)` plus one symlink
/// and one nested directory — the harness's seeded fixture.
fn parent_files() -> [(&'static str, &'static [u8]); 4] {
    [
        ("keep.txt", b"inherited"),
        ("run.sh", b"#!/bin/sh\necho hi\n"),
        ("dir/inner.txt", b"inner"),
        ("dir/other.txt", b"other"),
    ]
}

/// A real warm volume, a real cold store, a real `WorkspaceState` built by the
/// **shipped constructor**, and a parent snapshot ingested into both tiers.
///
/// No fakes anywhere: `S3Storage::local` on two tempdirs, real HMAC tokens,
/// and the router `router()` itself returns. The state is exposed as well as
/// the router because some assertions below are about things no HTTP route
/// reveals — the pack sessions, and the fence rows underneath.
struct DepotHarness {
    tmp: tempfile::TempDir,
    state: WorkspaceState,
    cold: Arc<S3Storage>,
    parent: Snapshot,
    token: String,
    /// Keeps the throwaway database alive for the harness's lifetime; its
    /// `Drop` tears the database down.
    #[allow(dead_code)]
    pg: TestPg,
}

impl DepotHarness {
    /// `None` = no `SCARAB_TEST_DATABASE_URL` (see [`TestPg::provision`]):
    /// the fence rows and the pack index live in Postgres (ADR-0067
    /// part 2), so the Depot's acceptance grain needs one.
    async fn start() -> Option<Self> {
        let pg = TestPg::provision().await?;
        let tmp = tempfile::tempdir().expect("tempdir");
        let warm_dir = tmp.path().join("warm");
        let cold_dir = tmp.path().join("cold");
        std::fs::create_dir_all(&warm_dir).expect("mkdir warm");
        std::fs::create_dir_all(&cold_dir).expect("mkdir cold");

        // The parent snapshot's source tree.
        let src = tmp.path().join("src");
        for (path, bytes) in parent_files() {
            let at = src.join(path);
            std::fs::create_dir_all(at.parent().expect("has a parent")).expect("mkdir -p");
            std::fs::write(&at, bytes).expect("write");
        }
        std::os::unix::fs::symlink("keep.txt", src.join("link.txt")).expect("symlink");

        let cold = Arc::new(S3Storage::local(&cold_dir).expect("cold store"));
        let state = open_state(
            &warm_dir,
            cold.clone(),
            b"export-secret".to_vec(),
            pg.depot.clone(),
        )
        .expect("open the workspace state");

        // A real predecessor Step leaves the parent in warm; the LOOSE cold
        // copy stands in for pre-pack legacy content (the dual-read
        // migration's second leg). `TieredCas::ingest` is a deliberate
        // refusal since ADR-0064, so build that end state the
        // content-addressed way: one ingest per tier of the same source
        // yields byte-identical objects.
        let warm_seed = S3Storage::local(&warm_dir).expect("warm seed handle");
        let parent = warm_seed
            .ingest(src.to_str().expect("utf-8"))
            .await
            .expect("ingest the parent snapshot into warm");
        let cold_parent = cold
            .ingest(src.to_str().expect("utf-8"))
            .await
            .expect("ingest the parent snapshot into cold");
        assert_eq!(
            parent.root, cold_parent.root,
            "content addressing: same source, same root in both tiers"
        );
        assert!(
            parent.identity.is_some(),
            "a real ingest folds a content identity; without one the identity \
                 assertions below would compare None to None"
        );

        let token = workspace_token::mint(
            b"export-secret",
            &workspace_token::browse_claims(i64::MAX / 2),
        );
        Some(Self {
            tmp,
            state,
            cold,
            parent,
            token,
            pg,
        })
    }

    /// A fenced Step token over the harness's secret, naming the parent root
    /// — the token an in-Pod drain holds (git-bug `212bb13` fixtures).
    fn step_token(&self, run: &str, step: &str, attempt: &str) -> String {
        workspace_token::mint(
            b"export-secret",
            &workspace_token::step_claims(
                Fence {
                    run: run.into(),
                    step: step.into(),
                    attempt: attempt.into(),
                },
                i64::MAX / 2,
                vec![self.parent.root.0.clone()],
            ),
        )
    }

    /// `runs` rows for these Runs, all of one Org: what a drain needs to
    /// stand on blobs another of these Runs stored (git-bug 0543d7c).
    async fn runs_of_one_org(&self, runs: &[&str]) {
        for run in runs {
            self.run_of(run, Some("acme")).await;
        }
    }

    /// A `runs` row of `org`, or of no Org. Insert it before the Run's first
    /// request: the Depot remembers a Run's Org for a while.
    async fn run_of(&self, run: &str, org: Option<&str>) {
        sqlx::query(
            "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, \
                               updated_at, tenant_org) \
             VALUES ($1, 'running', 2, 1, $2, $2, $3)",
        )
        .bind(run)
        .bind(now_secs() * 1000)
        .bind(org)
        .execute(&self.pg.pool)
        .await
        .expect("seed a Run");
    }

    /// One request against a freshly-built router over the same state. A fresh
    /// router per call because `oneshot` consumes the service; the state — and
    /// therefore the pack sessions — is shared.
    async fn call(
        &self,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, String) {
        let token = self.token.clone();
        self.call_as(&token, method, uri, body).await
    }

    /// [`Self::call`], but as whoever holds `token` — the fence-scoped legs.
    async fn call_as(
        &self,
        token: &str,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, String) {
        call_on(&self.state, token, method, uri, body).await
    }

    /// One raw-bodied `PUT` against the same state — the CAS upload verbs,
    /// whose bodies are addressed bytes rather than JSON documents.
    async fn put_raw(&self, uri: &str, body: Vec<u8>) -> (StatusCode, String) {
        let token = self.token.clone();
        self.put_raw_as(&token, uri, body).await
    }

    /// [`Self::put_raw`], but as whoever holds `token`.
    async fn put_raw_as(&self, token: &str, uri: &str, body: Vec<u8>) -> (StatusCode, String) {
        put_on(&self.state, token, uri, body, None).await
    }

    async fn json(
        &self,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> serde_json::Value {
        let (status, text) = self.call(method, uri, body).await;
        assert!(
            status.is_success(),
            "{method} {uri} answered {status}: {text}"
        );
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{text:?} is not JSON: {e}"))
    }
}

/// One request, with a JSON body or none, against the replica `state` is.
async fn call_on(
    state: &WorkspaceState,
    token: &str,
    method: &str,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, String) {
    let mut builder = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header(WORKSPACE_TOKEN_HEADER, token);
    let body = match body {
        Some(json) => {
            builder = builder.header(axum::http::header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&json).expect("serialize"))
        }
        None => Body::empty(),
    };
    send_on(state, builder.body(body).expect("request")).await
}

/// One raw-bodied `PUT` against the replica `state` is, with `label` as its
/// [`DURABILITY_HEADER`] when there is one.
async fn put_on(
    state: &WorkspaceState,
    token: &str,
    uri: &str,
    body: Vec<u8>,
    label: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = axum::http::Request::builder()
        .method("PUT")
        .uri(uri)
        .header(WORKSPACE_TOKEN_HEADER, token);
    if let Some(label) = label {
        builder = builder.header(DURABILITY_HEADER, label);
    }
    send_on(state, builder.body(Body::from(body)).expect("request")).await
}

async fn send_on(
    state: &WorkspaceState,
    request: axum::http::Request<Body>,
) -> (StatusCode, String) {
    use tower::ServiceExt;
    let response = build_router(state.clone())
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&bytes).to_string())
}

// --- body limits (CodeQL #263) -------------------------------------------

/// A tree body over [`MAX_TREE_BYTES`] and a `/have` body over
/// [`MAX_HAVE_BYTES`] are refused with 413 before the handler buffers them;
/// before, both shared the 2 GiB blob limit.
#[tokio::test]
async fn a_tree_or_have_body_over_its_limit_is_refused() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let tree = vec![b' '; MAX_TREE_BYTES + 1];
    let (status, body) = h
        .put_raw(&format!("/v1/cas/trees/{}", hash_hex(&tree)), tree)
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");

    use tower::ServiceExt;
    let have = vec![b' '; MAX_HAVE_BYTES + 1];
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/cas/have")
        .header(WORKSPACE_TOKEN_HEADER, h.token.as_str())
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(have))
        .expect("request");
    let response = build_router(h.state.clone())
        .oneshot(request)
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

// --- fail-closed boot (ADR-0067 part 1) ---------------------------------

/// The happy path of the boot probe: put + ranged read-back + delete, and
/// nothing left behind — a probe that leaked its key on every boot would
/// slowly fill the bucket's `probe/` prefix with orphans.
#[tokio::test]
async fn boot_probe_passes_on_a_writable_store_and_leaves_no_residue() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cold = S3Storage::local(dir.path()).expect("local cold store");
    boot_probe_cold(&cold)
        .await
        .expect("a writable store probes clean");
    let leftovers = std::fs::read_dir(dir.path().join("probe"))
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(leftovers, 0, "the probe deletes its own key");
}

/// A store with no live backend — the deterministic, instant stand-in for
/// "configured but unreachable" — refuses the probe, and the refusal names
/// the verb that failed (an operator staring at a boot log needs to know
/// whether it was the write or the read-back).
#[tokio::test]
async fn boot_probe_refuses_an_unreachable_store() {
    let cold = S3Storage::new("ghost-bucket");
    let err = boot_probe_cold(&cold)
        .await
        .expect_err("no backend must never probe clean");
    assert!(
        err.contains("write probe"),
        "the refusal names the failing verb: {err}"
    );
}

/// `/readyz` is the boot probe's runtime counterpart: cold going
/// unreachable AFTER a clean boot must pull the replica out of rotation
/// (503), not keep it advertised while every durable read 500s. The warm
/// half's write-probe already has acceptance coverage
/// (`service_roundtrip.rs`); this pins the cold arm, which no test held.
#[tokio::test]
async fn readyz_reports_unready_when_the_cold_tier_is_unreachable() {
    let warm = tempfile::tempdir().expect("warm dir");
    // Never dialed: readyz deliberately asks the database nothing.
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://u:p@127.0.0.1:1/never_dialed")
        .expect("lazy pool");
    let state = open_state(
        warm.path(),
        Arc::new(S3Storage::new("ghost-bucket")),
        b"test-secret".to_vec(),
        db,
    )
    .expect("open state");
    let resp = readyz(State(state)).await;
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(
        String::from_utf8_lossy(&body),
        "cold tier unreachable. The error is in the log of this Pod",
        "the 503 names which tier failed, without the store's error"
    );
}

/// A Depot's configuration over two directories. Its database URL can be parsed
/// and is never dialed.
fn depot_config(cold: &std::path::Path, warm: &std::path::Path) -> Config {
    Config {
        role: Role::Workspace,
        addr: "127.0.0.1:0".into(),
        database_url: "postgres://scarab:scarab@127.0.0.1:1/never_dialed".into(),
        depot_database_login: None,
        namespace: "scarab".into(),
        executor: crate::base::config::ExecutorKind::K8s,
        store: StoreConfig::LocalDir(cold.to_string_lossy().into_owned()),
        results_egress: None,
        workspace: Some(crate::base::config::WorkspaceServiceConfig {
            token_secret: b"test-secret".to_vec(),
            url: "http://127.0.0.1:0".into(),
            data_dir: warm.to_string_lossy().into_owned(),
            fetcher_image: "ghcr.io/example/wsfetch:test".into(),
            warm_budget_bytes: None,
            warm_min_free_inodes_percent: 10,
            helper_cpu_millis: None,
            helper_memory_mib: None,
            blob_authz: BlobAuthzMode::default(),
            cache_home: None,
        }),
        github_webhook_secret: None,
        forgejo_webhook_secret: None,
        gate_token_secret: None,
        cloud_identity: None,
        credential_server_image: String::new(),
        master_keys: None,
        master_key_warnings: vec![],
        dev_insecure: false,
        step_timeout_secs: 3600,
        unschedulable_grace_secs: 300,
        buildkit_process_sandbox: false,
        node_metadata: Default::default(),
        driver_stall_cutoff_secs: 60,
        driver_stalled_after_secs: 90,
        log_automata_budget_mib: 128,
        project_run_cap: None,
        file_param_max_bytes: scarab_pipeline::FILE_PARAM_MAX_BYTES,
        depot_outage_wait_secs: 1800,
        client_addresses: Default::default(),
        public_url: "http://localhost:8080".into(),
        ui_url: "http://localhost:8080".into(),
        github_app_id: None,
        github_app_pem: None,
        github_app_pem_file: None,
        removed_oidc_settings: vec![],
        clone_image_ignored: false,
        placement_config_file: None,
        oauth: Vec::new(),
        oauth_plain_http: Vec::new(),
        retention_log_days: 30,
        retention_artifact_days: 90,
        retention_workspace_days: 14,
        retention_pack_days: 14,
        depot_expiry: Default::default(),
        depot_expiry_batch: 100,
        retention_step_pod_minutes: 60,
        retention_webhook_delivery_days: 30,
        retention_config_file: None,
        cas_concurrency: 4,
        connections: None,
        org_settings: Default::default(),
        chart_version: String::new(),
        plugins: crate::base::config::PluginsConfig::off(),
        step_up: crate::base::config::StepUpMode::Off,
        oauth_server: None,
    }
}

/// [`serve`] itself fails closed: a cold store that cannot take a write never
/// serves (ADR-0067 part 1 — replacing the old behaviour where any
/// configured store, writable or not, was taken on faith and the first
/// drain discovered the truth).
#[cfg(unix)]
#[tokio::test]
async fn run_refuses_to_serve_when_the_cold_store_is_not_writable() {
    use std::os::unix::fs::PermissionsExt;

    let warm = tempfile::tempdir().expect("warm dir");
    let cold = tempfile::tempdir().expect("cold dir");
    std::fs::set_permissions(cold.path(), std::fs::Permissions::from_mode(0o500))
        .expect("make cold dir read-only");
    // Running as root ignores the mode bits and the probe would pass — and
    // run() would then bind and serve forever. Detect and skip instead.
    if std::fs::write(cold.path().join("writable-check"), b"x").is_ok() {
        eprintln!("SKIPPED: read-only dir is still writable here (running as root?)");
        return;
    }

    let config = depot_config(cold.path(), warm.path());

    let err = serve(&config)
        .await
        .expect_err("a cold store that cannot take a write must refuse boot");
    // Restore the mode so the TempDir can clean itself up.
    let _ = std::fs::set_permissions(cold.path(), std::fs::Permissions::from_mode(0o700));
    assert!(
        err.to_string().contains("ADR-0067"),
        "the refusal cites the decision that makes the store mandatory: {err}"
    );
}
