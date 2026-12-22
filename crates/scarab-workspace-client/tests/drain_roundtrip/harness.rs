//! The Depot router on a real port over a real two-tier store, and the
//! workspaces and index queries the tests share.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use scarab_executor_k8s::workspace_token::{self, Fence};
use scarab_storage_s3::S3Storage;
use scarab_workspace_client::WorkspaceClient;

use crate::common;

pub(crate) const SECRET: &[u8] = b"drain-acceptance-secret";

/// The real router on a real port, with a layer that counts **exact tree
/// GETs** (`GET /v1/cas/trees/{hash}`, not `/flat`) — the round-trip class the
/// drain's in-process prune exists to not pay — and **tree PUTs**, the only
/// operation that appends a fence's write ledger.
pub(crate) struct Harness {
    pub(crate) base: String,
    pub(crate) tree_gets: Arc<AtomicUsize>,
    pub(crate) tree_puts: Arc<AtomicUsize>,
    #[allow(dead_code)]
    pub(crate) warm: tempfile::TempDir,
    /// SHARED across replicas, like the production bucket: `Arc`, so
    /// [`Harness::replica`] serves the same cold store rather than a private
    /// one — packs written through replica A must range-read through B.
    #[allow(dead_code)]
    cold: Arc<tempfile::TempDir>,
    /// A second handle over the same cold directory, for the assertions that
    /// look straight into the bucket (commit packs, pack objects).
    pub(crate) cold_store: Arc<S3Storage>,
    /// The fence rows' pool — kept so [`Harness::replica`] can start a second
    /// router over the SAME database (the replicaCount > 1 shape).
    pub(crate) pool: sqlx::PgPool,
    /// `None` on a replica: the database belongs to the harness that
    /// provisioned it, and one `Drop` must not tear it down under the other.
    #[allow(dead_code)]
    pg: Option<common::TestPg>,
}

impl Harness {
    pub(crate) async fn start() -> Option<Self> {
        Self::start_with_linger(None).await
    }

    /// [`Self::start`] with the idle-pack linger dialled in (git-bug
    /// afb13c2). `None` — the default above — keeps every test deterministic
    /// (nothing seals but the drain itself); the cross-replica scatter test
    /// passes a short `Some` because a replica's tail pack becoming
    /// index-visible WITHOUT that replica ever seeing the POST is the very
    /// thing under test.
    pub(crate) async fn start_with_linger(linger: Option<std::time::Duration>) -> Option<Self> {
        let pg = common::TestPg::provision().await?;
        let pool = pg.pool.clone();
        let cold = Arc::new(tempfile::tempdir().expect("cold tempdir"));
        Some(Self::start_over(pool, Some(pg), cold, linger).await)
    }

    /// A SECOND Depot replica: its own warm volume (a fresh tempdir), the same
    /// database, the SAME cold store. This is `replicaCount > 1` at this
    /// suite's grain — what ADR-0067 exists for: the fence rows and the pack
    /// index are shared rows, the bucket is one bucket, and only warm bytes
    /// stay per-replica.
    pub(crate) async fn replica(&self) -> Self {
        self.replica_with_linger(None).await
    }

    /// [`Self::replica`] with its own linger — see [`Self::start_with_linger`].
    pub(crate) async fn replica_with_linger(&self, linger: Option<std::time::Duration>) -> Self {
        Self::start_over(self.pool.clone(), None, self.cold.clone(), linger).await
    }

    async fn start_over(
        pool: sqlx::PgPool,
        pg: Option<common::TestPg>,
        cold: Arc<tempfile::TempDir>,
        linger: Option<std::time::Duration>,
    ) -> Self {
        let warm = tempfile::tempdir().expect("warm tempdir");
        let cold_store = Arc::new(S3Storage::local(cold.path()).expect("cold store"));
        let app = scarab_server::workspaced::router_with_pack_linger(
            warm.path(),
            cold_store.clone(),
            SECRET.to_vec(),
            pool.clone(),
            linger,
        )
        .expect("router");

        let tree_gets = Arc::new(AtomicUsize::new(0));
        let tree_puts = Arc::new(AtomicUsize::new(0));
        let gets = tree_gets.clone();
        let puts = tree_puts.clone();
        let app = app.layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let gets = gets.clone();
                let puts = puts.clone();
                async move {
                    let is_exact_tree = {
                        let p = req.uri().path();
                        p.starts_with("/v1/cas/trees/") && !p.ends_with("/flat")
                    };
                    if is_exact_tree && req.method() == axum::http::Method::GET {
                        gets.fetch_add(1, Ordering::SeqCst);
                    }
                    if is_exact_tree && req.method() == axum::http::Method::PUT {
                        puts.fetch_add(1, Ordering::SeqCst);
                    }
                    next.run(req).await
                }
            },
        ));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base: format!("http://{addr}"),
            tree_gets,
            tree_puts,
            warm,
            cold,
            cold_store,
            pool,
            pg,
        }
    }

    /// A fence-claimed client — what the drain helper actually holds in-Pod.
    pub(crate) fn fence_client(&self) -> WorkspaceClient {
        self.fence_client_for("run-1", "build", "a1")
    }

    /// [`Self::fence_client`] for an arbitrary fence — the step-id shapes the
    /// token codec admits include `/` (invoke-namespaced steps).
    pub(crate) fn fence_client_for(&self, run: &str, step: &str, attempt: &str) -> WorkspaceClient {
        let claims = workspace_token::step_claims(
            Fence {
                run: run.into(),
                step: step.into(),
                attempt: attempt.into(),
            },
            far_future(),
            Vec::new(), // the drain WRITES; it claims no input roots
        );
        WorkspaceClient::new(&self.base, workspace_token::mint(SECRET, &claims))
    }

    /// `runs` rows for these Runs, all of one Org: a Run restores only a
    /// Cache its own Org saved (git-bug 0543d7c).
    pub(crate) async fn runs_of_one_org(&self, runs: &[&str]) {
        for run in runs {
            sqlx::query(
                "INSERT INTO runs (id, status, ir_version, event_schema_version, created_at, \
                                   updated_at, tenant_org) \
                 VALUES ($1, 'running', 2, 1, 0, 0, 'acme')",
            )
            .bind(run)
            .execute(&self.pool)
            .await
            .expect("seed a Run of the Org");
        }
    }

    /// The control plane's `Scope::Browse` client.
    pub(crate) fn browse_client(&self) -> WorkspaceClient {
        let claims = workspace_token::browse_claims(far_future());
        WorkspaceClient::new(&self.base, workspace_token::mint(SECRET, &claims))
    }
}

pub(crate) fn far_future() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + 3_600
}

/// A workspace as a drain sees one: wanted outputs beside junk the prune must
/// drop, with a nested directory so the walk actually recurses.
pub(crate) fn build_workspace(root: &std::path::Path) {
    std::fs::create_dir_all(root.join("src/deep")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
    std::fs::write(root.join("src/deep/mod.rs"), b"// deep").unwrap();
    std::fs::write(root.join("plain.txt"), b"hello world").unwrap();
    std::fs::create_dir(root.join("target")).unwrap();
    std::fs::write(root.join("target/junk.bin"), vec![7u8; 4096]).unwrap();
}

/// The tagged spelling index rows and footers use (ADR-0067 part 12).
pub(crate) fn tagged(hex: &str) -> String {
    format!("sha256:{hex}")
}

pub(crate) async fn member_rows_for(pool: &sqlx::PgPool, hex: &str) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM depot_pack_members WHERE address = $1")
        .bind(tagged(hex))
        .fetch_one(pool)
        .await
        .expect("count member rows")
}

/// The key of the fence's commit pack, off the one row that names it. Each
/// record POST writes at a key of its own, so the row is the only way to it.
pub(crate) async fn commit_pack_key(pool: &sqlx::PgPool, fence_key: &str) -> String {
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT pack_key FROM depot_packs WHERE fence_key = $1 AND kind = 'commit'",
    )
    .bind(fence_key)
    .fetch_all(pool)
    .await
    .expect("commit pack rows");
    let [key] = keys.as_slice() else {
        panic!("a recorded fence has exactly one commit pack row: {keys:?}");
    };
    key.clone()
}

/// A cached workspace: durable source beside a cache dir the drain must treat
/// as scratch.
pub(crate) fn build_cached_workspace(root: &std::path::Path) {
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
    std::fs::write(root.join("package-lock.json"), b"{\"lock\": 1}").unwrap();
    std::fs::create_dir_all(root.join("node_modules/leftpad")).unwrap();
    std::fs::write(
        root.join("node_modules/leftpad/index.js"),
        b"module.exports = cache-only bytes, unique to the cache dir",
    )
    .unwrap();
}
