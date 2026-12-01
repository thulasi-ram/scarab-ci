//! Keyed directory Cache (ADR-0065 s1, git-bug dbe05e5).

use scarab_executor_k8s::workspace_token::{self, Fence};
use scarab_storage::TreeHash;
use scarab_workspace_client::{DrainPostOutcome, DrainRecord, MemoCas, WorkspaceClient};

use crate::harness::{
    build_cached_workspace, build_workspace, far_future, member_rows_for, Harness, SECRET,
};

/// Pack-absence (dbe05e5 mandatory test): a drain with a cache dir and NO
/// declared `outputs:` publishes the root with the cache dir EXCLUDED, labels
/// the cache subtree cache-only, and seals **none** of it into pack rows —
/// while the durable remainder packs as ever and the record's `cache_roots`
/// carries the dir's subtree root.
///
/// Mutations killed: keep AllDurable when only cache dirs narrow the drain
/// (the cache blob gains a pack row); skip the exclusion (pruned_root absent,
/// the cache subtree lands in the published closure); drop the cache_roots
/// report (the save side has nothing to record).
#[tokio::test(flavor = "multi_thread")]
async fn a_cache_dir_is_excluded_from_the_publish_and_never_packs() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    build_cached_workspace(ws.path());
    let cache_dirs = vec!["node_modules".to_string()];
    let cache_blob =
        scarab_storage::sha256_hex(b"module.exports = cache-only bytes, unique to the cache dir");
    let durable_blob = scarab_storage::sha256_hex(b"fn main() {}");

    let helper = h.fence_client_for("run-c1", "build", "a1");
    let report = helper
        .drain_ingest_report(ws.path().to_str().unwrap(), &[], &cache_dirs)
        .await
        .expect("drain ingest with a cache dir");
    let cache_root = report
        .cache_roots
        .get("node_modules")
        .expect("the present cache dir reports its subtree root")
        .clone();

    // The helper's real exclusion over MemoCas — what run_drain publishes.
    let memo = MemoCas::new(&helper, report.trees);
    let published = scarab_storage::published_root(&memo, &report.snapshot, &[], &cache_dirs)
        .await
        .expect("exclusion")
        .expect("a present cache dir narrows the published root");
    let excluded = published.root;
    assert_ne!(
        excluded, report.snapshot.root,
        "a present cache dir must narrow the published root"
    );
    let identity = published.identity.expect("excluded identity");

    helper
        .post_drain_record(&DrainRecord {
            root: report.snapshot.root.0.clone(),
            pruned_root: Some(excluded.0.clone()),
            identity: Some(identity.0.clone()),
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
        .expect("a drain whose cache_roots are its own ledgered trees posts clean");

    // The cache subtree — tree and blob alike — must be absent from the pack
    // index; the durable remainder must be in it.
    assert_eq!(
        member_rows_for(&h.pool, &cache_root).await,
        0,
        "the cache dir's subtree root must never enter pack rows"
    );
    assert_eq!(
        member_rows_for(&h.pool, &cache_blob).await,
        0,
        "a cache-only blob must never enter pack rows"
    );
    assert!(
        member_rows_for(&h.pool, &durable_blob).await > 0,
        "the durable remainder still packs"
    );
    // And the cache subtree is still SERVABLE from warm — that is the whole
    // deal: warm-only, evictable, restorable while it lives.
    let restored = tempfile::tempdir().unwrap();
    scarab_storage::Cas::materialize(
        &h.browse_client(),
        &TreeHash(cache_root.clone()),
        restored.path().to_str().unwrap(),
    )
    .await
    .expect("the cache subtree restores from warm");
    assert!(restored.path().join("leftpad/index.js").exists());
}

/// The dbe05e5 amendment-#3 422 (mandatory test): a drain record naming a
/// cache root that is NOT in the posting fence's own write ledger — a forged
/// mapping, a foreign hash the client merely learned — is refused as a WHOLE
/// (422, nothing persisted), and an honest retry then lands.
///
/// Mutations killed: drop-and-warn instead of refusing (the record persists
/// and the CP would upsert a poisoned mapping); checking warm presence
/// instead of the ledger (the foreign tree IS warm — the refusal below would
/// wave it through).
#[tokio::test(flavor = "multi_thread")]
async fn a_forged_cache_root_422s_the_whole_drain() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    build_cached_workspace(ws.path());

    // A FOREIGN fence drains first — its trees are warm, ledgered to IT.
    let foreign = h.fence_client_for("run-f", "other", "a1");
    let foreign_report = foreign
        .drain_ingest_report(ws.path().to_str().unwrap(), &[], &[])
        .await
        .expect("foreign drain");
    let foreign_tree = foreign_report.snapshot.root.0.clone();
    foreign
        .post_drain_record(&DrainRecord {
            root: foreign_tree.clone(),
            pruned_root: None,
            identity: foreign_report
                .snapshot
                .identity
                .as_ref()
                .map(|t| t.0.clone()),
            files: foreign_report.files,
            tree_bytes: foreign_report.tree_bytes,
            blobs_uploaded: foreign_report.blobs_uploaded,
            bytes_uploaded: foreign_report.bytes_uploaded,
            have_hits: foreign_report.have_hits,
            ingest_ms: 1,
            prune_ms: 0,
            cache_roots: Default::default(),
            error: None,
        })
        .await
        .expect("foreign record posts");

    // The victim fence drains a DIFFERENT workspace, then posts a record
    // claiming the foreign tree as its cache save.
    let ws2 = tempfile::tempdir().unwrap();
    build_workspace(ws2.path());
    let helper = h.fence_client_for("run-c2", "build", "a1");
    let report = helper
        .drain_ingest_report(ws2.path().to_str().unwrap(), &[], &[])
        .await
        .expect("victim drain ingest");
    let mut rec = DrainRecord {
        root: report.snapshot.root.0.clone(),
        pruned_root: None,
        identity: report.snapshot.identity.as_ref().map(|t| t.0.clone()),
        files: report.files,
        tree_bytes: report.tree_bytes,
        blobs_uploaded: report.blobs_uploaded,
        bytes_uploaded: report.bytes_uploaded,
        have_hits: report.have_hits,
        ingest_ms: 1,
        prune_ms: 0,
        cache_roots: std::collections::BTreeMap::from([("node_modules".to_string(), foreign_tree)]),
        error: None,
    };
    let err = helper
        .post_drain_record(&rec)
        .await
        .expect_err("a cache root outside this fence's ledger must 422 the whole drain");
    assert!(
        err.to_string().contains("write ledger"),
        "the refusal names the ledger: {err}"
    );
    // NOTHING persisted — the fence has no record at all.
    assert!(
        h.browse_client()
            .drain_record("run-c2", "build", "a1")
            .await
            .expect("record lookup")
            .is_none(),
        "a refused record must not persist"
    );
    // The honest retry (no forged save) lands.
    rec.cache_roots.clear();
    helper
        .post_drain_record(&rec)
        .await
        .expect("the honest record posts after the refusal");
}

/// The miss-is-never-wrong e2e (dbe05e5 mandatory test — the property that
/// licences evicting a Cache at all): a caching drain publishes; warm is
/// WIPED (eviction, replica loss); the recorded cache root now fails to
/// restore (the MISS — a logged degradation, never an error); and the re-run
/// over identical content drains clean with the IDENTICAL published identity
/// and the identical re-saved cache root. Slower, never wrong.
#[tokio::test(flavor = "multi_thread")]
async fn a_wiped_warm_tier_degrades_to_a_miss_and_the_rerun_publishes_identically() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    build_cached_workspace(ws.path());
    let cache_dirs = vec!["node_modules".to_string()];

    let drain_once = |attempt: &'static str| {
        let base = h.base.clone();
        let ws_path = ws.path().to_str().unwrap().to_string();
        let cache_dirs = cache_dirs.clone();
        async move {
            let claims = workspace_token::step_claims(
                Fence {
                    run: "run-miss".into(),
                    step: "build".into(),
                    attempt: attempt.into(),
                },
                far_future(),
                Vec::new(),
            );
            let helper = WorkspaceClient::new(&base, workspace_token::mint(SECRET, &claims));
            let report = helper
                .drain_ingest_report(&ws_path, &[], &cache_dirs)
                .await
                .expect("drain ingest");
            let memo = MemoCas::new(&helper, report.trees);
            let published =
                scarab_storage::published_root(&memo, &report.snapshot, &[], &cache_dirs)
                    .await
                    .expect("exclusion")
                    .expect("a present cache dir narrows the published root");
            let excluded = published.root;
            let identity = published.identity.expect("identity");
            helper
                .post_drain_record(&DrainRecord {
                    root: report.snapshot.root.0.clone(),
                    pruned_root: Some(excluded.0.clone()),
                    identity: Some(identity.0.clone()),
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
                .expect("post record");
            (
                identity.0,
                report
                    .cache_roots
                    .get("node_modules")
                    .cloned()
                    .expect("saved"),
            )
        }
    };
    let (identity_1, cache_root_1) = drain_once("a1").await;

    // Eviction: wipe the WARM tier wholesale. Postgres and the bucket — the
    // durable record — survive; that asymmetry is the whole point.
    for entry in std::fs::read_dir(h.warm.path()).expect("list warm") {
        let path = entry.expect("entry").path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).expect("wipe warm dir");
        } else {
            std::fs::remove_file(&path).expect("wipe warm file");
        }
    }

    // The restore the next launch would mint is now a MISS: cache-only
    // content is warm-only by design, and warm is gone. Degradation, not
    // corruption — in-Pod, `restore_cache` logs the miss and moves on.
    let restored = tempfile::tempdir().unwrap();
    scarab_storage::Cas::materialize(
        &h.browse_client(),
        &TreeHash(cache_root_1.clone()),
        restored.path().to_str().unwrap(),
    )
    .await
    .expect_err("a wiped warm tier must miss — cache-only content is unpromised");

    // Run 2, identical content (the step rebuilt node_modules from scratch):
    // the drain succeeds and publishes the IDENTICAL identity.
    let (identity_2, cache_root_2) = drain_once("a2").await;
    assert_eq!(
        identity_1, identity_2,
        "the re-run after a cache miss must publish the identical content identity"
    );
    assert_eq!(
        cache_root_1, cache_root_2,
        "identical cache content re-saves the identical root (the mapping refresh)"
    );
}

/// Ticket e140121: a **Depot restart mid-drain** is survivable by re-driving
/// the whole leg from scratch — the design's "session-lost is NOT
/// client-resumable and does not need to be".
///
/// Restart-equivalence without process murder (design amendment 6): a
/// replica's PackSessions are per-replica and in-memory, and its uncommitted
/// multipart bytes publish nothing — so "the Depot restarted" IS, at this
/// suite's grain, "the drain's early durable PUTs went into router A's open
/// tail pack (never committed to the shared index), and the re-drive runs
/// against router B over the SAME Postgres + cold store with no memory of A".
///
/// Asserted:
/// - the re-driven `/have` RE-reports the lost bytes (a blob A already
///   received uploads AGAIN through B — dedup keyed on the shared pack
///   index, which never saw A's uncommitted tail, not on anyone's warm);
/// - the record POST through B validates (durable-presence gate over the
///   shared index) and reads back through Browse;
/// - a duplicate POST — the lost-2xx shape — answers 409 and the client maps
///   it to `AlreadyPosted` (success): exit-code honesty for a drain whose
///   record is already deposited.
///
/// Mutations killed: `/have` dedup keying on warm-or-anything-replica-local
/// (the lost blob would be skipped and the record 422s forever), and 409
/// reverting to an error (a lost 2xx then re-drives a COMPLETED drain into
/// exit 12 laps).
#[tokio::test(flavor = "multi_thread")]
async fn a_depot_restart_mid_drain_re_drives_from_scratch_and_a_lost_2xx_is_posted() {
    let Some(a) = Harness::start().await else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    build_workspace(ws.path());

    // Partway against A: a durable fenced PUT of one of the workspace's OWN
    // blobs ("hello world" = plain.txt) lands in A's open in-memory tail pack
    // — appended to the shared write ledger, but NOT in the shared pack index
    // (no linger in this harness: nothing seals but a record POST, which
    // never comes on A).
    let helper_a = a.fence_client();
    scarab_storage::Cas::put_blob(&helper_a, b"hello world")
        .await
        .expect("the pre-restart durable PUT");

    // The restart: router B, same Postgres, same cold store, fresh warm, and
    // no memory of A's session.
    let b = a.replica().await;
    let helper_b = b.fence_client();
    let report = helper_b
        .drain_ingest_report(ws.path().to_str().unwrap(), &[], &[])
        .await
        .expect("the re-driven drain ingest through B");
    // The lost byte re-uploads: every distinct blob of the workspace misses
    // the shared pack index — INCLUDING plain.txt's, which A had already
    // received. `have_hits` counting it as a hit is exactly the mutation
    // that would 422 the record below forever.
    assert_eq!(
        report.have_hits, 0,
        "nothing A staged may count as durable-present after the restart"
    );
    assert_eq!(
        report.blobs_uploaded, 4,
        "all four distinct blobs (incl. the one A had) re-upload through B"
    );

    let rec = DrainRecord {
        root: report.snapshot.root.0.clone(),
        pruned_root: None,
        identity: report.snapshot.identity.as_ref().map(|t| t.0.clone()),
        files: report.files,
        tree_bytes: report.tree_bytes,
        blobs_uploaded: report.blobs_uploaded,
        bytes_uploaded: report.bytes_uploaded,
        have_hits: report.have_hits,
        ingest_ms: 7,
        prune_ms: 0,
        cache_roots: Default::default(),
        error: None,
    };
    assert_eq!(
        helper_b
            .post_drain_record_classified(&rec)
            .await
            .expect("the re-driven record POST"),
        DrainPostOutcome::Posted,
        "the durable-presence gate must accept the re-driven closure"
    );

    // Visible through Browse (either replica — the record is a Postgres row).
    let got = b
        .browse_client()
        .drain_record("run-1", "build", "a1")
        .await
        .expect("record GET")
        .expect("the re-driven record must exist");
    assert_eq!(got, rec);

    // The lost-2xx shape: the identical POST again answers 409, and the
    // client reports it as success-already-standing, not an error.
    assert_eq!(
        helper_b
            .post_drain_record_classified(&rec)
            .await
            .expect("a duplicate POST is not a transport error"),
        DrainPostOutcome::AlreadyPosted,
        "409 under this fence is OUR record — exit-code honesty (e140121 F5)"
    );
    // And the plain wrapper agrees (the error-record best-effort path).
    helper_a
        .post_drain_record(&rec)
        .await
        .expect("post_drain_record maps AlreadyPosted to Ok");
}
