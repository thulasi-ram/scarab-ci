//! Caches at Depot replicaCount > 1 (git-bug 2a79b73, 12e2f6b).

use scarab_executor_k8s::workspace_token::{self, Fence};
use scarab_storage::TreeHash;
use scarab_workspace_client::{CacheSaveRoute, DrainRecord, MemoCas, WorkspaceClient};

use crate::harness::{build_cached_workspace, far_future, Harness, SECRET};

// ---------------------------------------------------------------------------
// Caches at Depot replicaCount > 1 (git-bug 2a79b73, 12e2f6b)
// ---------------------------------------------------------------------------

/// A producer Step's whole drain of [`build_cached_workspace`] with
/// `node_modules` cached, through `content` and, when given, the Cache's
/// `home` replica — what `run_drain` does. Returns the published
/// (cache-excluded) root, which is durable, the saved cache root, which is
/// warm-only on whichever replica took the cache-dir PUTs, and where they went.
async fn drain_cached_workspace(
    content: &WorkspaceClient,
    home: Option<&WorkspaceClient>,
) -> (String, String, CacheSaveRoute) {
    let ws = tempfile::tempdir().unwrap();
    build_cached_workspace(ws.path());
    let cache_dirs = vec!["node_modules".to_string()];
    let path = ws.path().to_str().unwrap();
    let report = match home {
        None => content.drain_ingest_report(path, &[], &cache_dirs).await,
        Some(home) => {
            content
                .drain_ingest_report_with_cache_home(path, &[], &cache_dirs, home)
                .await
        }
    }
    .expect("drain ingest");
    let route = report.cache_route.clone();
    let cache_root = report.cache_roots["node_modules"].clone();
    let memo = MemoCas::new(content, report.trees);
    let published = scarab_storage::published_root(&memo, &report.snapshot, &[], &cache_dirs)
        .await
        .expect("exclusion")
        .expect("a present cache dir narrows the published root");
    let excluded = published.root;
    let identity = published.identity.expect("excluded identity");
    content
        .post_drain_record(&DrainRecord {
            root: report.snapshot.root.0.clone(),
            pruned_root: Some(excluded.0.clone()),
            identity: Some(identity.0),
            files: report.files,
            tree_bytes: report.tree_bytes,
            blobs_uploaded: report.blobs_uploaded,
            bytes_uploaded: report.bytes_uploaded,
            have_hits: report.have_hits,
            ingest_ms: 1,
            prune_ms: 0,
            cache_roots: report.cache_roots.clone(),
            error: None,
        })
        .await
        .expect("the producer's record posts");
    (excluded.0, cache_root, route)
}

/// A consumer Step's token: its required input, plus the cache restore root
/// in the claim the executor mints (`cache_roots`), or — `legacy` — inside
/// `roots`, the shape every token had before git-bug 2a79b73.
fn consumer_client(base: &str, input: &str, cache_root: &str, legacy: bool) -> WorkspaceClient {
    let fence = Fence {
        run: "run-consumer".into(),
        step: "test".into(),
        attempt: "a1".into(),
    };
    let claims = if legacy {
        workspace_token::step_claims(
            fence,
            far_future(),
            vec![input.to_string(), cache_root.to_string()],
        )
    } else {
        workspace_token::step_claims(fence, far_future(), vec![input.to_string()])
            .with_cache_roots(vec![cache_root.to_string()])
    };
    WorkspaceClient::new(base, workspace_token::mint(SECRET, &claims))
}

/// git-bug 2a79b73, at the grain it bit: two Depot replicas on one Postgres
/// and one bucket, a cache saved through replica A (warm-only there), and a
/// consumer whose token claims that cache root. Its REQUIRED input fetch is
/// `/flat` then blob GETs, which `scarab-wsfetch` sends through the ClusterIP,
/// so they scatter: here the `/flat` lands on A and the blob GETs on B,
/// constructed rather than hoped for. B has no allowlist entry for the
/// token, so the first blob GET walks every claimed root, and the cache
/// root's trees are on A alone. Before the fix that walk was incomplete and
/// the GET a 500 — in `log` mode too — and the Attempt ended Transient. Now
/// the cache root is left out of B's grant and the input materialises; the
/// cache restore through B is a clean miss, and through A a hit.
///
/// The legacy half pins the compatibility story: a token carrying the cache
/// root inside `roots` keeps today's behaviour, the 500.
#[tokio::test(flavor = "multi_thread")]
async fn a_cache_on_one_replica_does_not_fail_a_required_fetch_on_another() {
    let Some(a) = Harness::start().await else {
        return;
    };
    a.runs_of_one_org(&["run-producer", "run-consumer"]).await;
    let b = a.replica().await;
    let (input, cache_root, route) =
        drain_cached_workspace(&a.fence_client_for("run-producer", "build", "a1"), None).await;
    assert_eq!(
        route,
        CacheSaveRoute::Service,
        "no home: replicaCount 1 behaviour"
    );

    // `/flat` on A, blob GETs on B: the scatter, constructed.
    let manifest = consumer_client(&a.base, &input, &cache_root, false)
        .flat(&TreeHash(input.clone()))
        .await
        .expect("the input's manifest through A");
    let consumer = consumer_client(&b.base, &input, &cache_root, false);
    let target = tempfile::tempdir().unwrap();
    consumer
        .materialize_flat(&manifest, target.path().to_str().unwrap())
        .await
        .expect("the required input's blobs read through the replica WITHOUT the cache");
    assert_eq!(
        std::fs::read(target.path().join("src/main.rs")).unwrap(),
        b"fn main() {}"
    );

    // The cache restore through B: a miss, never an error the Step sees.
    let miss = tempfile::tempdir().unwrap();
    assert!(
        scarab_storage::Cas::materialize(
            &consumer,
            &TreeHash(cache_root.clone()),
            miss.path().to_str().unwrap(),
        )
        .await
        .is_err(),
        "replica B does not hold the cache tree"
    );
    // Through A, where the save landed: a hit.
    let hit = tempfile::tempdir().unwrap();
    scarab_storage::Cas::materialize(
        &consumer_client(&a.base, &input, &cache_root, false),
        &TreeHash(cache_root.clone()),
        hit.path().to_str().unwrap(),
    )
    .await
    .expect("the cache restores from the replica that holds it");
    assert!(hit.path().join("leftpad/index.js").exists());

    // A pre-fix token (the cache root as a required root) on B: still 500.
    let legacy = consumer_client(&b.base, &input, &cache_root, true);
    let err = legacy
        .materialize_flat(
            &manifest,
            tempfile::tempdir().unwrap().path().to_str().unwrap(),
        )
        .await
        .expect_err("a required root that cannot be walked keeps the F3 500");
    assert!(
        matches!(
            err,
            scarab_storage::StorageError::Status { status: 500, .. }
        ),
        "expected the walk's 500, got {err:?}"
    );
}

/// Restore `root` through `client` into a fresh dir: `Ok(dir)` is a hit.
async fn restore(
    client: &WorkspaceClient,
    root: &str,
) -> Result<tempfile::TempDir, scarab_storage::StorageError> {
    let dir = tempfile::tempdir().unwrap();
    scarab_storage::Cas::materialize(
        client,
        &TreeHash(root.to_string()),
        dir.path().to_str().unwrap(),
    )
    .await
    .map(|()| dir)
}

/// A base URL nothing listens on — a home replica that is down.
async fn dead_base() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}")
}

/// git-bug 12e2f6b, three Depot replicas on one Postgres and one bucket. The
/// producer's drain goes through A (the ClusterIP stand-in) with C as the
/// Cache's home: the cache-dir content lands on C alone, so a restore from C
/// is a hit and a restore from any other replica is a miss — which is why
/// both the save and the restore must go to the home. The published root
/// stays durable and reads anywhere.
///
/// Mutations killed: routing cache-dir content through the service (the hit
/// on C becomes a miss, the miss on A a hit); routing durable content to the
/// home (the record's durable-presence gate or B's input read fails).
#[tokio::test(flavor = "multi_thread")]
async fn a_cache_saved_to_its_home_restores_from_its_home() {
    let Some(a) = Harness::start().await else {
        return;
    };
    a.runs_of_one_org(&["run-producer", "run-consumer"]).await;
    let b = a.replica().await;
    let c = a.replica().await;
    let producer = |base: &str| {
        WorkspaceClient::new(
            base,
            workspace_token::mint(
                SECRET,
                &workspace_token::step_claims(
                    Fence {
                        run: "run-producer".into(),
                        step: "build".into(),
                        attempt: "a1".into(),
                    },
                    far_future(),
                    Vec::new(),
                ),
            ),
        )
    };
    let (input, cache_root, route) =
        drain_cached_workspace(&producer(&a.base), Some(&producer(&c.base))).await;
    assert_eq!(route, CacheSaveRoute::Home);

    let hit = restore(
        &consumer_client(&c.base, &input, &cache_root, false),
        &cache_root,
    )
    .await
    .expect("a restore from the home is a hit");
    assert_eq!(
        std::fs::read(hit.path().join("leftpad/index.js")).unwrap(),
        b"module.exports = cache-only bytes, unique to the cache dir"
    );
    for (name, other) in [("A", &a), ("B", &b)] {
        assert!(
            restore(
                &consumer_client(&other.base, &input, &cache_root, false),
                &cache_root
            )
            .await
            .is_err(),
            "replica {name} is not the home and must not hold the cache"
        );
    }
    // The published input is durable: any replica serves it.
    let got = restore(
        &consumer_client(&b.base, &input, &cache_root, false),
        &input,
    )
    .await
    .expect("the input reads from any replica");
    assert!(got.path().join("src/main.rs").exists());

    // The home gone (down, or remapped by a scale change): a clean miss,
    // an error the fetcher logs as `cache restore miss`, never a panic.
    let gone = consumer_client(&dead_base().await, &input, &cache_root, false);
    assert!(restore(&gone, &cache_root).await.is_err());
}

/// A home that cannot be reached during the save is not a failed drain
/// (git-bug 12e2f6b): the cache-dir content goes through the service
/// instead, the record posts, and the drain says it fell back. The save
/// then lives where the service put it — here A — and a later restore from
/// the home misses.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreachable_home_falls_back_to_the_service_and_the_drain_succeeds() {
    let Some(a) = Harness::start().await else {
        return;
    };
    a.runs_of_one_org(&["run-fallback", "run-consumer"]).await;
    let producer = a.fence_client_for("run-fallback", "build", "a1");
    let home = WorkspaceClient::new(
        dead_base().await,
        workspace_token::mint(
            SECRET,
            &workspace_token::step_claims(
                Fence {
                    run: "run-fallback".into(),
                    step: "build".into(),
                    attempt: "a1".into(),
                },
                far_future(),
                Vec::new(),
            ),
        ),
    );
    let (input, cache_root, route) = drain_cached_workspace(&producer, Some(&home)).await;
    assert!(
        matches!(route, CacheSaveRoute::FellBack(_)),
        "the drain must say the save missed its home: {route:?}"
    );
    restore(
        &consumer_client(&a.base, &input, &cache_root, false),
        &cache_root,
    )
    .await
    .expect("the fallback save is on the service replica");
}
