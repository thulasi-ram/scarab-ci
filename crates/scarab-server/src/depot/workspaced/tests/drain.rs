//! The write ledger and the drain rendezvous (git-bug 212bb13).

use std::collections::HashSet;
use std::sync::PoisonError;

use axum::body::Body;
use axum::http::StatusCode;

use scarab_executor_k8s::workspace_token::{self, Fence, WORKSPACE_TOKEN_HEADER};
use scarab_storage::{BlobHash, TreeEntry, TreeHash, TreeTarget};

use crate::depot::workspaced::auth::read_ledger;
use crate::depot::workspaced::drain::{
    read_drain_record, validate_drain_closure, ClosureVerdict, AFTER_DRAIN_GATE_HOOK,
};
use crate::depot::workspaced::pack::pack_session;
use crate::depot::workspaced::*;
use crate::depot::workspaced::{fence_key, hash_hex};

use crate::depot::workspaced::tests::pack_cut::StallingStore;
use crate::depot::workspaced::tests::{call_on, put_on, swap_db, DepotHarness};

// -----------------------------------------------------------------------
// git-bug 212bb13 — the write ledger and the drain rendezvous
// -----------------------------------------------------------------------

/// The drain-record GET's URI for a fence — addressed by the [`fence_key`],
/// exactly as `scarab_workspace_client::drain_record` computes it.
fn drains_uri(run: &str, step: &str, attempt: &str) -> String {
    format!(
        "/v1/drains/{}",
        scarab_workspace_client::drain_fence_key(run, step, attempt)
    )
}

/// A minimal success-shaped drain record body naming `root`.
pub(super) fn drain_record_body(root: &str) -> serde_json::Value {
    serde_json::json!({
        "root": root,
        "pruned_root": null,
        "identity": null,
        "files": 1,
        "tree_bytes": 100,
        "blobs_uploaded": 1,
        "bytes_uploaded": 16,
        "have_hits": 0,
        "ingest_ms": 5,
        "prune_ms": 1,
        "error": null
    })
}

/// The durability matrix at the door (A3): a durable label without a
/// fence is a 400 — durability is kept by the posting fence's pack and a
/// fenceless PUT has none — while absent-header PUTs keep both old
/// clients working: fenceless absent = cache-only (an old control-plane
/// binary's warm-cache leg), fenced absent = durable (old
/// `scarab-wsfetch`, OQ1).
///
/// Mutations killed: accept the fenceless durable label (the 400 arms
/// answer 2xx over a promise nothing keeps); default fenceless-absent to
/// durable again (the no-session assertion fails); default fenced-absent
/// to cache-only (the packed-member assertion fails — and every legacy
/// drain would silently publish nothing durable).
#[tokio::test]
async fn the_durability_matrix_splits_by_fence_and_refuses_fenceless_durable() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let browse = h.token.clone();

    let blob = b"labelled at the door".to_vec();
    let hash = hash_hex(&blob);

    // Fenceless + absent: accepted — a cache write, no pack session.
    let (status, body) = put_on(
        &h.state,
        &browse,
        &format!("/v1/cas/blobs/{hash}"),
        blob.clone(),
        None,
    )
    .await;
    assert!(status.is_success(), "{body}");
    assert!(
        h.state
            .packs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty(),
        "a fenceless PUT must open no pack session"
    );

    // Fenceless + explicit durable: refused, blob and tree alike.
    let (status, body) = put_on(
        &h.state,
        &browse,
        &format!("/v1/cas/blobs/{hash}"),
        blob.clone(),
        Some("durable"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("fence"),
        "the refusal must name the missing fence claim: {body}"
    );
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "f.txt",
        TreeTarget::Blob(BlobHash(hash.clone())),
    )])
    .expect("canonical tree");
    let (status, body) = put_on(
        &h.state,
        &browse,
        &format!("/v1/cas/trees/{}", tree_hash.0),
        tree_bytes.clone(),
        Some("durable"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        h.state
            .packs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty(),
        "refused PUTs must leave no session behind"
    );

    // Fenced + absent: durable, unchanged — the bytes stream into the
    // fence's pack session.
    let fenced = h.step_token("r7", "matrix", "a1");
    let fence = Fence {
        run: "r7".into(),
        step: "matrix".into(),
        attempt: "a1".into(),
    };
    let (status, body) = put_on(
        &h.state,
        &fenced,
        &format!("/v1/cas/blobs/{hash}"),
        blob.clone(),
        None,
    )
    .await;
    assert!(status.is_success(), "{body}");

    // Fenced + explicit cache-only: accepted, and NOT packed.
    let scratch = b"fenced scratch".to_vec();
    let scratch_hash = hash_hex(&scratch);
    let (status, body) = put_on(
        &h.state,
        &fenced,
        &format!("/v1/cas/blobs/{scratch_hash}"),
        scratch,
        Some("cache-only"),
    )
    .await;
    assert!(status.is_success(), "{body}");

    let session = {
        let map = h.state.packs.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(&fence_key(&fence))
            .cloned()
            .expect("a fenced absent-header PUT must open the fence's pack session")
    };
    let session = session.lock().await;
    assert!(
        session.held_objects().any(|h| h == hash),
        "the fenced absent-header blob must be in the fence's pack"
    );
    assert!(
        !session.held_objects().any(|h| h == scratch_hash),
        "the fenced cache-only blob must NOT be in the fence's pack"
    );
}

/// A fenced PUT lands in that fence's write ledger, and the ledger is a
/// read authority: the fence reads back the tree it just wrote even though
/// no roots claim names it (it did not exist at mint time), while another
/// fence is still refused.
///
/// Mutations killed: drop the ledger arm in `authorize_tree` (or the append
/// in `put_tree`) and the owner's read-back answers 403; widen the arm past
/// the token's own fence and the OTHER fence's 403 assertion fails.
#[tokio::test]
async fn a_fenced_tree_put_is_ledgered_and_authorizes_that_fences_own_read_back() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let token = h.step_token("r1", "build", "a1");

    let blob = b"the drain wrote this".to_vec();
    let blob_hash = hash_hex(&blob);
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "out.txt",
        TreeTarget::Blob(BlobHash(blob_hash.clone())),
    )])
    .expect("canonical tree");
    let (status, body) = h
        .put_raw_as(&token, &format!("/v1/cas/blobs/{blob_hash}"), blob)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = h
        .put_raw_as(
            &token,
            &format!("/v1/cas/trees/{}", tree_hash.0),
            tree_bytes,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, body) = h
        .call_as(
            &token,
            "GET",
            &format!("/v1/cas/trees/{}", tree_hash.0),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the fence must read back the tree its own PUT ledgered: {body}"
    );

    let other = h.step_token("r2", "build", "a1");
    let (status, _) = h
        .call_as(
            &other,
            "GET",
            &format!("/v1/cas/trees/{}", tree_hash.0),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "another fence holds neither the root claim nor the ledger line"
    );
}

/// The ledger arm authorizes ONLY the single-tree GET of the exact ledgered
/// hash — never `/flat`. `put_tree` appends the ledger without verifying a
/// tree's children, so a fence can PUT a parent naming a FOREIGN tree hash
/// it merely learned; if the ledger vouched for `/flat`, that one PUT would
/// let the fence walk the whole foreign subtree server-side (tiered, cold
/// fall-through). A roots-claim token keeps `/flat` — the fetch init
/// container's path — so the restriction cannot regress the feed.
///
/// Mutation killed: dropping the `TreeRead` restriction in `authorize_tree`
/// (letting the ledger arm answer for `/flat`) turns the 403 below into a
/// 200 over content this fence never wrote.
#[tokio::test]
async fn a_ledgered_parent_naming_a_foreign_tree_gets_single_reads_but_never_flat() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };

    // A foreign fence's content: a blob and the tree naming it.
    let foreign = h.step_token("r0", "seed", "a1");
    let blob = b"not yours".to_vec();
    let blob_hash = hash_hex(&blob);
    let (foreign_tree, foreign_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "secret.txt",
        TreeTarget::Blob(BlobHash(blob_hash.clone())),
    )])
    .expect("canonical foreign tree");
    let (status, body) = h
        .put_raw_as(&foreign, &format!("/v1/cas/blobs/{blob_hash}"), blob)
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (status, body) = h
        .put_raw_as(
            &foreign,
            &format!("/v1/cas/trees/{}", foreign_tree.0),
            foreign_bytes,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // The probing fence PUTs a parent that NAMES the foreign tree. The PUT
    // is legal (children are deliberately unverified) and ledgers the
    // parent for this fence.
    let prober = h.step_token("r1", "build", "a1");
    let (parent_tree, parent_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "stolen",
        TreeTarget::Tree(foreign_tree.clone()),
    )])
    .expect("canonical parent tree");
    let (status, body) = h
        .put_raw_as(
            &prober,
            &format!("/v1/cas/trees/{}", parent_tree.0),
            parent_bytes,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // The single GET of the exact ledgered hash: the drain's read-back,
    // still authorized.
    let (status, body) = h
        .call_as(
            &prober,
            "GET",
            &format!("/v1/cas/trees/{}", parent_tree.0),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the ledger must still authorize the single GET of the ledgered hash: {body}"
    );

    // `/flat` of the same ledgered hash: refused — the walk would cross
    // into the foreign subtree.
    let (status, body) = h
        .call_as(
            &prober,
            "GET",
            &format!("/v1/cas/trees/{}/flat", parent_tree.0),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a ledger line must not authorize a /flat walk: {body}"
    );

    // A roots-claim token (the fetch init container's shape) keeps `/flat`.
    let flat_reader = workspace_token::mint(
        b"export-secret",
        &workspace_token::step_claims(
            Fence {
                run: "r9".into(),
                step: "reader".into(),
                attempt: "a1".into(),
            },
            i64::MAX / 2,
            vec![parent_tree.0.clone()],
        ),
    );
    let (status, body) = h
        .call_as(
            &flat_reader,
            "GET",
            &format!("/v1/cas/trees/{}/flat", parent_tree.0),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a roots-claim token must keep /flat — that is the feed path: {body}"
    );
}

/// `/have` never appends the ledger: a probe naming hashes is a question,
/// not a write, and a `/have`-ledger would let any fence launder foreign
/// hashes into read authority (the exact reason the drain's tree dedup is
/// disabled client-side). Proven at both grains — `authorize_tree` still
/// refuses the probed hash, and the fence's ledger itself does not contain
/// it.
///
/// Mutation killed: a future append-on-have in the `/have` handler.
#[tokio::test]
async fn a_have_probe_never_appends_the_ledger() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };

    // Foreign content, present in warm.
    let foreign = h.step_token("r0", "seed", "a1");
    let foreign_root = seed_fenced_snapshot(&h, &foreign).await;

    // The probing fence asks /have about it, and is told nothing about
    // another Run's tree on either axis (git-bug 0543d7c). What this test
    // pins besides is that asking cost the prober nothing.
    let prober = h.step_token("r1", "build", "a1");
    let (status, body) = h
        .call_as(
            &prober,
            "POST",
            "/v1/cas/have",
            Some(serde_json::json!({ "blobs": [], "trees": [foreign_root] })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let answer: serde_json::Value = serde_json::from_str(&body).expect("have body");
    assert_eq!(
        answer["missing_trees"],
        serde_json::json!([foreign_root]),
        "an unpacked tree is durable-missing whoever asks: {body}"
    );
    assert_eq!(
        answer["missing_warm"],
        serde_json::json!([foreign_root]),
        "warm holds it, but a fence is not told so: {body}"
    );

    // … and gains nothing: the read is still refused, and the ledger file
    // itself lacks the hash.
    let (status, _) = h
        .call_as(
            &prober,
            "GET",
            &format!("/v1/cas/trees/{foreign_root}"),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a /have probe must not mint read authority"
    );
    let ledger = read_ledger(
        &h.state,
        &Fence {
            run: "r1".into(),
            step: "build".into(),
            attempt: "a1".into(),
        },
    )
    .await
    .expect("read the prober's ledger");
    assert!(
        !ledger.contains(&foreign_root),
        "the /have probe must leave no ledger line behind"
    );
}

/// A drain record naming a root the fence never wrote is refused, naming
/// the address. The parent snapshot IS in warm — that is the point: content
/// existing is not content *owned*, or any Step could publish any snapshot
/// whose hash it learned.
///
/// Mutation killed: drop the ledger-membership validation in `post_drain`
/// and this cross-fence hash-naming answers 200.
#[tokio::test]
async fn a_drain_record_naming_an_unledgered_root_is_refused_naming_it() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let token = h.step_token("r1", "build", "a1");
    let (status, body) = h
        .call_as(
            &token,
            "POST",
            "/v1/drains",
            Some(drain_record_body(&h.parent.root.0)),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.contains(&h.parent.root.0) && body.contains("ledger"),
        "the refusal must name the first missing address: {body}"
    );
}

/// A drain record whose blob closure is incomplete is refused: the tree is
/// PUT (and ledgered) but the 25 blobs it names never arrived. The refusal
/// counts them all and names 20, and leaves no receipt in the store: the
/// fence has a sealed pack (its tree's), so a receipt written before the gate
/// would be there. Once the blobs are sent, the next POST leaves one.
///
/// Mutations killed: gate on trees only, by skipping the blobs in
/// `post_drain`'s durable-presence gate (the first POST answers 200 over a
/// snapshot the Depot cannot serve); write the commit pack before the gate
/// (git-bug 79c7855); name every lost member (a body of megabytes).
#[tokio::test]
async fn a_drain_record_with_an_incomplete_blob_closure_is_refused() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let token = h.step_token("r1", "build", "a1");
    let key = fence_key(&Fence {
        run: "r1".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });

    let blobs: Vec<(String, Vec<u8>)> = (0..25)
        .map(|i| format!("sent late {i}").into_bytes())
        .map(|bytes| (hash_hex(&bytes), bytes))
        .collect();
    let entries = blobs
        .iter()
        .enumerate()
        .map(|(i, (hash, _))| {
            TreeEntry::new(
                format!("f{i:02}.txt"),
                TreeTarget::Blob(BlobHash(hash.clone())),
            )
        })
        .collect();
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(entries).expect("canonical tree");
    let (status, body) = h
        .put_raw_as(
            &token,
            &format!("/v1/cas/trees/{}", tree_hash.0),
            tree_bytes,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let record = drain_record_body(&tree_hash.0);
    let (status, body) = h
        .call_as(&token, "POST", "/v1/drains", Some(record.clone()))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let refusal: serde_json::Value = serde_json::from_str(&body).expect("a 422 with a code");
    let detail = refusal["detail"].as_str().expect("detail");
    let mut lost: Vec<String> = blobs
        .iter()
        .map(|(hash, _)| format!("blob {hash}"))
        .collect();
    lost.sort_unstable();
    assert!(detail.contains(" 25 member(s) "), "{detail}");
    assert!(
        detail.ends_with(&format!(": {}, and 5 more", lost[..20].join(", "))),
        "the refusal names the first 20 absent blobs: {detail}"
    );
    assert_no_receipt(&h, &key).await;

    for (hash, bytes) in blobs {
        let (status, body) = h
            .put_raw_as(&token, &format!("/v1/cas/blobs/{hash}"), bytes)
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = h.call_as(&token, "POST", "/v1/drains", Some(record)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_one_receipt(&h, &key, "after the retry").await;
}

/// The commit packs the store holds for one fence, whatever the index says.
async fn receipts_in_store(h: &DepotHarness, key: &str) -> Vec<scarab_storage::StoredObject> {
    h.cold
        .list_objects(&format!("packs/{key}"))
        .await
        .expect("list the fence's packs")
        .into_iter()
        .filter(|object| object.key.contains("/commit"))
        .collect()
}

async fn receipt_rows(h: &DepotHarness, key: &str) -> Vec<(String, i64)> {
    sqlx::query_as(
        "SELECT pack_key, bytes FROM depot_packs WHERE fence_key = $1 AND kind = 'commit'",
    )
    .bind(key)
    .fetch_all(&h.state.db)
    .await
    .expect("read the fence's commit pack rows")
}

/// A refused POST left no commit pack: no object, and no row.
async fn assert_no_receipt(h: &DepotHarness, key: &str) {
    let objects = receipts_in_store(h, key).await;
    assert!(objects.is_empty(), "a refused POST left {objects:?}");
    let rows = receipt_rows(h, key).await;
    assert!(rows.is_empty(), "a refused POST left {rows:?}");
}

/// The fence has one receipt: the one commit pack in the store is the one its
/// row names, of the row's size, and it lists every body pack the fence
/// committed.
async fn assert_one_receipt(h: &DepotHarness, key: &str, case: &str) {
    let rows = receipt_rows(h, key).await;
    let [(row_key, row_bytes)] = rows.as_slice() else {
        panic!("{case}: one commit row, not {rows:?}");
    };
    let objects = receipts_in_store(h, key).await;
    let [object] = objects.as_slice() else {
        panic!("{case}: one commit pack in the store, not {objects:?}");
    };
    assert_eq!(&object.key, row_key, "{case}: the row names the object");
    assert_eq!(object.size as i64, *row_bytes, "{case}: the row's size");

    let receipt = h.cold.get(row_key).await.expect("read the commit pack");
    let receipt: serde_json::Value = serde_json::from_slice(&receipt).expect("receipt JSON");
    let mut named: Vec<String> = receipt["packs"]
        .as_array()
        .expect("packs")
        .iter()
        .map(|pack| pack["key"].as_str().expect("key").to_string())
        .collect();
    let mut committed: Vec<String> = sqlx::query_scalar(
        "SELECT pack_key FROM depot_packs WHERE fence_key = $1 AND kind = 'body' AND committed",
    )
    .bind(key)
    .fetch_all(&h.state.db)
    .await
    .expect("read the fence's body packs");
    named.sort_unstable();
    committed.sort_unstable();
    assert!(!committed.is_empty(), "{case}: the drain committed packs");
    assert_eq!(named, committed, "{case}: the receipt lists every pack");
}

/// Two POSTs of one fence reach two replicas, and both write a commit pack
/// before one of them commits. Whichever object lands last, the receipt that
/// stays is the winner's: its row names it, and it lists every pack of the
/// fence.
///
/// - `loser stores last`: the loser's receipt is built, then the winner posts
///   and commits one pack more, then the loser's receipt is stored.
/// - `loser stores first`: the winner posts after the loser's receipt is
///   stored, and before the loser's transaction.
/// - `equal receipts`: as the first, with nothing more in the winner's drain.
///
/// Mutations killed: one key for all POSTs of a fence (git-bug 79c7855: in the
/// first case the loser's receipt replaces the winner's and lacks its pack);
/// a key made of the receipt's hash (in the last case the loser, cleaning up,
/// deletes the winner's); a loser that leaves its receipt behind (two objects
/// in every case).
#[tokio::test]
async fn two_posts_of_one_fence_leave_the_winners_receipt() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let warm = h.tmp.path().join("warm-loser");
    std::fs::create_dir_all(&warm).expect("mkdir");
    let store = StallingStore::over(&h.tmp.path().join("cold"));
    let before_commit = store.before_commit.clone();
    let loser = open_state(
        &warm,
        Arc::new(S3Storage::with_backend("stalling", Arc::new(store))),
        b"export-secret".to_vec(),
        h.state.db.clone(),
    )
    .expect("open a second replica");

    for (case, loser_stores_last, winner_has_more) in [
        ("loser stores last", true, true),
        ("loser stores first", false, true),
        ("equal receipts", true, false),
    ] {
        let token = h.step_token("r-two", case, "a1");
        let key = fence_key(&Fence {
            run: "r-two".into(),
            step: case.into(),
            attempt: "a1".into(),
        });
        let root = seed_snapshot_on(&loser, &token).await;
        if winner_has_more {
            let more = format!("only the winner packs this: {case}").into_bytes();
            let (status, body) = h
                .put_raw_as(&token, &format!("/v1/cas/blobs/{}", hash_hex(&more)), more)
                .await;
            assert!(status.is_success(), "{case}: {body}");
        }

        let (told, answer) = tokio::sync::oneshot::channel();
        let winner_posts = {
            let (state, token, root) = (h.state.clone(), token.clone(), root.clone());
            async move {
                let record = drain_record_body(&root);
                let _ =
                    told.send(call_on(&state, &token, "POST", "/v1/drains", Some(record)).await);
            }
        };
        if loser_stores_last {
            before_commit.run(winner_posts);
        } else {
            *AFTER_DRAIN_GATE_HOOK
                .lock()
                .unwrap_or_else(PoisonError::into_inner) =
                Some((key.clone(), Box::new(move |_| Box::pin(winner_posts))));
        }

        let record = drain_record_body(&root);
        let (status, body) = call_on(&loser, &token, "POST", "/v1/drains", Some(record)).await;
        let (won, won_body) = answer
            .await
            .expect("the winner posted inside the loser's POST");
        assert_eq!(won, StatusCode::OK, "{case}: {won_body}");
        assert_eq!(status, StatusCode::CONFLICT, "{case}: {body}");
        assert_one_receipt(&h, &key, case).await;
    }
}

/// PUT one fence's complete little snapshot — blob, then tree — and answer
/// its root. The 200s are asserted inside.
pub(super) async fn seed_fenced_snapshot(h: &DepotHarness, token: &str) -> String {
    seed_snapshot_on(&h.state, token).await
}

/// [`seed_fenced_snapshot`] against the replica `state` is.
async fn seed_snapshot_on(state: &WorkspaceState, token: &str) -> String {
    let blob = b"drained output".to_vec();
    let blob_hash = hash_hex(&blob);
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "result.txt",
        TreeTarget::Blob(BlobHash(blob_hash.clone())),
    )])
    .expect("canonical tree");
    let uri = format!("/v1/cas/blobs/{blob_hash}");
    let (status, body) = put_on(state, token, &uri, blob, None).await;
    assert!(status.is_success(), "seed blob: {body}");
    let uri = format!("/v1/cas/trees/{}", tree_hash.0);
    let (status, body) = put_on(state, token, &uri, tree_bytes, None).await;
    assert!(status.is_success(), "seed tree: {body}");
    tree_hash.0.clone()
}

/// Timing harness for ticket `1d4b3ce` — NOT a correctness gate, and
/// deliberately env-gated (`SCARAB_TEST_DRAIN_TIMING=1`) so the regular
/// suite never pays for a ~20k-file fixture. It measures exactly the
/// phase the ticket names: [`validate_drain_closure`] over a snapshot of
/// 20 × 10 × 100 = 20,000 blobs under 221 nested trees, every tree in warm
/// (the fresh-drain shape). Seeded directly onto the warm volume + an in-memory ledger
/// set — the same state the PUT routes leave behind — because posting a
/// real 20k-file drain through the router would time the uploads, not
/// the validation.
#[tokio::test]
async fn timing_validate_drain_closure_over_a_20k_file_snapshot() {
    if std::env::var("SCARAB_TEST_DRAIN_TIMING").as_deref() != Ok("1") {
        eprintln!(
            "SKIPPED (timing harness, ticket 1d4b3ce): set \
                 SCARAB_TEST_DRAIN_TIMING=1 to run"
        );
        return;
    }
    // Opted in, so the live-tier rule applies: a missing prerequisite
    // must PANIC — a silent return here would pass green having
    // measured nothing.
    let h = DepotHarness::start().await.expect(
        "SCARAB_TEST_DRAIN_TIMING=1 requires SCARAB_TEST_DATABASE_URL — \
             the timing harness must not pass green without measuring",
    );
    let warm = h.tmp.path().join("warm");
    std::fs::create_dir_all(warm.join("blobs")).expect("mkdir blobs");
    std::fs::create_dir_all(warm.join("trees")).expect("mkdir trees");

    let mut ledger: HashSet<String> = HashSet::new();
    let mut files = 0usize;
    let mut seed_tree = |entries: Vec<TreeEntry>| -> TreeHash {
        let (hash, bytes) = scarab_storage::canonical_tree(entries).expect("canonical tree");
        std::fs::write(warm.join("trees").join(&hash.0), &bytes).expect("write tree");
        ledger.insert(hash.0.clone());
        hash
    };
    let mut dirs: Vec<TreeEntry> = Vec::new();
    for d in 0..20 {
        let mut subs: Vec<TreeEntry> = Vec::new();
        for s in 0..10 {
            let mut leaves: Vec<TreeEntry> = Vec::new();
            for f in 0..100 {
                let content = format!("blob {d}/{s}/{f}");
                let hash = hash_hex(content.as_bytes());
                std::fs::write(warm.join("blobs").join(&hash), content.as_bytes())
                    .expect("write blob");
                leaves.push(TreeEntry::new(
                    format!("f{f:03}.txt"),
                    TreeTarget::Blob(BlobHash(hash)),
                ));
                files += 1;
            }
            let sub = seed_tree(leaves);
            subs.push(TreeEntry::new(format!("s{s:02}"), TreeTarget::Tree(sub)));
        }
        let dir = seed_tree(subs);
        dirs.push(TreeEntry::new(format!("d{d:02}"), TreeTarget::Tree(dir)));
    }
    let root = seed_tree(dirs);
    let trees_seeded = ledger.len();

    for round in 0..5 {
        let started = std::time::Instant::now();
        let verdict = validate_drain_closure(&h.state, &ledger, &root.0)
            .await
            .expect("validation must not error");
        let elapsed = started.elapsed();
        let ClosureVerdict::Complete { trees, blobs } = verdict else {
            panic!("the seeded closure is complete by construction");
        };
        assert_eq!(blobs.len(), files, "every seeded blob is in the closure");
        assert_eq!(trees.len(), trees_seeded, "every seeded tree is walked");
        eprintln!(
            "1d4b3ce validate_drain_closure round {round}: {files} files, \
                 {trees_seeded} trees -> {:.1} ms",
            elapsed.as_secs_f64() * 1000.0
        );
    }
}

/// A success record is write-once; an error record is not.
///
/// Mutations killed: drop the 409 arm in `post_drain` and the second
/// success POST answers 200 (a stale retry overwriting a good record);
/// seal error records too and the error→success upgrade answers 409,
/// stranding the retried drain that finally worked.
#[tokio::test]
async fn a_success_record_is_write_once_and_an_error_record_is_overwritable() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };

    // Fence 1: success, then a stale retry.
    let f1 = h.step_token("r1", "build", "a1");
    let root = seed_fenced_snapshot(&h, &f1).await;
    let (status, body) = h
        .call_as(&f1, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = h
        .call_as(&f1, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a second success POST for the same fence must 409: {body}"
    );

    // Fence 2: an error record first — no closure to validate — then the
    // retried drain's success record over it.
    let f2 = h.step_token("r1", "build", "a2");
    let error_record = serde_json::json!({
        "root": "", "pruned_root": null, "identity": null,
        "files": 0, "tree_bytes": 0, "blobs_uploaded": 0, "bytes_uploaded": 0,
        "have_hits": 0, "ingest_ms": 0, "prune_ms": 0,
        "error": { "kind": "Ingest", "detail": "the depot hung up" }
    });
    let (status, body) = h
        .call_as(&f2, "POST", "/v1/drains", Some(error_record))
        .await;
    assert_eq!(status, StatusCode::OK, "an error record deposits: {body}");
    let root2 = seed_fenced_snapshot(&h, &f2).await;
    let (status, body) = h
        .call_as(&f2, "POST", "/v1/drains", Some(drain_record_body(&root2)))
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a success record must overwrite an error record: {body}"
    );
    let record = h.json("GET", &drains_uri("r1", "build", "a2"), None).await;
    assert_eq!(record["root"], serde_json::json!(root2));
    assert!(
        record["error"].is_null(),
        "the stored record is the success, not the error: {record}"
    );
}

/// The Depot commits a drain's record and the connection closes before
/// Postgres answers the COMMIT. The Step gets an error, uploads and posts
/// again as `scarab-wsfetch` does, and gets the 409 it takes for success: the
/// record of the first POST stands. Each other write of the POST loses its
/// answer in turn too, and the drain still ends recorded.
///
/// Mutation killed: let a success record replace a success record. The second
/// POST answers 200, and one Attempt has recorded two drains.
#[tokio::test]
async fn a_drain_whose_commit_answer_is_lost_is_recorded_once() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let cut = scarab_testkit::PgCut::before(&swap_db(&h.pg.admin_url, &h.pg.dbname)).await;
    let mut state = h.state.clone();
    state.db = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(5))
        .connect(cut.url())
        .await
        .expect("connect through the proxy");

    let mut told_by_409 = 0;
    for n in 1.. {
        let attempt = format!("a{n}");
        let token = h.step_token("rl", "build", &attempt);
        let post = async |lose: u32| {
            let root = seed_snapshot_on(&state, &token).await;
            cut.arm(lose);
            let body = Some(drain_record_body(&root));
            let (status, body) = call_on(&state, &token, "POST", "/v1/drains", body).await;
            (root, status, body)
        };
        let (root, status, body) = post(n).await;
        let Some(lost) = cut.lost() else {
            assert_eq!(status, StatusCode::OK, "nothing was lost: {body}");
            assert!(n > 1, "the POST wrote nothing");
            break;
        };
        if status != StatusCode::OK {
            assert!(status.is_server_error(), "lost {lost}: {status} {body}");
            let (_, again, body) = post(0).await;
            match again {
                StatusCode::OK => {}
                StatusCode::CONFLICT => told_by_409 += 1,
                other => panic!("lost {lost}: the second POST answered {other}: {body}"),
            }
        }
        let record = h
            .json("GET", &drains_uri("rl", "build", &attempt), None)
            .await;
        assert_eq!(record["root"], serde_json::json!(root), "lost {lost}");
        assert!(record["error"].is_null(), "lost {lost}: {record}");
    }
    assert_eq!(
        told_by_409, 1,
        "one write of the POST is the record's COMMIT"
    );
}

/// Write-once holds inside the record transaction too (git-bug 10502a1):
/// an error POST that passed the 409 read before a success record
/// committed must not overwrite it. The window between the read and the
/// transaction is a few queries wide, so the success record is written in
/// it through the after-gate hook rather than by a scheduled race.
///
/// Mutation killed: make the record upsert unconditional again and the
/// error POST answers 200, replacing the success record.
#[tokio::test]
async fn an_error_post_that_raced_a_success_record_gets_409_and_changes_nothing() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let token = h.step_token("rw", "build", "a1");
    let key = fence_key(&Fence {
        run: "rw".into(),
        step: "build".into(),
        attempt: "a1".into(),
    });
    let success_root = "a".repeat(64);
    {
        let key_for_hook = key.clone();
        let record = drain_record_body(&success_root);
        *AFTER_DRAIN_GATE_HOOK
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((
            key.clone(),
            Box::new(move |pool: sqlx::PgPool| {
                Box::pin(async move {
                    sqlx::query(
                        "INSERT INTO depot_drain_records \
                             (fence_key, run, step, attempt, version, posted_at, record) \
                         VALUES ($1, 'rw', 'build', 'a1', 1, \
                                 EXTRACT(EPOCH FROM now())::bigint, $2)",
                    )
                    .bind(&key_for_hook)
                    .bind(&record)
                    .execute(&pool)
                    .await
                    .expect("hook: commit the racing success record");
                })
            }),
        ));
    }

    let error_record = serde_json::json!({
        "root": "", "pruned_root": null, "identity": null,
        "files": 0, "tree_bytes": 0, "blobs_uploaded": 0, "bytes_uploaded": 0,
        "have_hits": 0, "ingest_ms": 0, "prune_ms": 0,
        "error": { "kind": "Ingest", "detail": "the depot hung up" }
    });
    let (status, body) = h
        .call_as(&token, "POST", "/v1/drains", Some(error_record))
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an error POST must not replace a success record: {body}"
    );
    let record = h.json("GET", &drains_uri("rw", "build", "a1"), None).await;
    assert!(
        record["error"].is_null(),
        "the stored record is still the success: {record}"
    );
    assert_eq!(record["root"], serde_json::json!(success_root));
}

/// The record read is Browse-gated, and the record survives a Depot
/// restart — the disk is the truth, because the control plane may not have
/// consumed it yet when the process dies.
///
/// Mutations killed: drop the Browse gate on `get_drain` and the fence
/// token's read answers 200 (another fence's addresses served to a Pod);
/// hold records in memory instead of on disk and the re-opened state 404s.
#[tokio::test]
async fn a_drain_record_is_browse_read_only_and_survives_a_restart() {
    use tower::ServiceExt;

    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let f1 = h.step_token("r1", "build", "a1");
    let root = seed_fenced_snapshot(&h, &f1).await;
    let (status, body) = h
        .call_as(&f1, "POST", "/v1/drains", Some(drain_record_body(&root)))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, _) = h
        .call_as(&f1, "GET", &drains_uri("r1", "build", "a1"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a fence token must not read drain records — Browse only"
    );
    let record = h.json("GET", &drains_uri("r1", "build", "a1"), None).await;
    assert_eq!(record["root"], serde_json::json!(root));

    // The restart: a NEW state over the SAME directories, exactly as the
    // binary would reopen them.
    let reopened = open_state(
        &h.tmp.path().join("warm"),
        h.cold.clone(),
        b"export-secret".to_vec(),
        // The SAME database, deliberately: a restarted replica — or a
        // DIFFERENT one behind the ClusterIP — shares the control plane's
        // Postgres, which is the whole point of ADR-0067 part 2.
        h.state.db.clone(),
    )
    .expect("reopen the workspace state over the same volume");
    let request = axum::http::Request::builder()
        .method("GET")
        .uri(drains_uri("r1", "build", "a1"))
        .header(WORKSPACE_TOKEN_HEADER, &h.token)
        .body(Body::empty())
        .expect("request");
    let response = build_router(reopened)
        .oneshot(request)
        .await
        .expect("response");
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a restart must not forget a drain record the control plane has not consumed"
    );
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let record: serde_json::Value = serde_json::from_slice(&bytes).expect("record JSON");
    assert_eq!(record["root"], serde_json::json!(root));
}

/// The restart window (R1): the drain's PUTs went through router A, whose
/// process then died — warm (the PVC) and the write ledger (Postgres)
/// both survive, the in-memory pack session does not. The record POST
/// arrives at the restarted router, `seal_fence_bodies` finds no session,
/// and before the durable-presence gate the old validation (warm + ledger)
/// passed — committing a SUCCESS record with zero pack rows behind it.
///
/// Mutation killed: drop the durable-closure check in `post_drain` and
/// this POST answers 200 over durable evidence that does not exist.
#[tokio::test]
async fn a_restart_that_lost_the_pack_session_refuses_the_success_record() {
    use tower::ServiceExt;

    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let f1 = h.step_token("r1", "build", "a1");
    let root = seed_fenced_snapshot(&h, &f1).await;

    // The restart: a FRESH state over the SAME warm volume and the SAME
    // database — an empty pack-session map, exactly what the binary
    // reopens with.
    let reopened = open_state(
        &h.tmp.path().join("warm"),
        h.cold.clone(),
        b"export-secret".to_vec(),
        h.state.db.clone(),
    )
    .expect("reopen the workspace state over the same volume");
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/drains")
        .header(WORKSPACE_TOKEN_HEADER, &f1)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&drain_record_body(&root)).expect("body"),
        ))
        .expect("request");
    let response = build_router(reopened.clone())
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = String::from_utf8_lossy(&bytes).to_string();
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a success record over a lost pack session must be refused: {body}"
    );
    assert!(
        body.contains("drain state lost"),
        "the refusal must say the drain state is gone: {body}"
    );
    assert!(
        body.contains(&root),
        "the refusal must name the missing address: {body}"
    );

    // And nothing committed — the re-driven drain starts from a clean slate.
    let record = read_drain_record(
        &reopened,
        &Fence {
            run: "r1".into(),
            step: "build".into(),
            attempt: "a1".into(),
        },
    )
    .await
    .expect("read the (absent) drain record");
    assert!(record.is_none(), "a refused record must not be persisted");
}

/// The reclaim race (git-bug ad79c90, slice 0): the durable-presence gate
/// passes against the fence's STAGED rows, and a pack-reclaim pass then
/// deletes exactly those rows before the record transaction begins. The
/// pre-slice-0 outcome was a 200 over a success record backed by zero
/// member rows — silent committed loss once the bytes go. The in-txn
/// claim (strictly after the committed-flip UPDATE) must catch the absence: 422
/// re-drive, NOTHING persisted.
///
/// The window is a few queries wide, so the interleaving is CONSTRUCTED,
/// not scheduled (the repo's concurrency-test lesson): a fence-keyed
/// one-shot hook in `post_drain` runs the reclaimer's DELETE shape inside
/// the exact window between the gate and `begin()`.
///
/// Mutations killed: ignore what the claim finds missing and this POST answers 200 —
/// with a drain record on disk and zero member rows behind it; keep the commit
/// pack of the rolled-back POST, and the store holds a receipt no row names.
#[tokio::test]
async fn a_reclaim_between_the_gate_and_the_record_txn_is_caught_inside_the_txn() {
    use tower::ServiceExt;

    let Some(h) = DepotHarness::start().await else {
        return;
    };
    let fence = Fence {
        run: "r-race".into(),
        step: "build".into(),
        attempt: "a1".into(),
    };
    let f1 = h.step_token("r-race", "build", "a1");
    let root = seed_fenced_snapshot(&h, &f1).await;
    let key = fence_key(&fence);

    // Seal the open pack so its rows are STAGED (committed = FALSE) — the
    // state a Depot restart leaves behind.
    let session = pack_session(&h.state, &key);
    session
        .lock()
        .await
        .seal_open()
        .await
        .expect("seal the open pack");
    let staged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM depot_packs WHERE fence_key = $1 AND NOT committed",
    )
    .bind(&key)
    .fetch_one(&h.state.db)
    .await
    .expect("count staged packs");
    assert!(staged > 0, "precondition: the seal must have staged rows");

    // The restart: a fresh state over the same volume and database — the
    // in-memory session is gone, so the gate can only pass via the staged
    // rows the hook below is about to delete.
    let reopened = open_state(
        &h.tmp.path().join("warm"),
        h.cold.clone(),
        b"export-secret".to_vec(),
        h.state.db.clone(),
    )
    .expect("reopen the workspace state over the same volume");

    // Arm the window: the reclaimer's own DELETE shape (members, then
    // packs — NOT committed only), run between the gate and the txn.
    {
        let key_for_hook = key.clone();
        *AFTER_DRAIN_GATE_HOOK
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((
            key.clone(),
            Box::new(move |pool: sqlx::PgPool| {
                Box::pin(async move {
                    sqlx::query(
                        "DELETE FROM depot_pack_members m USING depot_packs p \
                             WHERE m.pack_key = p.pack_key \
                               AND p.fence_key = $1 AND NOT p.committed",
                    )
                    .bind(&key_for_hook)
                    .execute(&pool)
                    .await
                    .expect("hook: delete staged members");
                    sqlx::query("DELETE FROM depot_packs WHERE fence_key = $1 AND NOT committed")
                        .bind(&key_for_hook)
                        .execute(&pool)
                        .await
                        .expect("hook: delete staged packs");
                })
            }),
        ));
    }

    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/drains")
        .header(WORKSPACE_TOKEN_HEADER, &f1)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            serde_json::to_vec(&drain_record_body(&root)).expect("body"),
        ))
        .expect("request");
    let response = build_router(reopened.clone())
        .oneshot(request)
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let body = String::from_utf8_lossy(&bytes).to_string();

    // The hook must actually have fired, or this test asserted nothing.
    assert!(
        AFTER_DRAIN_GATE_HOOK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none(),
        "the window hook must have been consumed by this POST"
    );
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a reclaim inside the gate→txn window must be caught by the in-txn \
             claim: {body}"
    );
    assert!(
        body.contains(DRAIN_STATE_INCOMPLETE_CODE),
        "the refusal must carry the machine-readable retry code: {body}"
    );

    // NOTHING persisted: no record, and the rolled-back transaction left
    // no pack rows behind (the commit-pack row died with the rollback).
    let record = read_drain_record(&reopened, &fence)
        .await
        .expect("read the (absent) drain record");
    assert!(record.is_none(), "a refused record must not be persisted");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM depot_packs WHERE fence_key = $1")
        .bind(&key)
        .fetch_one(&reopened.db)
        .await
        .expect("count pack rows");
    assert_eq!(
        rows, 0,
        "the rolled-back transaction must persist no pack rows"
    );
    // This POST had passed the gate and written its commit pack.
    assert_no_receipt(&h, &key).await;

    // The re-driven drain sends everything again, and leaves one receipt.
    seed_snapshot_on(&reopened, &f1).await;
    let record = drain_record_body(&root);
    let (status, body) = call_on(&reopened, &f1, "POST", "/v1/drains", Some(record)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_one_receipt(&h, &key, "after the re-drive").await;
}
