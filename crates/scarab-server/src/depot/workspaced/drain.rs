//! The drain rendezvous (git-bug 212bb13): the drain record a finished step
//! leaves, the closure check before a success record, and reading it back.

use std::collections::HashSet;
#[cfg(test)]
use std::sync::Mutex;
use std::sync::PoisonError;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use scarab_executor_k8s::workspace_token::Fence;
use scarab_storage::{tagged_address, HashAlgo, ObjectStore, StorageError, TreeEntry, TreeTarget};
use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::auth::{
    fence_claim, read_ledger, require_browse, valid_address, valid_hash, Authenticated,
};
use crate::depot::workspaced::fence_key;
use crate::depot::workspaced::have::{
    durable_present_of, recheck_closure_present, record_borrow_edges,
};
use crate::depot::workspaced::pack::{
    discard_commit_pack, insert_pack_rows, seal_fence_bodies, tree_bytes_via_pack_then_loose,
    write_commit_pack,
};
use crate::depot::workspaced::{fence_rows_error, warm_blob_path, warm_volume_error};
use crate::depot::workspaced::{
    now_secs, WorkspaceState, WsError, DRAIN_RECORD_VERSION, DRAIN_STATE_INCOMPLETE_CODE,
};

// ---------------------------------------------------------------------------
// The drain rendezvous (git-bug 212bb13)
// ---------------------------------------------------------------------------

/// Why an in-Pod drain did not publish. `kind` is the classifier's key on the
/// control plane — `OutputContract` is the one Fatal(Config) class; the other
/// two stay transient — so the strings are the wire contract, verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrainErrorKind {
    OutputContract,
    Ingest,
    RecordPost,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrainErrorDto {
    pub kind: DrainErrorKind,
    pub detail: String,
}

/// What one in-Pod drain reports — the record the control plane classifies
/// **record-first**: the exec's status frame can be lost, this cannot, because
/// it is persisted here before the POST answers 200.
///
/// Exact wire shape pinned by git-bug `212bb13`'s stage-1 contract; the fence
/// it belongs to is deliberately NOT in the body — it comes from the POSTing
/// token's own claims, so there is nothing to mismatch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DrainRecord {
    /// The ingested root. Must be in the posting fence's write ledger.
    pub root: String,
    /// The pruned (published) root, when pruning changed anything. When present
    /// it is the effective root the closure validation walks.
    #[serde(default)]
    pub pruned_root: Option<String>,
    #[serde(default)]
    pub identity: Option<String>,
    pub files: u64,
    pub tree_bytes: u64,
    pub blobs_uploaded: u64,
    pub bytes_uploaded: u64,
    pub have_hits: u64,
    pub ingest_ms: u64,
    pub prune_ms: u64,
    /// Keyed-cache saves (ADR-0065 s1): declared cache dir → its subtree
    /// root. Additive, serde-defaulted (the 212bb13 wire rule) — an older
    /// helper posts none. Every named root must be in the posting fence's
    /// OWN write ledger or the whole drain is refused 422 (dbe05e5 amendment
    /// #3): a root the fence never PUT is a forged mapping (cache poisoning
    /// with a foreign hash) or a serious client bug, and integrity is never
    /// best-effort.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cache_roots: std::collections::BTreeMap<String, String>,
    /// Absent = success. A success record is write-once (`409` on a second
    /// POST); an error record may be overwritten by any later POST.
    #[serde(default)]
    pub error: Option<DrainErrorDto>,
}

/// The stored envelope around a [`DrainRecord`] — one `depot_drain_records`
/// row (ADR-0067 part 2): versioned ([`DRAIN_RECORD_VERSION`]) so
/// a future reader refuses rather than mis-parses, and carrying the fence in
/// clear because the row's key is a hash of it — a record an operator finds in
/// the table must say whose it is.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct StoredDrainRecord {
    version: u32,
    run: String,
    step: String,
    attempt: String,
    posted_at: i64,
    record: DrainRecord,
}

/// Read the stored drain record for `fence`, or `None`. A row that exists and
/// does not parse is an error, never silently "absent" — absence licenses a
/// fresh POST, and a corrupt record must not be overwritable by accident.
pub(super) async fn read_drain_record(
    state: &WorkspaceState,
    fence: &Fence,
) -> Result<Option<StoredDrainRecord>, WsError> {
    read_drain_record_by_key(state, &fence_key(fence)).await
}

/// [`read_drain_record`] addressed by the [`fence_key`] directly — the GET
/// route's resolution: the key IS the record's address, no fence parsing.
async fn read_drain_record_by_key(
    state: &WorkspaceState,
    key: &str,
) -> Result<Option<StoredDrainRecord>, WsError> {
    let row: Option<(i32, String, String, String, i64, serde_json::Value)> = sqlx::query_as(
        "SELECT version, run, step, attempt, posted_at, record \
         FROM depot_drain_records WHERE fence_key = $1",
    )
    .bind(key)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| fence_rows_error("read drain record", e))?;
    let Some((version, run, step, attempt, posted_at, record)) = row else {
        return Ok(None);
    };
    let version = u32::try_from(version).map_err(|_| {
        WsError::Backend(format!(
            "the drain record for fence key {key} has a negative version ({version})"
        ))
    })?;
    if version > DRAIN_RECORD_VERSION {
        return Err(WsError::Backend(format!(
            "the drain record for fence key {key} is version {version} and this \
             reader speaks {DRAIN_RECORD_VERSION}"
        )));
    }
    let record: DrainRecord = serde_json::from_value(record).map_err(|e| {
        WsError::Backend(format!(
            "the drain record for fence key {key} is not one: {e}"
        ))
    })?;
    Ok(Some(StoredDrainRecord {
        version,
        run,
        step,
        attempt,
        posted_at,
        record,
    }))
}

/// The verdict of a drain record's server-side validation: complete, or the
/// **first missing address** — which is the whole detail a 422 carries, because
/// the drain that gets it back needs to know what to re-upload or re-PUT.
pub(super) enum ClosureVerdict {
    /// The walk succeeded. Carries the walked closure — every tree and blob
    /// hex the effective root reaches — so `post_drain` can verify the SAME
    /// set is durable (sealed into this drain's packs or already in the pack
    /// index) before committing a success record: warm presence and ledger
    /// membership both survive a Depot restart, the in-memory pack session
    /// does not, and a success record over zero pack rows would be durable
    /// evidence that does not exist.
    Complete {
        trees: HashSet<String>,
        blobs: HashSet<String>,
    },
    Missing(String),
}

/// How many reads the closure validation keeps in flight at once — the
/// per-level tree reads and the warm blob probes in
/// [`validate_drain_closure`] (ticket `1d4b3ce`). 16 matches the drain
/// client's own upload `CONCURRENCY`: validating a snapshot never works the
/// Depot harder than uploading it did.
const VALIDATE_CLOSURE_CONCURRENCY: usize = 16;

/// Blobs per blocking stat task in [`validate_drain_closure`]'s warm probe:
/// large enough that the `spawn_blocking` hop is noise against its chunk,
/// small enough that a 20k-blob snapshot still spreads across the whole
/// [`VALIDATE_CLOSURE_CONCURRENCY`] bound.
const VALIDATE_STAT_CHUNK: usize = 1024;

/// Validate a success record's closure against **the fence's ledger, warm OR
/// the pack index**. The tree walk used to be warm-only, on a rationale the
/// PG-backed ledger voided (a cold-only tree read as "a tree this fence
/// never wrote" — but the ledger check right above is the ledger check, on
/// shared rows, whichever replica the PUT landed on): since git-bug afb13c2
/// a scattered drain's trees legitimately sit in ANOTHER replica's warm and
/// in the shared index via its staged packs, so a warm miss here falls
/// through to [`tree_bytes_via_pack_then_loose`] — a ranged read any replica
/// can serve. Blobs check warm OR the durable pack index as before — the
/// drain's blob dedup keys on the index (ADR-0067 part 4), so an
/// already-durable blob is legitimately never re-uploaded to this replica's
/// warm. Bounded like [`reachable_set_of`]: BFS with a visited set, hashes only
/// in memory.
///
/// This sits on the drain's critical path and used to be strictly serial —
/// one awaited tree read at a time, then one `stat` per blob over the whole
/// snapshot (~520 ms at 20k files; ticket `1d4b3ce`). Two changes, neither of
/// which can move the verdict:
///
/// * **trees**: the BFS proceeds level by level, each level's reads
///   [`VALIDATE_CLOSURE_CONCURRENCY`]-bounded and consumed in level order,
///   so the ledger refusal and the first-missing-tree refusal stay
///   deterministic per level;
/// * **blobs**: the probe order is INVERTED — ONE batched
///   [`durable_present_of`] query over the whole blob set first (a large
///   drain's filled body packs are already staged rows by record time, so
///   the index usually vouches for most of the set), then bounded-concurrent
///   warm probes only for what the index lacks. A blob passes iff warm OR
///   durable — the same predicate in either order. The one behavioral delta
///   is deliberate: a durable blob's warm `stat` no longer runs, so a sick
///   warm volume cannot 500 a closure the index already vouches for. Index
///   errors stay errors (`durable_present_of` is a 500, never a miss), so
///   an index outage still cannot read as "absent".
pub(super) async fn validate_drain_closure(
    state: &WorkspaceState,
    ledger: &HashSet<String>,
    effective_root: &str,
    caller_fence_key: &str,
) -> Result<ClosureVerdict, WsError> {
    use futures::StreamExt;

    let mut visited: HashSet<String> = HashSet::new();
    let mut frontier: Vec<String> = vec![effective_root.to_string()];
    let mut blobs: HashSet<String> = HashSet::new();
    while !frontier.is_empty() {
        // The ledger check is an in-memory set lookup: run it over the whole
        // level before paying for any read, and dedupe against `visited` so a
        // tree shared by two parents is read once.
        let mut level: Vec<String> = Vec::new();
        for tree in frontier.drain(..) {
            if !visited.insert(tree.clone()) {
                continue;
            }
            if !ledger.contains(&tree) {
                return Ok(ClosureVerdict::Missing(format!(
                    "tree {tree} is not in this fence's write ledger"
                )));
            }
            level.push(tree);
        }
        // `buffered`, not `buffer_unordered`: results land in level order, so
        // the refusal below names the same tree run over run. Owned `String`
        // items, deliberately — an async block borrowing the iterator's
        // `&String` trips rustc's "implementation of `FnOnce` is not general
        // enough" when the router future's auto traits are checked.
        let reads: Vec<Result<Option<Vec<u8>>, WsError>> =
            futures::stream::iter(level.clone().into_iter().map(|tree| async move {
                match state.warm.get(&format!("trees/{tree}")).await {
                    Ok(bytes) => Ok(Some(bytes)),
                    Err(StorageError::NotFound) => {
                        match tree_bytes_via_pack_then_loose(state, &tree).await {
                            Ok(bytes) => Ok(Some(bytes)),
                            Err(WsError::NotFound) => Ok(None),
                            Err(e) => Err(e),
                        }
                    }
                    Err(e) => Err(WsError::Backend(e.to_string())),
                }
            }))
            .buffered(VALIDATE_CLOSURE_CONCURRENCY)
            .collect()
            .await;
        for (tree, read) in level.iter().zip(reads) {
            let Some(bytes) = read? else {
                return Ok(ClosureVerdict::Missing(format!(
                    "tree {tree} is neither in the warm tier nor readable \
                     from the pack index"
                )));
            };
            let entries: Vec<TreeEntry> = serde_json::from_slice(&bytes)
                .map_err(|e| WsError::Backend(format!("tree {tree} does not parse: {e}")))?;
            for entry in entries {
                match entry.target {
                    TreeTarget::Blob(blob) => {
                        blobs.insert(blob.0);
                    }
                    TreeTarget::Tree(sub) => frontier.push(sub.0),
                }
            }
        }
    }
    // Blobs: the durable pack index first, warm only for the remainder (see
    // the doc comment). The index leg exists because the drain's durable
    // dedup keys on the index (ADR-0067 part 4): a blob some earlier fence
    // already packed is skipped by the client and may legitimately be absent
    // from THIS replica's warm — refusing it would 422 every retried drain
    // forever, since the retry re-asks `/have` and re-skips the same upload.
    // Durable presence is the stronger fact anyway; reads range into the
    // pack and backfill warm.
    let durable = durable_present_of(
        &state.db,
        PackMemberKind::Blob,
        blobs.iter().map(String::as_str),
        Some(caller_fence_key),
    )
    .await?;
    let index_missing: Vec<(String, std::path::PathBuf)> = blobs
        .iter()
        .filter(|blob| !durable.contains(*blob))
        .map(|blob| (blob.clone(), warm_blob_path(state, blob)))
        .collect();
    // Chunked `spawn_blocking`, not one `tokio::fs::metadata` per blob: a
    // stat is a few microseconds of syscall under ~15µs of per-op executor
    // hop, so at snapshot scale the hops WERE the cost (measured: ~20k probes
    // dominated the serial 525 ms, and stayed ~290 ms probed individually at
    // concurrency 16). Same answer semantics as [`warm_has`], per path: found
    // is present, `NotFound` is absent, anything else is the volume failing —
    // a 500, never a miss.
    let mut probes = futures::stream::iter(
        index_missing
            .chunks(VALIDATE_STAT_CHUNK)
            .map(<[(String, std::path::PathBuf)]>::to_vec)
            .map(|chunk| {
                tokio::task::spawn_blocking(move || -> Result<Option<String>, WsError> {
                    for (blob, path) in chunk {
                        match std::fs::metadata(&path) {
                            Ok(_) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                return Ok(Some(blob))
                            }
                            Err(e) => return Err(warm_volume_error("stat", &path, e)),
                        }
                    }
                    Ok(None)
                })
            }),
    )
    .buffer_unordered(VALIDATE_CLOSURE_CONCURRENCY);
    while let Some(joined) = probes.next().await {
        let missing =
            joined.map_err(|e| WsError::Backend(format!("a closure stat task died: {e}")))??;
        if let Some(blob) = missing {
            return Ok(ClosureVerdict::Missing(format!(
                "blob {blob} is neither in the warm tier nor durable in the pack index"
            )));
        }
    }
    drop(probes);
    Ok(ClosureVerdict::Complete {
        trees: visited,
        blobs,
    })
}

/// The ONE machine-readable 422 (git-bug afb13c2): a scattered drain's
/// members can sit in another replica's open tail pack for up to the linger,
/// so the client retries THIS refusal in-process — every retry sees a
/// strictly larger index. A `code` field, not prose-matching; every other 422
/// stays prose because retrying a ledger/closure violation cannot help.
fn drain_state_incomplete_422(fence: &Fence, detail: String) -> Response {
    tracing::warn!(
        run = %fence.run,
        step = %fence.step,
        attempt = %fence.attempt,
        detail = %detail,
        "workspace service: 422 — drain record refused (retryable: staged packs \
         may still be inside another replica's linger window)"
    );
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({
            "code": DRAIN_STATE_INCOMPLETE_CODE,
            "detail": detail,
        })),
    )
        .into_response()
}

/// A one-shot seam for the tests ONLY: run something in the window between
/// [`post_drain`]'s durable-presence gate and its record transaction, after
/// its commit pack is written — exactly where a concurrent pack-reclaim pass
/// can delete the fence's staged rows out from under a gate that already
/// passed (git-bug ad79c90), or another POST can commit its record. The
/// repo's concurrency-test lesson applies: this window is a few queries wide,
/// so a scheduled race would miss it essentially always — the interleaving is
/// CONSTRUCTED instead. Keyed by fence so parallel tests in one binary cannot
/// trip each other's hooks.
#[cfg(test)]
type AfterDrainGateHook = Box<
    dyn FnOnce(sqlx::PgPool) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send,
>;

#[cfg(test)]
pub(super) static AFTER_DRAIN_GATE_HOOK: Mutex<Option<(String, AfterDrainGateHook)>> =
    Mutex::new(None);

#[cfg(test)]
async fn run_after_drain_gate_hook(state: &WorkspaceState, fence_key: &str) {
    let hook = {
        let mut slot = AFTER_DRAIN_GATE_HOOK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match slot.take() {
            Some((key, hook)) if key == fence_key => Some(hook),
            other => {
                *slot = other;
                None
            }
        }
    };
    if let Some(hook) = hook {
        hook(state.db.clone()).await;
    }
}

/// `POST /v1/drains` — an in-Pod drain deposits its record, and the answer is
/// the deposit having *happened*: persisted on disk, keyed by the **token's**
/// fence, before the 200.
///
/// Validation before persistence, in the pinned order (git-bug `212bb13`):
/// the named roots must be in this fence's write ledger; the effective root's
/// whole closure must be readable in warm (trees also ledgered, blobs present);
/// and — success records only — the same closure must be DURABLE (sealed into
/// this POST's own packs or already in the pack index) before anything commits,
/// because warm and the ledger both survive the Depot restart that destroys the
/// in-memory pack session. Only then is the record written. A `422` names the
/// first missing address. An
/// **error** record skips the closure validation entirely — it exists precisely
/// because the ingest may not have happened, and refusing it would erase the
/// one classification (`OutputContract`) the control plane must not lose.
pub(super) async fn post_drain(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    Json(mut record): Json<DrainRecord>,
) -> Result<Response, WsError> {
    // Step-id charset is unvalidated (workspace_token.rs:473 pins that `/`, `|` etc.
    // are legal) — safe here only because the record's address is the length-prefixed
    // [`fence_key`] hash, never the raw fields as path or filename components.
    let Some(fence) = fence_claim(&claims).cloned() else {
        return Err(WsError::ScopeForbidden(
            "a drain record is posted with the draining step's own fence-claimed token; \
             a browse token reads records, it does not write them",
        ));
    };

    // Write-once for success: a stale retry must never overwrite a newer good
    // record. Checked before the (possibly expensive) closure walk; the
    // record upsert below enforces it again inside the transaction, for a
    // POST that raced past this read.
    if let Some(existing) = read_drain_record(&state, &fence).await? {
        if existing.record.error.is_none() {
            return Ok(success_record_exists_409(&fence));
        }
    }

    let refusal = |detail: String| {
        tracing::warn!(
            run = %fence.run,
            step = %fence.step,
            attempt = %fence.attempt,
            detail = %detail,
            "workspace service: 422 — drain record refused"
        );
        (StatusCode::UNPROCESSABLE_ENTITY, detail).into_response()
    };

    // The effective root's walked closure — kept from the validation so the
    // durable-presence gate below checks exactly the set that was validated.
    let mut closure: Option<(HashSet<String>, HashSet<String>)> = None;

    if record.error.is_none() {
        // Normalized INTO the record: the ledger checks below and the persisted
        // record itself must see bare hex, whichever spelling arrived.
        record.root = valid_address(&record.root)?;
        if let Some(pruned) = record.pruned_root.take() {
            record.pruned_root = Some(valid_address(&pruned)?);
        }
        if let Some(identity) = record.identity.take() {
            record.identity = Some(valid_address(&identity)?);
        }

        let ledger = read_ledger(&state, &fence).await?;
        if !ledger.contains(&record.root) {
            return Ok(refusal(format!(
                "root {} is not in this fence's write ledger",
                record.root
            )));
        }
        if let Some(pruned) = &record.pruned_root {
            if !ledger.contains(pruned) {
                return Ok(refusal(format!(
                    "pruned_root {pruned} is not in this fence's write ledger"
                )));
            }
        }
        // Cache saves (ADR-0065 s1, dbe05e5 amendment #3): every reported
        // cache root must be in this fence's OWN write ledger — the drain
        // PUTs all scan trees unconditionally, so a legitimate client
        // satisfies this by construction. A root that is NOT ledgered is a
        // forged mapping attempt (poisoning a key with a foreign tree the
        // client merely learned the hash of) or a serious client bug; both
        // fail the WHOLE drain loudly. Integrity is never best-effort —
        // availability is. Normalized into the record like the roots above,
        // so the persisted record and the CP's upsert see bare hex.
        {
            let mut normalized = std::collections::BTreeMap::new();
            for (dir, root) in std::mem::take(&mut record.cache_roots) {
                let root = valid_address(&root)?;
                if !ledger.contains(&root) {
                    return Ok(refusal(format!(
                        "cache root {root} (dir `{dir}`) is not in this fence's \
                         write ledger"
                    )));
                }
                normalized.insert(dir, root);
            }
            record.cache_roots = normalized;
        }
        let effective = record.pruned_root.as_deref().unwrap_or(&record.root);
        match validate_drain_closure(&state, &ledger, effective, &fence_key(&fence)).await? {
            ClosureVerdict::Complete { trees, blobs } => closure = Some((trees, blobs)),
            ClosureVerdict::Missing(detail) => return Ok(refusal(detail)),
        }
    }

    // ADR-0067 parts 4, 8, 10 — the commit point, in the only safe order:
    // 1. body packs complete (bytes — atomic, in the bucket);
    // 2. the durable-presence gate, so a refused POST writes no commit pack;
    // 3. the commit pack lands, at a key of this POST's own (bytes, reachable
    //    by nothing yet);
    // 4. ONE transaction: pack rows, member rows, drain-record row (pointers).
    // A crash before 4 leaves unreachable pack bytes, which is safe and
    // reclaimable; a row naming an incomplete pack is the state this ordering
    // exists to make impossible. Error records seal nothing — the session
    // stays open for the retried drain.
    let sealed = if record.error.is_none() {
        seal_fence_bodies(&state, &fence).await?
    } else {
        Vec::new()
    };

    // The durable-presence gate: a SUCCESS record commits only if the
    // published closure is durable — every member either sealed into the
    // packs THIS transaction is about to index, or already in
    // `depot_pack_members` under the committed predicate (another fence's
    // COMMITTED pack is durable whoever asks; this fence's own staged rows
    // count too, because this very transaction commits them). Without it, a
    // Depot restart between the drain's PUTs and its record POST destroys
    // the in-memory pack session, `seal_fence_bodies` answers empty, the
    // warm/ledger validation above still passes (both survive on the PVC
    // and in Postgres) — and the commit would write a success record backed
    // by zero pack rows. Error records skip this on purpose: they exist
    // precisely because the ingest may not have happened.
    if record.error.is_none() {
        let caller = fence_key(&fence);
        let (trees, blobs) = closure
            .as_ref()
            .expect("success records were validated above");
        let sealed_addresses: HashSet<&str> = sealed
            .iter()
            .flat_map(|p| p.members.iter().map(|m| m.address.as_str()))
            .collect();
        let mut lost: Vec<String> = Vec::new();
        for (kind, members) in [(PackMemberKind::Tree, trees), (PackMemberKind::Blob, blobs)] {
            let unsealed: Vec<&str> = members
                .iter()
                .map(String::as_str)
                .filter(|hex| {
                    !sealed_addresses.contains(tagged_address(HashAlgo::Sha256, hex).as_str())
                })
                .collect();
            if unsealed.is_empty() {
                continue;
            }
            let durable =
                durable_present_of(&state.db, kind, unsealed.iter().copied(), Some(&caller))
                    .await?;
            lost.extend(
                unsealed
                    .into_iter()
                    .filter(|hex| !durable.contains(*hex))
                    .map(|hex| format!("{} {hex}", kind.as_str())),
            );
        }
        if !lost.is_empty() {
            let detail = format!(
                "drain state lost — re-drive: {} member(s) of the published closure are \
                 neither in this drain's sealed packs nor already durable in the pack \
                 index: {}",
                lost.len(),
                lost.join(", ")
            );
            return Ok(drain_state_incomplete_422(&fence, detail));
        }
    }

    let commit = if record.error.is_none() {
        let effective = record.pruned_root.as_deref().unwrap_or(&record.root);
        write_commit_pack(&state, &fence, &record.root, effective, &sealed).await?
    } else {
        None
    };

    #[cfg(test)]
    run_after_drain_gate_hook(&state, &fence_key(&fence)).await;

    let stored = StoredDrainRecord {
        version: DRAIN_RECORD_VERSION,
        run: fence.run.clone(),
        step: fence.step.clone(),
        attempt: fence.attempt.clone(),
        posted_at: now_secs(),
        record,
    };
    let record_json = serde_json::to_value(&stored.record)
        .map_err(|e| WsError::Backend(format!("serialising a drain record: {e}")))?;
    let key = fence_key(&fence);
    let now = now_secs();

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| fence_rows_error("begin drain transaction", e))?;
    // Success records only: an ERROR record must neither index packs nor flip
    // the fence's staged rows committed — that staging belongs to a drain
    // that has not finished (git-bug afb13c2), and committing it would make
    // an aborted drain's bytes durable evidence.
    if stored.record.error.is_none() {
        insert_pack_rows(&mut tx, &key, &sealed, &commit).await?;

        // The in-transaction re-check (git-bug ad79c90, slice 0): the gate
        // above ran BEFORE this transaction, and a concurrent pack-reclaim
        // pass may have deleted this fence's staged rows in the window
        // between the two — the gate would have passed against rows that no
        // longer exist, and committing here would write a success record
        // backed by nothing (silent committed loss once the bytes go). So the
        // whole published closure is re-checked HERE, strictly after
        // `insert_pack_rows`' committed-flip UPDATE, on this transaction's
        // own connection, with the same committed-OR-own-fence predicate.
        // Airtight at READ COMMITTED because the flip UPDATE and the
        // reclaimer's single-transaction DELETE target the same
        // `NOT committed` rows: reclaim-first means the flip missed them and
        // this re-check sees the absence (rollback, 422 re-drive);
        // flip-first means the reclaimer blocks on the row locks, re-evaluates
        // `NOT committed`, and skips. Members this POST itself sealed were
        // inserted above on this same transaction, so they are visible.
        let (trees, blobs) = closure
            .as_ref()
            .expect("success records were validated above");

        // ONE tagged Vec for the whole closure (git-bug ec294b7, audit A4):
        // `depot_pack_members.address` is stored TAGGED (`sha256:<hex>`,
        // ADR-0067 part 12) while the closure walk yields bare hex — so both
        // the re-check below and the borrow-edge INSERT bind THIS Vec and
        // nothing else. A bare-hex bind would not error: the re-check would
        // 422 loudly, but the edge INSERT would match zero rows and record
        // zero edges SILENTLY — and the committed-expiry gate that trusts
        // these edges would then delete packs a committed record depends on.
        let closure_tagged: Vec<String> = trees
            .iter()
            .chain(blobs.iter())
            .map(|hex| tagged_address(HashAlgo::Sha256, hex))
            .collect();

        let present = recheck_closure_present(&mut tx, &closure_tagged, &key).await?;
        for (kind, members) in [(PackMemberKind::Tree, trees), (PackMemberKind::Blob, blobs)] {
            if let Some(hex) = members.iter().find(|hex| !present.contains(*hex)) {
                tx.rollback()
                    .await
                    .map_err(|e| fence_rows_error("roll back drain transaction", e))?;
                discard_commit_pack(&state, &commit).await;
                let detail = format!(
                    "drain state lost — re-drive: {} {hex} of the published closure \
                     left the pack index between validation and commit (reclaimed \
                     staging); nothing was persisted",
                    kind.as_str()
                );
                return Ok(drain_state_incomplete_422(&fence, detail));
            }
        }

        // The borrow edges (git-bug ec294b7): every foreign COMMITTED pack
        // this record's closure reaches into becomes a (borrower, owner)
        // fence-grain row, in THIS transaction — the edge commits atomically
        // with the record it protects, or not at all. Keyed on the FULL
        // closure, not on what was actually deduped: recording every holder
        // fence is the conservative direction, and it costs one indexed
        // INSERT..SELECT at record time (nothing on the PUT / `/have` hot
        // legs). Success records only — an error record commits no evidence
        // and pins nothing.
        record_borrow_edges(&mut tx, &key, &stored.run, &closure_tagged, now).await?;
    }
    // Write-once, atomically (git-bug 10502a1): the upsert overwrites only an
    // ERROR record. A POST that passed the 409 read above before another
    // POST's success record committed affects no row here, and is rolled
    // back and answered 409 like the read would have: an error record must
    // not replace a success record (the control plane would re-drive a
    // finished drain, and seal-time staging would again stage rows no record
    // will commit), and a second success record must not replace the first.
    // The rollback also undoes this transaction's commit flip and borrow
    // edges; the flip changed nothing that matters, because every row staged
    // before the first record's flip was flipped by it, and every later
    // staging is refused.
    let persisted = sqlx::query(
        "INSERT INTO depot_drain_records \
             (fence_key, run, step, attempt, version, posted_at, record) \
         VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (fence_key) DO UPDATE SET \
             run = EXCLUDED.run, step = EXCLUDED.step, attempt = EXCLUDED.attempt, \
             version = EXCLUDED.version, posted_at = EXCLUDED.posted_at, \
             record = EXCLUDED.record \
         WHERE depot_drain_records.record->>'error' IS NOT NULL",
    )
    .bind(&key)
    .bind(&stored.run)
    .bind(&stored.step)
    .bind(&stored.attempt)
    .bind(i32::try_from(stored.version).expect("DRAIN_RECORD_VERSION fits i32"))
    .bind(stored.posted_at)
    .bind(&record_json)
    .execute(&mut *tx)
    .await
    .map_err(|e| fence_rows_error("persist drain record", e))?
    .rows_affected();
    if persisted == 0 {
        // The answer is known; a dropped transaction rolls back anyway.
        let _ = tx.rollback().await;
        discard_commit_pack(&state, &commit).await;
        return Ok(success_record_exists_409(&fence));
    }
    tx.commit()
        .await
        .map_err(|e| fence_rows_error("commit drain transaction", e))?;

    // The session's job is done only now that the rows exist. Dropped on
    // success alone: a failed transaction keeps the session (and its sealed
    // packs) for the retried POST to commit.
    if stored.record.error.is_none() {
        state
            .packs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
    }

    tracing::info!(
        run = %fence.run,
        step = %fence.step,
        attempt = %fence.attempt,
        success = stored.record.error.is_none(),
        root = %stored.record.root,
        "drain record deposited (git-bug 212bb13)"
    );
    Ok(StatusCode::OK.into_response())
}

/// The `409` for a POST to a fence that already has a success record. The
/// client reads it as "already posted", which is true: the fence's drain is
/// recorded.
fn success_record_exists_409(fence: &Fence) -> Response {
    tracing::warn!(
        run = %fence.run,
        step = %fence.step,
        attempt = %fence.attempt,
        "workspace service: 409 — a success drain record already exists for this fence"
    );
    (
        StatusCode::CONFLICT,
        "a success drain record already exists for this fence",
    )
        .into_response()
}

/// `GET /v1/drains/{fence_key}` — the control plane reads a fence's drain
/// record for its record-first classification. The address is the [`fence_key`]
/// — the exact key the POST stored the record under, computed by the caller
/// via `scarab_workspace_client::drain_fence_key` — never `{run}/{step}/{attempt}`
/// path segments: a step id may contain `/` (invoke-namespaced steps), so a
/// segment-per-field route 404s forever on precisely those fences, and the
/// classifier's "no record" verdict must mean *no drain happened*, not *the
/// route could not spell the question*. Browse only: the record carries
/// another fence's addresses, and a Step has no business reading it. `404`
/// when absent, which is a verdict the caller acts on (no record + exit hint
/// decides transient-vs-fatal), so absence must be exact, never a guess over
/// a parse failure.
pub(super) async fn get_drain(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    Path(fence_key): Path<String>,
) -> Result<Response, WsError> {
    require_browse(
        &claims,
        "drain records are read by the control plane (browse scope)",
    )?;
    // A fence key is a SHA-256 in lowercase hex — the same shape as a content
    // hash, and the same guard keeps it a single safe path component.
    valid_hash(&fence_key)?;
    match read_drain_record_by_key(&state, &fence_key).await? {
        Some(stored) => Ok(Json(stored.record).into_response()),
        None => Err(WsError::NotFound),
    }
}
