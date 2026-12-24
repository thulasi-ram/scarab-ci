//! The tree routes: a tree's canonical bytes, the fenced tree write, and the
//! flat manifest of a snapshot.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use scarab_executor_k8s::workspace_token::Scope;
use scarab_storage::content::{FlatDir, FlatEntry, FlatManifest};
use scarab_storage::{BlobHash, ObjectStore, StorageError, TreeBodyRefusal, TreeHash, TreeTarget};
use scarab_storage_s3::pack::PackMemberKind;

use crate::base::config::BlobAuthzMode;

use crate::depot::workspaced::auth::{
    authorize_tree, fence_claim, ledger_append, valid_address, Authenticated, TreeRead,
};
use crate::depot::workspaced::blob_authz::{blob_authz_key, cache_root_in_scope, hex32};
use crate::depot::workspaced::have::is_in_packs;
use crate::depot::workspaced::marks::seed_warm;
use crate::depot::workspaced::pack::{
    blob_size_via_pack_then_loose, durability_of, pack_append, run_packs,
    tree_bytes_via_pack_then_loose, tree_entries_anywhere, Durability,
};
use crate::depot::workspaced::{
    touch_warm_read, warm_blob_path, warm_tree_path, warm_volume_error,
};
use crate::depot::workspaced::{WorkspaceState, WsError};

// ---------------------------------------------------------------------------
// Trees
// ---------------------------------------------------------------------------

/// `GET /v1/cas/trees/{hash}` — the stored bytes, **verbatim**.
///
/// Not `Json<Vec<TreeEntry>>`. Re-serialising here would mean the bytes a client
/// hashes are not the bytes we hashed, and a tree's hash IS its canonical bytes.
pub(super) async fn get_tree(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    Path(hash): Path<String>,
) -> Result<Response, WsError> {
    // Normalized BEFORE authorization: the roots claim and the write ledger
    // hold bare hex, so a tagged spelling must be stripped for them to match.
    let hash = valid_address(&hash)?;
    authorize_tree(&state, claims, &hash, TreeRead::Single).await?;
    let bytes = match state.warm.get(&format!("trees/{hash}")).await {
        Ok(bytes) => {
            touch_warm_read(warm_tree_path(&state, &hash), None);
            bytes
        }
        // Warm miss: pack index first, loose cold second (dual-read).
        Err(StorageError::NotFound) => tree_bytes_via_pack_then_loose(&state, &hash).await?,
        Err(e) => return Err(e.into()),
    };
    let mut resp = bytes.into_response();
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    Ok(resp)
}

/// `PUT /v1/cas/trees/{hash}` — store canonical tree bytes under their hash.
///
/// The body is parsed **only to validate** — that it is a tree this service could
/// walk, and (via re-serialisation) that it is in this Depot's own canonical form;
/// the bytes that get stored are the bytes that arrived, verbatim. Storing a tree
/// nobody can parse would turn a client bug into a `/flat` failure much later,
/// which is exactly the kind of deferred diagnosis ADR-0048 refuses — and storing
/// one this binary canonicalises differently would fork the address space (see the
/// skew check below).
pub(super) async fn put_tree(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    headers: HeaderMap,
    Path(hash): Path<String>,
    body: axum::body::Bytes,
) -> Result<Response, WsError> {
    let hash = valid_address(&hash)?;
    let durability = durability_of(&headers, fence_claim(&claims))?;

    let skew = match scarab_storage::verify_tree_body(&hash, &body) {
        Ok(()) => None,
        Err(TreeBodyRefusal::WrongHash { actual }) => {
            tracing::warn!(
                claimed = %hash,
                actual = %actual,
                "workspace service: 400 — tree body does not hash to its address"
            );
            return Err(WsError::BadRequest(format!(
                "body hashes to {actual}, not {hash}"
            )));
        }
        Err(TreeBodyRefusal::NotATree(e)) => {
            return Err(WsError::BadRequest(format!(
                "body is not a canonical tree entry list: {e}"
            )))
        }
        Err(TreeBodyRefusal::Canonicalise(e)) => {
            return Err(WsError::Backend(format!(
                "re-canonicalising a tree body: {e}"
            )))
        }
        Err(TreeBodyRefusal::Skew { canonical_len }) => Some(canonical_len),
    };

    // The canonicalisation-skew tripwire (ADR-0061 s8), at the one boundary where
    // it is a genuine cross-binary comparison. The body was canonicalised by the
    // CLIENT's linked `scarab_storage::canonical_tree_bytes`; `verify_tree_body`
    // re-serialised the parsed entries through THIS binary's copy of the same
    // function and compared bytes: the client-version-vs-Depot-version check the old `TieredCas`
    // tripwire claimed to be and could not be (both of its hashes came from one
    // compiled function in one process — see `scarab_storage::tiered`'s module
    // docs). A mismatch here means the two binaries disagree on canonical form:
    // storing the body verbatim would file, under one address, bytes this Depot
    // can never reproduce from their parse — `/flat` would still walk it, but a
    // re-serialising reader (an index rebuild, a backfill) would mint a
    // second address for the same tree and every lookup would half-work. Refused
    // at the door, fail-closed: the evolution rule on `canonical_tree_bytes`
    // (additive `Option` fields only) is what keeps this 400 unreachable across a
    // compatible rollout.
    if let Some(canonical_len) = skew {
        tracing::error!(
            claimed = %hash,
            body_len = body.len(),
            canonical_len = canonical_len,
            "workspace service: 400 — tree canonicalisation SKEW between the client's linked \
             scarab-storage and this Depot's (ADR-0061 s8)"
        );
        return Err(WsError::BadRequest(format!(
            "canonicalisation skew: the body parses as a tree entry list but is not this \
             Depot's canonical form for it ({} bytes received, {} bytes re-canonicalised). \
             The client and this Depot link different versions of \
             scarab_storage::canonical_tree_bytes; the tree format may only evolve by \
             additive Option fields",
            body.len(),
            canonical_len
        )));
    }

    // **Warm, plus the fence's pack** — same shape as `put_blob`: durable
    // implies a fence (`durability_of` refuses the fenceless durable label at
    // the door), and a fenceless PUT is a cache entry only. It matters MORE
    // for a tree than for a blob, because a tree is the address an Attempt
    // records as its evidence: a root that exists only in warm is a snapshot
    // the durable record points at and cannot produce, and the drain record's
    // commit — packs sealed, index rows landed — is the one statement that
    // this is no longer so.
    let already = seed_warm(
        &state,
        PackMemberKind::Tree,
        &hash,
        body.to_vec(),
        fence_claim(&claims),
    )
    .await?;

    // The write ledger (git-bug `212bb13`): a fence-claimed PUT is that fence
    // *owning* this tree — it is what authorises the fence's own read-back of a
    // tree no roots claim names, and what a drain record's validation demands
    // membership in. Appended after the warm write so the ledger never vouches
    // for a tree warm does not hold; failure fails the PUT (the re-PUT is
    // idempotent), because a stored-but-unledgered tree would fail this fence's
    // drain record later with a worse diagnosis.
    if let Some(fence) = fence_claim(&claims) {
        ledger_append(&state, fence, &hash).await?;
        // The ledger records ALL fence tree PUTs (cache-only included — losing
        // a cache-only row only re-restricts reads); the PACK records only the
        // durable subset (ADR-0067 part 8: the footers are the rebuildable
        // authority for what is durable, nothing else), and of that only what
        // no finished drain of the Run has stored (git-bug 0bd6b39).
        if durability == Durability::Durable
            && !is_in_packs(&state.db, &run_packs(&state, fence).await?, &hash).await?
        {
            pack_append(&state, fence, PackMemberKind::Tree, &hash, &body).await?;
        }
    }

    Ok(if already {
        StatusCode::OK.into_response()
    } else {
        StatusCode::CREATED.into_response()
    })
}

/// `GET /v1/cas/trees/{hash}/flat` — the whole subtree in **one** call.
///
/// Not optional. Without it, materialising a 50 000-file checkout is 50 000
/// sequential tree round trips, which is precisely the cost ADR-0061's s0
/// measurement identified as dominant (81–88% of a Step boundary, tracking file
/// count rather than bytes). It is cheap here: a walk of trees this service
/// already holds.
///
/// **Caveat, stated so it does not surprise anyone.** `FlatEntry.size` is not
/// recorded in a `TreeEntry` — the service measures the blob it holds. A
/// snapshot that exists **only in cold** therefore has to be pulled into warm
/// before sizes can be reported, so `/flat` on a cold-only root is a *slow
/// path*, not an error.
pub(super) async fn get_flat(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    headers: HeaderMap,
    Path(hash): Path<String>,
) -> Result<Json<FlatManifest>, WsError> {
    // Normalized before authorization, as in `get_tree`.
    let hash = valid_address(&hash)?;
    let claims = authorize_tree(&state, claims, &hash, TreeRead::Flat).await?;
    // A root only the `cache_roots` claim names is a Cache restore. 404, not
    // 403: the restoring Step did nothing wrong, and the helper reads any
    // failure as a miss.
    if matches!(claims.scope, Scope::Read)
        && !claims.roots.contains(&hash)
        && !cache_root_in_scope(&state, &claims.fence, &hash).await
    {
        return Err(WsError::NotFound);
    }
    let manifest = flatten(&state, &TreeHash(hash.clone())).await?;

    // The blob-authz piggyback (ticket 52ef3aa): an authorized Read-scope
    // `/flat` already walked the closure, so its manifest seeds the token's
    // allowlist for free — the production fetch sequence is exactly
    // `/flat` → N× blob GET, so the hot path never pays a fallback walk.
    // SAFE against the ledger escalation (amendment F1) because the Flat arm
    // of `authorize_tree` has no ledger arm: reaching this line with Read
    // scope proves `hash` is in the token's roots CLAIM. Browse never seeds
    // (it bypasses the gate, and its empty roots claim would read as a
    // complete-and-empty closure).
    if state.blob_allow.mode() != BlobAuthzMode::Off && matches!(claims.scope, Scope::Read) {
        if let Some(key) = blob_authz_key(&headers) {
            // All-or-nothing: a manifest blob that failed to decode (cannot
            // happen for addresses `put_tree` validated) must not leave a
            // HOLE in an entry that then claims completeness for this root —
            // that would wrongly deny the missing blob under enforce. Skip
            // the seed instead; the fallback walk stays the safety net.
            let blobs: Option<Vec<[u8; 32]>> =
                manifest.entries.iter().map(|e| hex32(&e.blob.0)).collect();
            if let Some(mut blobs) = blobs {
                blobs.sort_unstable();
                blobs.dedup();
                state.blob_allow.grant(
                    key,
                    claims.exp,
                    std::slice::from_ref(&hash),
                    Arc::new(blobs),
                );
            }
        }
    }

    Ok(Json(manifest))
}

/// Breadth-first so parents land in `dirs` before their children — a consumer
/// can `mkdir` straight down the list.
async fn flatten(state: &WorkspaceState, root: &TreeHash) -> Result<FlatManifest, WsError> {
    let mut entries: Vec<FlatEntry> = Vec::new();
    let mut dirs: Vec<FlatDir> = Vec::new();
    // (tree, path-prefix). The root itself is not listed in `dirs`: nothing
    // names it, so it has no recorded mode or mtime (`Cas::ingest`).
    let mut queue: std::collections::VecDeque<(TreeHash, String)> =
        std::collections::VecDeque::new();
    queue.push_back((root.clone(), String::new()));

    while let Some((tree, prefix)) = queue.pop_front() {
        let mut children = tree_entries_anywhere(state, &tree).await?;
        // Canonical order, so two calls for the same root produce the same
        // manifest byte-for-byte.
        children.sort_by(|a, b| a.name.cmp(&b.name));
        for entry in children {
            let path = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{prefix}/{}", entry.name)
            };
            match &entry.target {
                // A symlink is a Blob whose content is the link target and whose
                // mode says MODE_SYMLINK — git's layout, and deliberately NOT a
                // third variant here either (see `scarab_storage::content`).
                TreeTarget::Blob(blob) => {
                    let size = blob_size(state, blob).await?;
                    entries.push(FlatEntry {
                        path,
                        blob: blob.clone(),
                        size,
                        mode: entry.mode,
                        mtime_ms: entry.mtime_ms,
                    });
                }
                TreeTarget::Tree(sub) => {
                    dirs.push(FlatDir {
                        path: path.clone(),
                        mode: entry.mode,
                        mtime_ms: entry.mtime_ms,
                    });
                    queue.push_back((sub.clone(), path));
                }
            }
        }
    }

    Ok(FlatManifest {
        root: root.clone(),
        entries,
        dirs,
    })
}

/// A blob's size: `stat` the warm file, and only if it is not there pay for a
/// cold read (which backfills warm, so the next walk is cheap).
async fn blob_size(state: &WorkspaceState, blob: &BlobHash) -> Result<u64, WsError> {
    let path = warm_blob_path(state, &blob.0);
    match tokio::fs::metadata(&path).await {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            blob_size_via_pack_then_loose(state, &blob.0).await
        }
        Err(e) => Err(warm_volume_error("flat blob_size", &path, e)),
    }
}
