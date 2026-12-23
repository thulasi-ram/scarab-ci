//! ADR-0067 slice 3: the pack is the record.

use scarab_executor_k8s::workspace_token::{self, Fence};
use scarab_storage::TreeHash;
use scarab_workspace_client::{DrainPostOutcome, DrainRecord, IngestReport, MemoCas};

use crate::harness::{
    build_workspace, commit_pack_key, far_future, member_rows_for, tagged, Harness, SECRET,
};

/// The whole slice in one arc: a drain trimmed by `outputs:` streams exactly
/// its pruned closure into packs; the drain record commits the index; and a
/// SECOND replica whose warm has never held a byte serves every published
/// address by ranged reads into the shared bucket — while the build scratch
/// never enters the durable index at all, and `/have` confirms nothing is
/// left for any second pass.
///
/// Mutations killed: dropping the pod's labels (junk lands in the index — the
/// junk assertion fires); packing without the index transaction (replica B
/// 404s); labelling by upload order instead of the pruned closure (either
/// assertion); `/have` answering warm instead of the durable index (the
/// closing assertions fire).
#[tokio::test(flavor = "multi_thread")]
async fn a_pruned_drain_packs_its_closure_and_a_cold_replica_serves_every_address() {
    use scarab_storage::content::ContentSource;
    use scarab_storage::{BlobHash, Cas};

    let Some(a) = Harness::start().await else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    build_workspace(ws.path());
    let declared = vec!["src".to_string(), "plain.txt".to_string()];

    // The drain exactly as `scarab-wsfetch drain` composes it.
    let helper = a.fence_client();
    let report = helper
        .drain_ingest_report(ws.path().to_str().unwrap(), &declared, &[])
        .await
        .expect("drain ingest with labels");
    let memo = MemoCas::new(&helper, report.trees);
    let pruned = scarab_storage::prune_tree(&memo, &report.snapshot.root, &declared)
        .await
        .expect("prune");
    let identity = scarab_storage::content_identity(&memo, &pruned)
        .await
        .expect("identity");
    helper
        .post_drain_record(&DrainRecord {
            root: report.snapshot.root.0.clone(),
            pruned_root: Some(pruned.0.clone()),
            identity: Some(identity.0),
            files: report.files,
            tree_bytes: report.tree_bytes,
            blobs_uploaded: report.blobs_uploaded,
            bytes_uploaded: report.bytes_uploaded,
            have_hits: report.have_hits,
            ingest_ms: 7,
            prune_ms: 2,
            cache_roots: Default::default(),
            error: None,
        })
        .await
        .expect("post drain record");

    // The index rows exist — body pack(s) plus the commit pack, this fence's.
    let fence_key = scarab_workspace_client::drain_fence_key("run-1", "build", "a1");
    let packs: Vec<(String, String)> =
        sqlx::query_as("SELECT pack_key, kind FROM depot_packs WHERE fence_key = $1")
            .bind(&fence_key)
            .fetch_all(&a.pool)
            .await
            .expect("pack rows");
    assert!(
        packs.iter().any(|(_, kind)| kind == "body"),
        "at least one body pack row: {packs:?}"
    );
    // …and the commit pack is a real object in the bucket, written before the
    // rows that name it.
    use scarab_storage::ObjectStore as _;
    a.cold_store
        .get(&commit_pack_key(&a.pool, &fence_key).await)
        .await
        .expect("the commit pack object exists in the bucket");

    // The published closure is in the index; the scratch is not. The labels
    // were computed from the pruned closure, not from upload order.
    let kept_blob = scarab_storage::sha256_hex(b"fn main() {}");
    let junk_blob = scarab_storage::sha256_hex(&vec![7u8; 4096]);
    assert!(
        member_rows_for(&a.pool, &pruned.0).await > 0,
        "the pruned root tree must be a durable pack member"
    );
    assert!(
        member_rows_for(&a.pool, &kept_blob).await > 0,
        "a blob under a declared output must be a durable pack member"
    );
    assert_eq!(
        member_rows_for(&a.pool, &junk_blob).await,
        0,
        "build scratch (target/junk.bin) must NOT enter the durable index — it was \
         labelled cache-only and stays a warm-only convenience"
    );
    assert_eq!(
        member_rows_for(&a.pool, &report.snapshot.root.0).await,
        0,
        "the UNPRUNED root names the scratch and is not published — cache-only, not packed"
    );

    // A second replica: empty warm, shared database, shared bucket. Every
    // published address must answer through it — ranged reads into the packs.
    let b = a.replica().await;
    let reader = b.browse_client();
    let entries = reader
        .tree_entries(&pruned)
        .await
        .expect("the pruned root must be readable through a replica that never held it warm");
    assert!(!entries.is_empty());
    let range = reader
        .read_range(&BlobHash(kept_blob.clone()), 0, 4)
        .await
        .expect("ranged read of a packed blob through replica B");
    assert_eq!(range, b"fn m", "the range must come off the packed bytes");
    // And the whole feed surface: /flat sizes off the index (no read), blobs
    // off the packs.
    let manifest = reader.flat(&pruned).await.expect("/flat through replica B");
    for entry in &manifest.entries {
        let bytes = reader.get_blob(&entry.blob).await.expect("blob via B");
        assert_eq!(
            bytes.len() as u64,
            entry.size,
            "size index vs bytes: {}",
            entry.path
        );
    }

    // There is no second pass left to carry anything (ADR-0067 part 4): the
    // durable index already answers for the whole published closure, so a
    // re-drain of the same content would upload zero.
    let have: serde_json::Value = reqwest::Client::new()
        .post(format!("{}/v1/cas/have", a.base))
        .header(
            "x-scarab-workspace-token",
            workspace_token::mint(SECRET, &workspace_token::browse_claims(far_future())),
        )
        .json(&serde_json::json!({ "blobs": [kept_blob], "trees": [pruned.0.clone()] }))
        .send()
        .await
        .expect("have request")
        .json()
        .await
        .expect("have body");
    assert_eq!(
        have["missing_blobs"],
        serde_json::json!([]),
        "a packed blob is durable — nothing left for any second pass: {have}"
    );
    assert_eq!(have["missing_trees"], serde_json::json!([]), "{have}");
}

/// `/have` answers the DURABLE index, identically through every replica
/// (ADR-0067 part 4, OQ4): blobs a drain packed via router A are not missing
/// via router B (whose warm never held a byte), while the cache-only scratch
/// is durable-missing everywhere — and the warm axis rides the additive
/// `missing_warm` field, per replica.
///
/// Mutations killed: answering `missing_blobs` from warm (B would report the
/// packed blob missing — and A would report the SCRATCH present, the exact
/// slice-3 gap: warm presence skipping a durable upload); folding the warm
/// answer into the durable field (A's scratch would vanish from
/// `missing_blobs` and never pack).
#[tokio::test(flavor = "multi_thread")]
async fn have_answers_the_durable_index_identically_across_replicas() {
    let Some(a) = Harness::start().await else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    build_workspace(ws.path());
    let declared = vec!["src".to_string(), "plain.txt".to_string()];

    let helper = a.fence_client();
    let report = helper
        .drain_ingest_report(ws.path().to_str().unwrap(), &declared, &[])
        .await
        .expect("drain ingest with labels");
    let memo = MemoCas::new(&helper, report.trees);
    let pruned = scarab_storage::prune_tree(&memo, &report.snapshot.root, &declared)
        .await
        .expect("prune");
    helper
        .post_drain_record(&DrainRecord {
            root: report.snapshot.root.0.clone(),
            pruned_root: Some(pruned.0.clone()),
            identity: None,
            files: report.files,
            tree_bytes: report.tree_bytes,
            blobs_uploaded: report.blobs_uploaded,
            bytes_uploaded: report.bytes_uploaded,
            have_hits: report.have_hits,
            ingest_ms: 1,
            prune_ms: 0,
            cache_roots: Default::default(),
            error: None,
        })
        .await
        .expect("post drain record");

    let kept_blob = scarab_storage::sha256_hex(b"fn main() {}");
    let junk_blob = scarab_storage::sha256_hex(&vec![7u8; 4096]);
    let browse = workspace_token::mint(SECRET, &workspace_token::browse_claims(far_future()));
    let ask = |base: String, token: String| {
        let kept = kept_blob.clone();
        let junk = junk_blob.clone();
        async move {
            reqwest::Client::new()
                .post(format!("{base}/v1/cas/have"))
                .header("x-scarab-workspace-token", token)
                .json(&serde_json::json!({ "blobs": [kept, junk] }))
                .send()
                .await
                .expect("have request")
                .json::<serde_json::Value>()
                .await
                .expect("have body")
        }
    };

    // Router A: its warm holds both, so `missing_warm` is empty — but the
    // scratch blob is still durable-missing. Warm presence must not be able
    // to impersonate durability.
    let on_a = ask(a.base.clone(), browse.clone()).await;
    assert_eq!(
        on_a["missing_blobs"],
        serde_json::json!([junk_blob.clone()])
    );
    assert_eq!(on_a["missing_warm"], serde_json::json!([]));

    // Router B: empty warm, same database. The durable answer is identical;
    // the warm answer is B's own.
    let b = a.replica().await;
    let on_b = ask(b.base.clone(), browse).await;
    assert_eq!(
        on_b["missing_blobs"],
        serde_json::json!([junk_blob.clone()]),
        "the durable answer must not depend on which replica is asked"
    );
    assert_eq!(
        on_b["missing_warm"],
        serde_json::json!([kept_blob, junk_blob]),
        "the warm answer is per-replica: B's warm has neither"
    );
}

/// The top risk of the whole plan, re-pinned PER-PACK for the seal-time
/// staging protocol (git-bug afb13c2): a pack's index rows may now exist
/// BEFORE the drain record — that is the feature — but never before THAT
/// pack's multipart upload completed, and never `committed` before the
/// record transaction. An oversized member forces one mid-drain seal: its
/// rows are staged (`committed = FALSE`, visible ONLY to the owning fence),
/// its pack object is already complete in the bucket, while the OPEN tail
/// pack has neither rows nor a visible object and no commit pack exists.
/// The record POST then commits everything together. The linger is disabled
/// so nothing seals the tail behind the test's back.
///
/// The open-tail probe is the ROOT TREE, deliberately: the client PUTs
/// blobs first (16-wide) and every tree serially after, so the trees always
/// land in the final, still-open pack — whereas a small BLOB is the wrong
/// probe, because the oversized member's arrival ROLLS the open pack,
/// sealing-and-staging whatever small blobs landed before it (correctly:
/// that rolled pack's multipart completed too).
///
/// Mutations killed: staging rows before `finish()` completes (the staged
/// pack's footer read off the bucket fails); staging the open tail's
/// members (tail rows exist pre-POST); dropping the committed predicate
/// (the fenceless `/have` counts staging as durable — dedup against a drain
/// that may never finish, the one unrecoverable direction); flipping
/// `committed` anywhere but the record transaction.
#[tokio::test(flavor = "multi_thread")]
async fn pack_bytes_land_strictly_before_any_index_row() {
    use scarab_storage::ObjectStore as _;

    let Some(h) = Harness::start_with_linger(None).await else {
        return;
    };
    let ws = tempfile::tempdir().unwrap();
    build_workspace(ws.path());
    // One member over the 64 MiB pack cap: appended mid-drain, it seals (and
    // stages) its own single-member pack while everything else stays open.
    let big = vec![9u8; 65 * 1024 * 1024];
    std::fs::write(ws.path().join("big.bin"), &big).unwrap();
    let big_hash = scarab_storage::sha256_hex(&big);
    drop(big);

    let helper = h.fence_client_for("run-9", "pack-order", "a1");
    let report = helper
        .drain_ingest_report(ws.path().to_str().unwrap(), &[], &[])
        .await
        .expect("drain ingest, everything durable");

    // The crash window: uploads done, record never posted.
    let fence_key = scarab_workspace_client::drain_fence_key("run-9", "pack-order", "a1");

    // PER-PACK bytes-before-pointers: every staged row names a COMPLETE pack
    // object (its footer reads back off the bucket alone), and nothing is
    // committed yet.
    let staged: Vec<(String, bool)> =
        sqlx::query_as("SELECT pack_key, committed FROM depot_packs WHERE fence_key = $1")
            .bind(&fence_key)
            .fetch_all(&h.pool)
            .await
            .expect("staged pack rows");
    assert!(
        !staged.is_empty(),
        "the oversized member must have sealed-and-staged mid-drain"
    );
    for (pack_key, committed) in &staged {
        assert!(
            !committed,
            "no pack may be committed before the record POST: {pack_key}"
        );
        let index = h.cold_store.pack_index(pack_key).await.expect(
            "a staged row must name a COMPLETE pack object — bytes strictly before \
             pointers, per pack",
        );
        assert!(!index.is_empty(), "{pack_key}: an empty footer");
    }
    assert!(
        member_rows_for(&h.pool, &big_hash).await > 0,
        "the sealed oversized member must be staged"
    );
    let root_tree = report.snapshot.root.0.clone();
    assert_eq!(
        member_rows_for(&h.pool, &root_tree).await,
        0,
        "an OPEN pack's members must have no rows — its multipart upload has not completed \
         (trees are PUT last, so the root tree is always in the open tail)"
    );
    let commit_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM depot_packs WHERE fence_key = $1 AND kind = 'commit'",
    )
    .bind(&fence_key)
    .fetch_one(&h.pool)
    .await
    .expect("count commit rows");
    let listed = h
        .cold_store
        .list_objects(&format!("packs/{fence_key}/"))
        .await
        .expect("list the fence's packs");
    assert!(
        commit_rows == 0 && !listed.iter().any(|o| o.key.contains("/commit")),
        "no commit pack before the record POST — reachability begins at the commit pack"
    );

    // The committed predicate (migration 0046): staged rows answer /have for
    // the OWNING fence alone. A fenceless caller must not be able to dedup
    // against a drain that may never finish.
    let ask_have = |token: String, base: String, blob: String| async move {
        reqwest::Client::new()
            .post(format!("{base}/v1/cas/have"))
            .header("x-scarab-workspace-token", token)
            .json(&serde_json::json!({ "blobs": [blob] }))
            .send()
            .await
            .expect("have request")
            .json::<serde_json::Value>()
            .await
            .expect("have body")
    };
    let browse = workspace_token::mint(SECRET, &workspace_token::browse_claims(far_future()));
    let on_browse = ask_have(browse.clone(), h.base.clone(), big_hash.clone()).await;
    assert_eq!(
        on_browse["missing_blobs"],
        serde_json::json!([big_hash.clone()]),
        "a staged (uncommitted) pack must be INVISIBLE to a fenceless caller: {on_browse}"
    );
    let own = workspace_token::mint(
        SECRET,
        &workspace_token::step_claims(
            Fence {
                run: "run-9".into(),
                step: "pack-order".into(),
                attempt: "a1".into(),
            },
            far_future(),
            Vec::new(),
        ),
    );
    let on_owner = ask_have(own, h.base.clone(), big_hash.clone()).await;
    assert_eq!(
        on_owner["missing_blobs"],
        serde_json::json!([]),
        "the owning fence must see its own staging — its retried drain must not \
         re-upload what it already sealed: {on_owner}"
    );

    // The record POST is the commit point: the tail seals, the commit pack
    // lands, one transaction writes the remaining rows and flips the fence.
    helper
        .post_drain_record(&DrainRecord {
            root: report.snapshot.root.0.clone(),
            pruned_root: None,
            identity: report.snapshot.identity.as_ref().map(|t| t.0.clone()),
            files: report.files,
            tree_bytes: report.tree_bytes,
            blobs_uploaded: report.blobs_uploaded,
            bytes_uploaded: report.bytes_uploaded,
            have_hits: report.have_hits,
            ingest_ms: 3,
            prune_ms: 0,
            cache_roots: Default::default(),
            error: None,
        })
        .await
        .expect("post drain record");

    let uncommitted: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM depot_packs WHERE fence_key = $1 AND NOT committed",
    )
    .bind(&fence_key)
    .fetch_one(&h.pool)
    .await
    .expect("count uncommitted");
    assert_eq!(
        uncommitted, 0,
        "the record transaction must flip the WHOLE fence committed"
    );
    assert!(
        member_rows_for(&h.pool, &root_tree).await > 0,
        "the tail pack's members are indexed with the record"
    );
    let kept_blob = scarab_storage::sha256_hex(b"fn main() {}");
    assert!(
        member_rows_for(&h.pool, &kept_blob).await > 0,
        "a small blob is indexed too — whether it sealed in the rolled pack or the tail"
    );
    // The bucket self-describes (part 11): a sealed pack's own footer parses
    // back off the bucket alone and agrees with the index rows.
    let body_pack_key: String = sqlx::query_scalar(
        "SELECT pack_key FROM depot_packs WHERE fence_key = $1 AND kind = 'body' LIMIT 1",
    )
    .bind(&fence_key)
    .fetch_one(&h.pool)
    .await
    .expect("a body pack row exists after the record POST");
    let index = h
        .cold_store
        .pack_index(&body_pack_key)
        .await
        .expect("the sealed pack's footer index reads back off the bucket alone");
    assert!(!index.is_empty());
    let in_rows = member_rows_for(&h.pool, index[0].address.trim_start_matches("sha256:")).await;
    assert!(
        in_rows > 0,
        "footer and index rows must agree on membership"
    );
    h.cold_store
        .get(&commit_pack_key(&h.pool, &fence_key).await)
        .await
        .expect("the commit pack exists once the drain is recorded");
    // And now — only now — the staged blob is durable to everyone.
    let on_browse = ask_have(browse, h.base.clone(), big_hash.clone()).await;
    assert_eq!(
        on_browse["missing_blobs"],
        serde_json::json!([]),
        "{on_browse}"
    );
}

/// The durability label is validated at the door: a value that is neither
/// `durable` nor `cache-only` is a 400 — never silently rounded to either
/// promise — and both real values are accepted.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_durability_label_is_refused_at_the_door() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let data = b"labelled bytes".to_vec();
    let hash = scarab_storage::sha256_hex(&data);
    let token = workspace_token::mint(
        SECRET,
        &workspace_token::step_claims(
            Fence {
                run: "run-1".into(),
                step: "label".into(),
                attempt: "a1".into(),
            },
            far_future(),
            Vec::new(),
        ),
    );
    let http = reqwest::Client::new();
    let put = |label: &'static str| {
        let http = http.clone();
        let url = format!("{}/v1/cas/blobs/{hash}", h.base);
        let token = token.clone();
        let data = data.clone();
        async move {
            http.put(url)
                .header("x-scarab-workspace-token", token)
                .header("x-scarab-durability", label)
                .body(data)
                .send()
                .await
                .expect("PUT")
                .status()
        }
    };
    assert_eq!(put("bogus").await, 400, "an unknown label must fail closed");
    assert_eq!(put("cache-only").await, 201);
    // 201 again, not 200: this Run has no Org, so the Depot does not say that
    // it already had the bytes.
    assert_eq!(put("durable").await, 201, "idempotent re-PUT, now packed");
}

/// git-bug afb13c2's whole point, at this suite's grain: a drain whose PUTs
/// scattered across TWO replicas commits through ONE POST. One blob of the
/// workspace is PUT durably through replica B under the drain's own fence;
/// B's linger ticker seals-and-stages it into the shared index (`committed =
/// FALSE` — visible to this fence, invisible to everyone else); the rest of
/// the drain runs entirely through replica A, whose fenced `/have` dedups
/// against the fence's OWN staging and never re-uploads the blob; the record
/// POST through A validates the closure warm-or-index, writes ONE commit
/// pack naming BOTH replicas' packs (from rows, not a bucket listing), and
/// flips the whole fence committed. A third, cold-warm replica then serves
/// every published byte.
///
/// Mutations killed: `/have` or the durable gate ignoring fence-owned
/// staging (the POST 422s forever — the exact multi-replica hang this ticket
/// closes); the commit doc built from this session's seals alone (replica
/// B's pack missing from the receipt); the flip leaking outside the record
/// transaction (rows stay staged after the POST); the ticker never staging
/// an idle tail (the bounded poll below times out).
#[tokio::test(flavor = "multi_thread")]
async fn a_scattered_drain_commits_through_one_replica() {
    use scarab_storage::{BlobHash, Cas as _};

    let linger = Some(std::time::Duration::from_millis(250));
    let Some(a) = Harness::start_with_linger(linger).await else {
        return;
    };
    let b = a.replica_with_linger(linger).await;

    let ws = tempfile::tempdir().unwrap();
    build_workspace(ws.path());
    let declared = vec!["src".to_string(), "plain.txt".to_string()];
    // plain.txt's blob is the scattered half: it reaches replica B only.
    let scattered = scarab_storage::sha256_hex(b"hello world");

    let fence_token = workspace_token::mint(
        SECRET,
        &workspace_token::step_claims(
            Fence {
                run: "run-sc".into(),
                step: "build".into(),
                attempt: "a1".into(),
            },
            far_future(),
            Vec::new(),
        ),
    );
    let put = reqwest::Client::new()
        .put(format!("{}/v1/cas/blobs/{scattered}", b.base))
        .header("x-scarab-workspace-token", &fence_token)
        .body(b"hello world".to_vec())
        .send()
        .await
        .expect("durable PUT via replica B");
    assert!(put.status().is_success(), "PUT via B: {}", put.status());

    // Replica B's linger ticker must seal-and-stage its idle tail pack —
    // convergence, so a bounded poll, not a raced window.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while member_rows_for(&a.pool, &scattered).await == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "replica B's linger ticker never staged its idle tail pack"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let (staged_pack, committed): (String, bool) = sqlx::query_as(
        "SELECT p.pack_key, p.committed FROM depot_packs p \
         JOIN depot_pack_members m ON m.pack_key = p.pack_key WHERE m.address = $1",
    )
    .bind(tagged(&scattered))
    .fetch_one(&a.pool)
    .await
    .expect("the staged pack row");
    assert!(
        !committed,
        "staged, not committed — no record POST has happened"
    );

    // The committed predicate, cross-caller: a fenceless /have must not see it.
    let browse = workspace_token::mint(SECRET, &workspace_token::browse_claims(far_future()));
    let have: serde_json::Value = reqwest::Client::new()
        .post(format!("{}/v1/cas/have", a.base))
        .header("x-scarab-workspace-token", &browse)
        .json(&serde_json::json!({ "blobs": [scattered.clone()] }))
        .send()
        .await
        .expect("have request")
        .json()
        .await
        .expect("have body");
    assert_eq!(
        have["missing_blobs"],
        serde_json::json!([scattered.clone()]),
        "another caller must NOT count staged (uncommitted) rows as durable: {have}"
    );

    // The rest of the drain, entirely through replica A — exactly as
    // `scarab-wsfetch drain` composes it.
    let helper = a.fence_client_for("run-sc", "build", "a1");
    let report = helper
        .drain_ingest_report(ws.path().to_str().unwrap(), &declared, &[])
        .await
        .expect("drain ingest through replica A");
    assert!(
        report.have_hits >= 1,
        "the fence's own staging must dedup the scattered blob (have_hits = {})",
        report.have_hits
    );
    let memo = MemoCas::new(&helper, report.trees);
    let pruned = scarab_storage::prune_tree(&memo, &report.snapshot.root, &declared)
        .await
        .expect("prune");
    helper
        .post_drain_record(&DrainRecord {
            root: report.snapshot.root.0.clone(),
            pruned_root: Some(pruned.0.clone()),
            identity: None,
            files: report.files,
            tree_bytes: report.tree_bytes,
            blobs_uploaded: report.blobs_uploaded,
            bytes_uploaded: report.bytes_uploaded,
            have_hits: report.have_hits,
            ingest_ms: 4,
            prune_ms: 1,
            cache_roots: Default::default(),
            error: None,
        })
        .await
        .expect("the scattered drain's record POST must succeed through replica A");

    // ONE receipt naming BOTH replicas' packs — built from rows.
    let fence_key = scarab_workspace_client::drain_fence_key("run-sc", "build", "a1");
    use scarab_storage::ObjectStore as _;
    let commit_doc: serde_json::Value = serde_json::from_slice(
        &a.cold_store
            .get(&commit_pack_key(&a.pool, &fence_key).await)
            .await
            .expect("the commit pack object"),
    )
    .expect("the commit pack parses");
    let keys: Vec<&str> = commit_doc["packs"]
        .as_array()
        .expect("packs array")
        .iter()
        .map(|p| p["key"].as_str().expect("pack key"))
        .collect();
    assert!(
        keys.contains(&staged_pack.as_str()),
        "the receipt must name replica B's staged pack: {keys:?}"
    );
    assert!(
        keys.len() >= 2,
        "and replica A's own pack(s) beside it: {keys:?}"
    );

    // The flip: nothing of this fence stays staged after the record.
    let uncommitted: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM depot_packs WHERE fence_key = $1 AND NOT committed",
    )
    .bind(&fence_key)
    .fetch_one(&a.pool)
    .await
    .expect("count uncommitted");
    assert_eq!(uncommitted, 0);

    // A third replica — empty warm, shared rows, shared bucket — serves the
    // whole published closure, the scattered blob included.
    let c = a.replica().await;
    let reader = c.browse_client();
    let entries = reader
        .tree_entries(&pruned)
        .await
        .expect("the pruned root via cold replica C");
    assert!(!entries.is_empty());
    let bytes = reader
        .get_blob(&BlobHash(scattered.clone()))
        .await
        .expect("the scattered blob via replica C");
    assert_eq!(bytes, b"hello world");
}

/// The other half of the scatter (amendment 5, commit b1871f5): EVERY PUT —
/// trees included — lands on replica B; the record POST lands on replica A,
/// whose warm has never held a byte and whose session map has no entry for
/// the fence. Closure validation's tree walk must fall through warm to the
/// pack index (B's staged rows), the durable gate must accept off the
/// fence's own staging, and A writes the commit pack from rows alone.
///
/// Mutations killed: reverting validate_drain_closure's tree arm to
/// warm-only (this POST 422s "tree ... neither in the warm tier nor
/// readable" forever — the pre-afb13c2 multi-replica hang, tree-shaped);
/// the commit doc requiring a live session on the POST replica.
#[tokio::test(flavor = "multi_thread")]
async fn a_drain_whose_puts_all_landed_elsewhere_commits_through_a_cold_replica() {
    use scarab_storage::Cas as _;
    use scarab_storage::ObjectStore as _;

    let linger = Some(std::time::Duration::from_millis(250));
    let Some(a) = Harness::start_with_linger(linger).await else {
        return;
    };
    let b = a.replica_with_linger(linger).await;

    let ws = tempfile::tempdir().unwrap();
    build_workspace(ws.path());

    // The whole drain's bytes go through replica B.
    let helper_b = b.fence_client_for("run-tree", "build", "a1");
    let report = helper_b
        .drain_ingest_report(ws.path().to_str().unwrap(), &[], &[])
        .await
        .expect("drain ingest through replica B");
    let root = report.snapshot.root.0.clone();

    // B's linger ticker stages its tail. The ROOT TREE's row is the marker:
    // trees are PUT serially after every blob, so the root is the LAST
    // member appended — once its row exists, every pack of this drain is
    // sealed and staged.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while member_rows_for(&a.pool, &root).await == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "replica B's linger ticker never staged the tail pack holding the root tree"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // The POST lands on replica A: cold warm, no session — rows only.
    let helper_a = a.fence_client_for("run-tree", "build", "a1");
    helper_a
        .post_drain_record(&DrainRecord {
            root: root.clone(),
            pruned_root: None,
            identity: report.snapshot.identity.as_ref().map(|t| t.0.clone()),
            files: report.files,
            tree_bytes: report.tree_bytes,
            blobs_uploaded: report.blobs_uploaded,
            bytes_uploaded: report.bytes_uploaded,
            have_hits: report.have_hits,
            ingest_ms: 2,
            prune_ms: 0,
            cache_roots: Default::default(),
            error: None,
        })
        .await
        .expect(
            "the record POST must commit through a replica that saw no PUT — closure \
             trees read warm-OR-index (amendment 5)",
        );

    // Committed, receipted, and servable through A.
    let fence_key = scarab_workspace_client::drain_fence_key("run-tree", "build", "a1");
    let uncommitted: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM depot_packs WHERE fence_key = $1 AND NOT committed",
    )
    .bind(&fence_key)
    .fetch_one(&a.pool)
    .await
    .expect("count uncommitted");
    assert_eq!(
        uncommitted, 0,
        "the record transaction must flip the whole fence"
    );
    a.cold_store
        .get(&commit_pack_key(&a.pool, &fence_key).await)
        .await
        .expect("replica A wrote the commit pack from rows alone");
    let entries = a
        .browse_client()
        .tree_entries(&report.snapshot.root)
        .await
        .expect("the root tree must be readable through A — a ranged read into B's pack");
    assert!(!entries.is_empty());
}

/// The pack reclaimer against a LIVE scattered drain (git-bug ad79c90): one
/// blob staged through replica B, the drain mid-flight (rows staged, record
/// not yet posted) — then BOTH reclaim passes run at the replica grain, the
/// row pass and the byte scan twice over (so even the second-look arm of the
/// first-seen-rowless map is exercised). Nothing of the live drain may go:
/// its staging is fresh, its fence is loud, its bytes are rowed. The drain
/// must then commit through replica A, and a THIRD cold-warm replica must
/// range-read every indexed member of the fence out of the shared bucket.
///
/// Mutations killed: drop the staleness cutoff (the row pass eats the live
/// staging and the record POST 422s); drop the rowed-object or quiet-fence
/// filter from the byte scan (the staged pack's bytes go and replica C's
/// member reads 404).
#[tokio::test(flavor = "multi_thread")]
async fn a_mid_flight_scattered_drain_survives_both_reclaim_passes() {
    use scarab_storage::{BlobHash, Cas as _};
    use std::collections::HashSet;

    let linger = Some(std::time::Duration::from_millis(250));
    let Some(a) = Harness::start_with_linger(linger).await else {
        return;
    };
    let b = a.replica_with_linger(linger).await;

    let ws = tempfile::tempdir().unwrap();
    build_workspace(ws.path());
    let declared = vec!["src".to_string(), "plain.txt".to_string()];
    let scattered = scarab_storage::sha256_hex(b"hello world");

    let fence_token = workspace_token::mint(
        SECRET,
        &workspace_token::step_claims(
            Fence {
                run: "run-rec".into(),
                step: "build".into(),
                attempt: "a1".into(),
            },
            far_future(),
            Vec::new(),
        ),
    );
    let put = reqwest::Client::new()
        .put(format!("{}/v1/cas/blobs/{scattered}", b.base))
        .header("x-scarab-workspace-token", &fence_token)
        .body(b"hello world".to_vec())
        .send()
        .await
        .expect("durable PUT via replica B");
    assert!(put.status().is_success(), "PUT via B: {}", put.status());

    // B's linger ticker stages its tail pack — the drain is now mid-flight:
    // staged rows, sealed bytes, no record.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while member_rows_for(&a.pool, &scattered).await == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "replica B's linger ticker never staged its idle tail pack"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // MID-FLIGHT: the row pass, then the byte scan TWICE (a first-seen entry
    // matures into a deletable one only if the object stays rowless — the
    // live drain's pack must never even enter the map).
    let (rows, keys) = scarab_server::workspaced::reclaim_stale_staging_once(&b.pool)
        .await
        .expect("the row pass must answer");
    assert_eq!(
        (rows, keys.len()),
        (0, 0),
        "a live drain's staging is not stale: {keys:?}"
    );
    let mut pending: HashSet<String> = HashSet::new();
    for scan in 1..=2 {
        let (objects, bytes) = scarab_server::workspaced::reclaim_orphan_packs_once(
            &b.pool,
            &b.cold_store,
            &HashSet::new(),
            &mut pending,
        )
        .await
        .expect("the byte scan must answer");
        assert_eq!(
            (objects, bytes),
            (0, 0),
            "scan {scan}: a live drain's bytes are not orphans"
        );
    }
    assert!(
        pending.is_empty(),
        "the live drain's pack must not even be pending-rowless: {pending:?}"
    );

    // The drain completes through replica A, deduping against B's staging.
    let helper = a.fence_client_for("run-rec", "build", "a1");
    let report = helper
        .drain_ingest_report(ws.path().to_str().unwrap(), &declared, &[])
        .await
        .expect("drain ingest through replica A");
    let memo = MemoCas::new(&helper, report.trees);
    let pruned = scarab_storage::prune_tree(&memo, &report.snapshot.root, &declared)
        .await
        .expect("prune");
    helper
        .post_drain_record(&DrainRecord {
            root: report.snapshot.root.0.clone(),
            pruned_root: Some(pruned.0.clone()),
            identity: None,
            files: report.files,
            tree_bytes: report.tree_bytes,
            blobs_uploaded: report.blobs_uploaded,
            bytes_uploaded: report.bytes_uploaded,
            have_hits: report.have_hits,
            ingest_ms: 4,
            prune_ms: 1,
            cache_roots: Default::default(),
            error: None,
        })
        .await
        .expect("the record POST must succeed after the reclaim passes");

    // A cold-warm replica range-reads EVERY indexed member of the fence out
    // of the shared bucket — the strongest "nothing was harmed" there is.
    let fence_key = scarab_workspace_client::drain_fence_key("run-rec", "build", "a1");
    let members: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.address, m.kind FROM depot_pack_members m \
         JOIN depot_packs p ON p.pack_key = m.pack_key WHERE p.fence_key = $1",
    )
    .bind(&fence_key)
    .fetch_all(&a.pool)
    .await
    .expect("the fence's member rows");
    assert!(!members.is_empty(), "the drain must have indexed members");
    let c = a.replica().await;
    let reader = c.browse_client();
    for (address, kind) in members {
        let (_, hex) = scarab_storage::parse_address(&address).expect("tagged address");
        match kind.as_str() {
            "blob" => {
                reader
                    .get_blob(&BlobHash(hex.to_string()))
                    .await
                    .unwrap_or_else(|e| panic!("member blob {hex} via replica C: {e}"));
            }
            "tree" => {
                reader
                    .tree_entries(&TreeHash(hex.to_string()))
                    .await
                    .unwrap_or_else(|e| panic!("member tree {hex} via replica C: {e}"));
            }
            other => panic!("unexpected member kind {other}"),
        }
    }
}

/// Retention deletes the only packs of a drain's content after `/have` called
/// it durable and before the record is posted. The POST is refused; the
/// re-drive, which runs the whole helper again, asks `/have` again, uploads
/// what is gone, and posts. Its content reads back from the bucket.
///
/// Mutations killed: a `/have` that counts what warm holds, or a client that
/// keeps the first answer (nothing is uploaded, and the Step fails at every
/// re-drive).
#[tokio::test(flavor = "multi_thread")]
async fn a_redrive_uploads_what_expired_between_have_and_the_record() {
    let Some(a) = Harness::start().await else {
        return;
    };
    // With an Org, warm holds the content as its own after the packs are gone.
    a.runs_of_one_org(&["run-1"]).await;
    let ws = tempfile::tempdir().unwrap();
    build_workspace(ws.path());
    let path = ws.path().to_str().unwrap();
    let record = |report: &IngestReport| DrainRecord {
        root: report.snapshot.root.0.clone(),
        pruned_root: None,
        identity: None,
        files: report.files,
        tree_bytes: report.tree_bytes,
        blobs_uploaded: report.blobs_uploaded,
        bytes_uploaded: report.bytes_uploaded,
        have_hits: report.have_hits,
        ingest_ms: 0,
        prune_ms: 0,
        cache_roots: Default::default(),
        error: None,
    };
    let owner = a.fence_client_for("run-1", "first", "a1");
    let report = owner.drain_ingest_report(path, &[], &[]).await.unwrap();
    owner.post_drain_record(&record(&report)).await.unwrap();

    let drain = a.fence_client_for("run-1", "second", "a1");
    let report = drain.drain_ingest_report(path, &[], &[]).await.unwrap();
    assert_eq!(report.blobs_uploaded, 0, "all of it was durable");
    let owner_key = scarab_workspace_client::drain_fence_key("run-1", "first", "a1");
    for sql in [
        "DELETE FROM depot_pack_members WHERE pack_key IN \
         (SELECT pack_key FROM depot_packs WHERE fence_key = $1)",
        "DELETE FROM depot_packs WHERE fence_key = $1",
        "DELETE FROM depot_drain_records WHERE fence_key = $1",
    ] {
        sqlx::query(sql)
            .bind(&owner_key)
            .execute(&a.pool)
            .await
            .expect("expire the owner");
    }
    let refused = drain.post_drain_record_classified(&record(&report)).await;
    assert!(
        matches!(refused, Ok(DrainPostOutcome::StateIncomplete(_))),
        "{refused:?}"
    );

    let report = drain.drain_ingest_report(path, &[], &[]).await.unwrap();
    assert_eq!(report.blobs_uploaded, 4, "every blob went with the owner");
    let posted = drain.post_drain_record_classified(&record(&report)).await;
    assert!(matches!(posted, Ok(DrainPostOutcome::Posted)), "{posted:?}");
    let back = tempfile::tempdir().unwrap();
    let reader = a.replica().await.browse_client();
    let manifest = reader.flat(&report.snapshot.root).await.expect("the walk");
    reader
        .materialize_flat(&manifest, back.path().to_str().unwrap())
        .await
        .expect("read it back through a replica with nothing warm");
    let main = std::fs::read(back.path().join("src/main.rs")).unwrap();
    assert_eq!(main, b"fn main() {}");
}
