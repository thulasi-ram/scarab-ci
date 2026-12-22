//! Blob-read authorization (ticket 52ef3aa).

use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, StatusCode};

use scarab_executor_k8s::workspace_token::{self, Fence, WORKSPACE_TOKEN_HEADER};
use scarab_storage::{BlobHash, TreeEntry, TreeTarget};

use crate::base::config::BlobAuthzMode;
use crate::depot::workspaced::blob_authz::{
    blob_authz_key, hex32, singleflight_walk, BlobAllowVerdict, BlobAllowlist, BLOB_WALK_GATE,
};
use crate::depot::workspaced::hash_hex;
use crate::depot::workspaced::*;

use crate::depot::workspaced::tests::DepotHarness;

// --- blob-read authorization (ticket 52ef3aa) ----------------------------

/// A fenced token over the harness secret with an arbitrary roots claim —
/// the fixture for tokens whose claim does NOT name the parent snapshot.
fn token_with_roots(run: &str, roots: Vec<String>) -> String {
    workspace_token::mint(
        b"export-secret",
        &workspace_token::step_claims(
            Fence {
                run: run.into(),
                step: "build".into(),
                attempt: "a1".into(),
            },
            i64::MAX / 2,
            roots,
        ),
    )
}

/// The parent snapshot's `keep.txt` blob — inside the closure every
/// `step_token` (which claims the parent root) may reach.
fn in_closure_blob() -> String {
    hash_hex(b"inherited")
}

/// Seed a blob NO roots claim reaches — another tenant's content, as far
/// as any fenced token is concerned. Fenceless browse PUT: warm-only,
/// exactly the shape of a foreign workspace's bytes sitting in the tier.
async fn seed_foreign_blob(h: &DepotHarness) -> String {
    let foreign = b"another tenant's secret bytes".to_vec();
    let hash = hash_hex(&foreign);
    let (status, body) = h.put_raw(&format!("/v1/cas/blobs/{hash}"), foreign).await;
    assert!(status.is_success(), "seed foreign blob: {body}");
    hash
}

/// One GET with a `Range` header — the harness's `call_as` has no header
/// seam, and only this suite needs one.
async fn ranged_get_as(h: &DepotHarness, token: &str, uri: &str) -> StatusCode {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .method("GET")
        .uri(uri)
        .header(WORKSPACE_TOKEN_HEADER, token)
        .header(axum::http::header::RANGE, "bytes=0-3")
        .body(Body::empty())
        .expect("request");
    build_router(h.state.clone())
        .oneshot(request)
        .await
        .expect("response")
        .status()
}

/// git-bug 2a79b73 at the route grain, under `enforce`. A cache root is
/// granted only the blobs under it, like any root; a cache root this
/// replica cannot walk (warm-only on another replica) is left out of the
/// grant instead of failing the walk, so the Step's required input still
/// reads; and a token that carries the same unwalkable root as a
/// REQUIRED root (every token minted before `cache_roots`) keeps today's
/// 500.
///
/// Mutations killed: walking cache roots as required (the 200 on the
/// input blob becomes a 500); skipping cache roots entirely (the cached
/// blob 403s); granting completeness for an unwalked cache root, or
/// granting more than its closure (the foreign blob stops being a 403).
#[tokio::test]
async fn a_cache_root_grants_its_closure_and_an_unwalkable_one_does_not_fail_the_walk() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.state.blob_allow.set_mode(BlobAuthzMode::Enforce);

    // A cache tree another Run of the Org saved to THIS replica: its
    // drain's PUTs, which is what marks the files as the Org's.
    h.runs_of_one_org(&["run-cache-save", "run-cache-authz"])
        .await;
    let saver = h.step_token("run-cache-save", "build", "a1");
    let cached_blob = hash_hex(b"cached module bytes");
    let (cache_root, cache_tree) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "index.js",
        TreeTarget::Blob(BlobHash(cached_blob.clone())),
    )])
    .expect("canonical tree");
    for (uri, bytes) in [
        (
            format!("/v1/cas/blobs/{cached_blob}"),
            b"cached module bytes".to_vec(),
        ),
        (format!("/v1/cas/trees/{}", cache_root.0), cache_tree),
    ] {
        let (status, body) = h.put_raw_as(&saver, &uri, bytes).await;
        assert!(status.is_success(), "save the cache: {body}");
    }
    let foreign = seed_foreign_blob(&h).await;
    // A cache root that no tier holds: saved on another replica.
    let elsewhere = "e".repeat(64);
    let fence = Fence {
        run: "run-cache-authz".into(),
        step: "build".into(),
        attempt: "a1".into(),
    };
    let mint =
        |claims: &workspace_token::WorkspaceClaims| workspace_token::mint(b"export-secret", claims);

    // Walkable cache root: its blob reads, a foreign blob does not.
    let token = mint(
        &workspace_token::step_claims(fence.clone(), i64::MAX / 2, vec![h.parent.root.0.clone()])
            .with_cache_roots(vec![cache_root.0.clone()]),
    );
    let (status, body) = h
        .call_as(&token, "GET", &format!("/v1/cas/blobs/{cached_blob}"), None)
        .await;
    assert!(
        status.is_success(),
        "a blob under the cache root reads: {body}"
    );
    let (status, _) = h
        .call_as(&token, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a cache root grants only its closure"
    );

    // Unwalkable cache root: the required input still reads, the
    // foreign blob is still refused, and nothing is a 500.
    let token = mint(
        &workspace_token::step_claims(
            Fence {
                run: "run-cache-authz-2".into(),
                ..fence.clone()
            },
            i64::MAX / 2,
            vec![h.parent.root.0.clone()],
        )
        .with_cache_roots(vec![elsewhere.clone()]),
    );
    let inside = in_closure_blob();
    let (status, body) = h
        .call_as(&token, "GET", &format!("/v1/cas/blobs/{inside}"), None)
        .await;
    assert!(
        status.is_success(),
        "a cache root this replica cannot walk must not fail a required read: {status} {body}"
    );
    let (status, _) = h
        .call_as(&token, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "still no read outside the claim"
    );

    // The same root as a REQUIRED root (the pre-`cache_roots` token
    // shape): an incomplete walk is still the 500 it always was (F3).
    let legacy = token_with_roots(
        "run-cache-authz-3",
        vec![h.parent.root.0.clone(), elsewhere],
    );
    let (status, _) = h
        .call_as(&legacy, "GET", &format!("/v1/cas/blobs/{inside}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a required root that cannot be walked keeps the F3 500"
    );
}

/// A cache root this replica cannot walk must not keep the token's
/// allowlist entry incomplete: before the fix every denied blob GET
/// re-ran the whole fallback walk of the required roots (5 denied GETs,
/// 5 walks). The walk records the root as unwalkable, the entry is
/// complete, and later denials come from the entry, as for a token with
/// no cache roots. Found by the red team on the review stack.
#[tokio::test]
async fn an_unwalkable_cache_root_does_not_rewalk_on_every_denied_get() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.state.blob_allow.set_mode(BlobAuthzMode::Enforce);
    let foreign = seed_foreign_blob(&h).await;
    let fence = Fence {
        run: "run-rt-walk".into(),
        step: "build".into(),
        attempt: "a1".into(),
    };
    let plain = workspace_token::mint(
        b"export-secret",
        &workspace_token::step_claims(fence.clone(), i64::MAX / 2, vec![h.parent.root.0.clone()]),
    );
    let w0 = h.state.blob_allow.walks.load(Ordering::Relaxed);
    for _ in 0..5 {
        let (s, _) = h
            .call_as(&plain, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
            .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }
    let plain_walks = h.state.blob_allow.walks.load(Ordering::Relaxed) - w0;
    let cached = workspace_token::mint(
        b"export-secret",
        &workspace_token::step_claims(
            Fence {
                run: "run-rt-walk-2".into(),
                ..fence
            },
            i64::MAX / 2,
            vec![h.parent.root.0.clone()],
        )
        .with_cache_roots(vec!["e".repeat(64)]),
    );
    let w1 = h.state.blob_allow.walks.load(Ordering::Relaxed);
    for _ in 0..5 {
        let (s, _) = h
            .call_as(&cached, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
            .await;
        assert_eq!(s, StatusCode::FORBIDDEN);
    }
    let cached_walks = h.state.blob_allow.walks.load(Ordering::Relaxed) - w1;
    assert_eq!(
        plain_walks, 1,
        "a plain token walks once, then denies from its entry"
    );
    assert_eq!(
        cached_walks, plain_walks,
        "an unwalkable cache root must not re-walk on every denied GET"
    );
}

/// Enforce mode, whole surface (amendments F2a + F7): a fenced token
/// reads a blob inside its roots closure via the FALLBACK WALK (no /flat
/// first — the cold-start path), and is refused a blob outside it on GET,
/// ranged GET and HEAD alike, with the 403 body naming blob and fence.
/// Browse reads anything — its authorization is the API's RBAC, upstream,
/// and the bypass is deliberate, not an oversight.
#[tokio::test]
async fn enforce_gates_get_head_and_range_to_the_roots_closure() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.state.blob_allow.set_mode(BlobAuthzMode::Enforce);

    let fenced = h.step_token("run-authz", "build", "a1");
    let inside = in_closure_blob();
    let (status, body) = h
        .call_as(&fenced, "GET", &format!("/v1/cas/blobs/{inside}"), None)
        .await;
    assert!(
        status.is_success(),
        "an in-closure blob must serve via the fallback walk: {body}"
    );
    assert!(
        h.state.blob_allow.walks.load(Ordering::Relaxed) >= 1,
        "no /flat ran, so this authorization must have walked"
    );

    let foreign = seed_foreign_blob(&h).await;
    let (status, body) = h
        .call_as(&fenced, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "GET outside the closure");
    assert!(
        body.contains(&foreign) && body.contains("run-authz"),
        "the 403 body must name the blob and the fence (F2a): {body}"
    );

    let (status, _) = h
        .call_as(&fenced, "HEAD", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "HEAD discloses the size and shares the gate (F7)"
    );
    assert_eq!(
        ranged_get_as(&h, &fenced, &format!("/v1/cas/blobs/{foreign}")).await,
        StatusCode::FORBIDDEN,
        "a ranged GET is the same bytes through a window (F7)"
    );

    // Browse bypasses the allowlist BY DESIGN.
    let (status, _) = h
        .call("GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert!(status.is_success(), "browse reads anything");
}

/// The production hot path pays nothing (the piggyback): an authorized
/// Read-scope `/flat` seeds the token's allowlist, so the blob GETs that
/// follow it — the fetch sequence — check a binary search and never walk.
#[tokio::test]
async fn the_flat_piggyback_seeds_the_allowlist_so_the_hot_path_never_walks() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.state.blob_allow.set_mode(BlobAuthzMode::Enforce);

    let fenced = h.step_token("run-piggyback", "build", "a1");
    let (status, body) = h
        .call_as(
            &fenced,
            "GET",
            &format!("/v1/cas/trees/{}/flat", h.parent.root.0),
            None,
        )
        .await;
    assert!(status.is_success(), "the authorized /flat itself: {body}");

    let inside = in_closure_blob();
    let (status, _) = h
        .call_as(&fenced, "GET", &format!("/v1/cas/blobs/{inside}"), None)
        .await;
    assert!(status.is_success(), "the piggybacked entry authorizes");
    assert_eq!(
        h.state.blob_allow.walks.load(Ordering::Relaxed),
        0,
        "the fetch sequence (/flat then blobs) must never pay a fallback walk"
    );
}

/// THE KEYSTONE (amendment F1): the write ledger is NEVER an input to
/// blob authorization. A fence PUTs (and thereby ledgers) a parent tree
/// naming a FOREIGN blob it merely learned the address of; under enforce
/// the blob GET is 403 and `/flat` of that tree is 403 (roots-only,
/// unchanged) — while the single-tree GET of the ledgered bytes stays
/// 200, pinning exactly where the ledger's vouching ends. Copying
/// `authorize_tree`'s Single arm into the blob gate would flip the first
/// assertion and reopen the ledger→blob escalation.
#[tokio::test]
async fn a_ledgered_tree_naming_a_foreign_blob_authorizes_neither_the_blob_nor_flat() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.state.blob_allow.set_mode(BlobAuthzMode::Enforce);

    let foreign = seed_foreign_blob(&h).await;
    // The attacker: a legitimate fenced token whose roots claim names the
    // parent snapshot — nothing reaching the foreign blob.
    let attacker = h.step_token("run-escalate", "build", "a1");

    // The escalation attempt: PUT (= ledger) a tree naming the foreign blob.
    let (tree_hash, tree_bytes) = scarab_storage::canonical_tree(vec![TreeEntry::new(
        "stolen.bin",
        TreeTarget::Blob(BlobHash(foreign.clone())),
    )])
    .expect("canonical tree");
    let (status, body) = h
        .put_raw_as(
            &attacker,
            &format!("/v1/cas/trees/{}", tree_hash.0),
            tree_bytes,
        )
        .await;
    assert!(status.is_success(), "the tree PUT itself is legal: {body}");

    // The ledger vouches for the exact bytes the fence uploaded…
    let (status, _) = h
        .call_as(
            &attacker,
            "GET",
            &format!("/v1/cas/trees/{}", tree_hash.0),
            None,
        )
        .await;
    assert!(
        status.is_success(),
        "single-tree GET of a ledgered hash is the drain's read-back — unchanged"
    );
    // …and for NOTHING reachable from them.
    let (status, _) = h
        .call_as(
            &attacker,
            "GET",
            &format!("/v1/cas/trees/{}/flat", tree_hash.0),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "/flat stays roots-only");
    let (status, body) = h
        .call_as(&attacker, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the ledger must never authorize a blob read — the F1 keystone: {body}"
    );
}

/// Amendment F3, both directions: only a COMPLETE walk with a negative
/// answer denies. A roots claim whose tree exists walks to completion and
/// 403s a foreign blob; a roots claim naming a tree the Depot does not
/// hold cannot complete the walk, and the SAME read is a 500 — retryable
/// weather, never a terminal denial.
#[tokio::test]
async fn an_incomplete_walk_is_a_500_and_only_a_complete_walk_denies() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.state.blob_allow.set_mode(BlobAuthzMode::Enforce);
    let foreign = seed_foreign_blob(&h).await;

    // Complete walk, negative answer: deny.
    let complete = token_with_roots("run-complete", vec![h.parent.root.0.clone()]);
    let (status, _) = h
        .call_as(&complete, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Incomplete walk (a root in no tier): 500, never 403.
    let broken = token_with_roots("run-broken", vec!["ab".repeat(32)]);
    let (status, body) = h
        .call_as(&broken, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "a walk that cannot complete proves nothing (F3): {body}"
    );
}

/// Log mode (amendment 8) computes the identical allowlist and only the
/// deny site differs: the out-of-closure read serves 200, the would-deny
/// counter climbs (and shows on /metrics), and enforce's counter stays
/// untouched. Off computes NOTHING — no walk, no counter.
#[tokio::test]
async fn log_mode_counts_would_denies_and_off_mode_does_no_work() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    // The harness default IS the shipped default (log) — asserted, since
    // the rollout story depends on it.
    assert_eq!(h.state.blob_allow.mode(), BlobAuthzMode::Log);

    let fenced = h.step_token("run-log", "build", "a1");
    let foreign = seed_foreign_blob(&h).await;
    let (status, _) = h
        .call_as(&fenced, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert!(status.is_success(), "log mode never refuses");
    assert_eq!(
        h.state.blob_allow.would_deny_log.load(Ordering::Relaxed),
        1,
        "…but it counts what enforce WOULD have refused"
    );
    assert_eq!(
        h.state
            .blob_allow
            .would_deny_enforce
            .load(Ordering::Relaxed),
        0
    );
    let walks_after_log = h.state.blob_allow.walks.load(Ordering::Relaxed);
    assert!(walks_after_log >= 1, "log mode ran the real walk");
    let (_, metrics_body) = h.call("GET", "/metrics", None).await;
    assert!(
        metrics_body.contains("scarab_depot_blob_authz_would_deny_total{mode=\"log\"} 1"),
        "the flip-to-enforce evidence is on /metrics: {metrics_body}"
    );

    h.state.blob_allow.set_mode(BlobAuthzMode::Off);
    let (status, _) = h
        .call_as(&fenced, "GET", &format!("/v1/cas/blobs/{foreign}"), None)
        .await;
    assert!(status.is_success());
    assert_eq!(
        h.state.blob_allow.walks.load(Ordering::Relaxed),
        walks_after_log,
        "off mode does no allowlist work at all"
    );
    assert_eq!(
        h.state.blob_allow.would_deny_log.load(Ordering::Relaxed),
        1,
        "off mode counts nothing"
    );
}

/// Eviction is an economy, never an answer: an entry LRU-evicted under a
/// shrunken cap rebuilds on the next read (one more walk, same 200), and
/// an EXPIRED token dies at `authenticate` (401) — the allowlist is never
/// consulted for a credential that no longer verifies.
#[tokio::test]
async fn an_evicted_entry_rebuilds_and_an_expired_token_dies_at_authenticate() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.state.blob_allow.set_mode(BlobAuthzMode::Enforce);
    // Small enough that two parent-closure entries cannot coexist.
    h.state.blob_allow.inner.lock().unwrap().cap_bytes = 64;

    let inside = in_closure_blob();
    let t1 = h.step_token("run-evict-1", "build", "a1");
    let t2 = h.step_token("run-evict-2", "build", "a1");
    let uri = format!("/v1/cas/blobs/{inside}");

    let (status, _) = h.call_as(&t1, "GET", &uri, None).await;
    assert!(status.is_success());
    let (status, _) = h.call_as(&t2, "GET", &uri, None).await;
    assert!(status.is_success(), "t2's grant evicts t1's entry");
    let (status, _) = h.call_as(&t1, "GET", &uri, None).await;
    assert!(status.is_success(), "t1 rebuilds after eviction");
    assert_eq!(
        h.state.blob_allow.walks.load(Ordering::Relaxed),
        3,
        "three cold reads under a starved cap = three walks (the rebuild is real)"
    );

    let expired = workspace_token::mint(
        b"export-secret",
        &workspace_token::step_claims(
            Fence {
                run: "run-expired".into(),
                step: "build".into(),
                attempt: "a1".into(),
            },
            1_000, // 2001 — long past
            vec![h.parent.root.0.clone()],
        ),
    );
    let (status, _) = h.call_as(&expired, "GET", &uri, None).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "expiry is authenticate's refusal; the allowlist never sees the token"
    );
}

/// The singleflight, with the interleaving CONSTRUCTED (the repo's
/// concurrency lesson — never race a few-syscall window): the first
/// miss's walk is parked on the test gate, the second miss provably
/// attaches to the SAME in-flight walk (its first poll returns Pending
/// instead of starting walk #2), and after release both callers hold the
/// closure while the walk counter reads ONE.
#[tokio::test]
async fn concurrent_misses_on_one_token_share_one_walk() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.state.blob_allow.set_mode(BlobAuthzMode::Enforce);

    let run = "run-singleflight";
    let claims = workspace_token::step_claims(
        Fence {
            run: run.into(),
            step: "build".into(),
            attempt: "a1".into(),
        },
        i64::MAX / 2,
        vec![h.parent.root.0.clone()],
    );
    let token = workspace_token::mint(b"export-secret", &claims);
    let key = {
        let headers = {
            let mut m = HeaderMap::new();
            m.insert(WORKSPACE_TOKEN_HEADER, token.parse().unwrap());
            m
        };
        blob_authz_key(&headers).expect("key")
    };

    let (arrived_tx, arrived_rx) = tokio::sync::oneshot::channel();
    let (proceed_tx, proceed_rx) = tokio::sync::oneshot::channel();
    *BLOB_WALK_GATE.lock().unwrap() = Some((run.to_string(), arrived_tx, proceed_rx));

    let mut f1 = Box::pin(singleflight_walk(&h.state, key, &claims));
    assert!(
        futures::future::poll_immediate(f1.as_mut()).await.is_none(),
        "walk #1 is parked on the gate"
    );
    arrived_rx.await.expect("the gated walk signalled arrival");

    // The window under test: a second miss while walk #1 is in flight.
    let mut f2 = Box::pin(singleflight_walk(&h.state, key, &claims));
    assert!(
        futures::future::poll_immediate(f2.as_mut()).await.is_none(),
        "walk #2 must attach to walk #1, not run"
    );

    proceed_tx.send(()).expect("release the gate");
    let (r1, r2) = futures::join!(f1, f2);
    let (r1, r2) = (r1.expect("walk result"), r2.expect("walk result"));
    assert_eq!(r1, r2, "both callers hold the same closure");
    assert!(
        r1.blobs
            .binary_search(&hex32(&in_closure_blob()).unwrap())
            .is_ok(),
        "and it is the real closure"
    );
    assert_eq!(
        h.state.blob_allow.walks.load(Ordering::Relaxed),
        1,
        "ONE walk served both misses"
    );
    assert!(
        h.state.blob_allow.inflight.lock().unwrap().is_empty(),
        "the singleflight slot is cleared after completion"
    );
}

/// Amendment F4 at the unit grain: a closure over the per-entry cap is
/// never cached — the entry is dropped, so its token walks per-request
/// instead of thrashing every other token out of the LRU — while an
/// under-cap closure caches normally.
#[test]
fn an_over_threshold_closure_is_never_cached() {
    let list = BlobAllowlist::new(BlobAuthzMode::Enforce);
    let key = [7u8; 32];
    let roots = vec!["r".repeat(64)];

    // The production cap is 64 MiB of hashes; shrunk so the fixture is not.
    list.inner.lock().unwrap().max_entry_blobs = 3;
    let huge: Vec<[u8; 32]> = (0..4u8).map(|i| [i; 32]).collect();
    list.grant(key, i64::MAX / 2, &roots, Arc::new(huge));
    assert!(
        list.inner.lock().unwrap().entries.is_empty(),
        "a pathological token must not occupy the LRU (F4)"
    );

    list.grant(key, i64::MAX / 2, &roots, Arc::new(vec![[1u8; 32]]));
    assert!(matches!(
        list.lookup(&key, &[1u8; 32], &roots, 0),
        BlobAllowVerdict::Allowed
    ));
}

/// The completeness rule at the unit grain (review item on F3): an entry
/// seeded by a PARTIAL piggyback — a token claiming roots [A, B] whose
/// `/flat`s covered only A — must answer Miss (fall to the walk) for a
/// blob it lacks, never Deny: absence from a partial entry proves
/// nothing. Kills the mutation flipping the completeness check's `all`
/// to `any` (one seen root would then vouch for the whole claim and
/// wrongly deny B's blobs); the same probe under a claim the entry DOES
/// cover pins the deny side, so the check cannot drift in either
/// direction.
#[test]
fn a_partial_piggyback_entry_misses_it_never_denies() {
    let list = BlobAllowlist::new(BlobAuthzMode::Enforce);
    let key = [9u8; 32];
    let root_a = "a".repeat(64);
    let root_b = "b".repeat(64);
    let claimed = vec![root_a.clone(), root_b.clone()];
    let in_entry = [1u8; 32];
    let absent = [2u8; 32];

    // The piggyback seeded root A only.
    list.grant(
        key,
        i64::MAX / 2,
        std::slice::from_ref(&root_a),
        Arc::new(vec![in_entry]),
    );

    assert!(
        matches!(
            list.lookup(&key, &in_entry, &claimed, 0),
            BlobAllowVerdict::Allowed
        ),
        "membership answers regardless of completeness"
    );
    assert!(
        matches!(
            list.lookup(&key, &absent, &claimed, 0),
            BlobAllowVerdict::Miss
        ),
        "an entry covering only [A] of a claim [A, B] must MISS an absent \
             blob — it could live under B, and only a complete walk may deny (F3)"
    );
    assert!(
        matches!(
            list.lookup(&key, &absent, std::slice::from_ref(&root_a), 0),
            BlobAllowVerdict::DeniedComplete
        ),
        "…while the same entry IS complete for a claim of [A] alone, and denies"
    );
}

/// Unwalkable cache roots at the unit grain: they complete the entry
/// (an absent blob is denied from it) but grant nothing, and a root that
/// a piggyback seeds later is a grant again. The partial-piggyback rule
/// above still holds for a cache root never tried: only a walk that
/// FAILED on it may count it.
#[test]
fn an_unwalkable_cache_root_completes_the_entry_without_granting() {
    let list = BlobAllowlist::new(BlobAuthzMode::Enforce);
    let key = [7u8; 32];
    let required = "a".repeat(64);
    let cache = "c".repeat(64);
    let claimed = vec![required.clone(), cache.clone()];
    let input = [1u8; 32];
    let cached = [3u8; 32];

    list.grant(
        key,
        i64::MAX / 2,
        std::slice::from_ref(&required),
        Arc::new(vec![input]),
    );
    assert!(
        matches!(
            list.lookup(&key, &cached, &claimed, 0),
            BlobAllowVerdict::Miss
        ),
        "a cache root no walk has tried must not count toward completeness"
    );

    list.grant_with_unwalkable(
        key,
        i64::MAX / 2,
        std::slice::from_ref(&required),
        std::slice::from_ref(&cache),
        Arc::new(vec![input]),
    );
    assert!(
        matches!(
            list.lookup(&key, &cached, &claimed, 0),
            BlobAllowVerdict::DeniedComplete
        ),
        "an unwalkable cache root completes the entry and grants nothing"
    );

    // The Cache tree reaches this replica and a /flat on it seeds it.
    list.grant(
        key,
        i64::MAX / 2,
        std::slice::from_ref(&cache),
        Arc::new(vec![cached]),
    );
    assert!(
        matches!(
            list.lookup(&key, &cached, &claimed, 0),
            BlobAllowVerdict::Allowed
        ),
        "a root that walked later is a grant"
    );
}
