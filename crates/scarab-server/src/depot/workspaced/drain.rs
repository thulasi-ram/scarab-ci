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
use scarab_storage_s3::pack::{FinishedPack, PackMemberKind};

use crate::depot::workspaced::auth::{
    fence_claim, read_ledger, require_browse, valid_address, valid_hash, Authenticated,
};
use crate::depot::workspaced::fence_key;
use crate::depot::workspaced::fence_rows_error;
use crate::depot::workspaced::have::{claim_closure, durable_present_of, Claim, DurableFor};
use crate::depot::workspaced::pack::{
    discard_commit_pack, insert_pack_rows, seal_fence_bodies, tree_bytes_via_pack_then_loose,
    write_commit_pack,
};
use crate::depot::workspaced::{
    now_secs, WorkspaceState, WsError, DRAIN_RECORD_VERSION, DRAIN_STATE_INCOMPLETE_CODE,
    HAVE_MAX_HASHES,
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

/// How many tree reads [`validate_drain_closure`] keeps in flight at once
/// (ticket `1d4b3ce`). 16 matches the drain client's own upload
/// `CONCURRENCY`: validating a snapshot never works the Depot harder than
/// uploading it did.
const VALIDATE_CLOSURE_CONCURRENCY: usize = 16;

/// How many missing members the durable-presence gate's `422` names. The body
/// goes to the drain's log and to the Attempt's failure.
const LOST_MEMBERS_NAMED: usize = 20;

/// Walk a success record's closure, every tree of which must be in **the
/// fence's ledger**. A tree is read from warm OR the pack index: since git-bug
/// afb13c2 a scattered drain's trees legitimately sit in ANOTHER replica's
/// warm and in the shared index via its staged packs, so a warm miss here
/// falls through to [`tree_bytes_via_pack_then_loose`] — a ranged read any
/// replica can serve. Bounded like [`reachable_set_of`]: BFS with a visited
/// set, hashes only in memory.
///
/// **The blobs are collected, not judged.** The durable-presence gate in
/// [`post_drain`] asks about the same set, and it is the only check that
/// scopes the answer to the fence's Org. This walk used to accept a blob that
/// this replica's warm tier held and to refuse any other with words of its
/// own, so a fence could tell whether another Org's blob was here (git-bug
/// 0543d7c).
///
/// This sits on the drain's critical path and used to be strictly serial
/// (ticket `1d4b3ce`): the BFS proceeds level by level, each level's reads
/// [`VALIDATE_CLOSURE_CONCURRENCY`]-bounded and consumed in level order, so
/// the ledger refusal and the first-missing-tree refusal stay deterministic
/// per level.
pub(super) async fn validate_drain_closure(
    state: &WorkspaceState,
    ledger: &HashSet<String>,
    effective_root: &str,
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

/// What one drain-record transaction writes ([`commit_drain`]).
struct DrainCommit<'a> {
    /// The fence's key.
    key: &'a str,
    stored: &'a StoredDrainRecord,
    record_json: &'a serde_json::Value,
    /// The body packs this POST sealed.
    sealed: &'a [FinishedPack],
    commit: &'a Option<(String, u64)>,
    /// The published closure, `(trees, blobs)`; `None` for an error record.
    closure: Option<&'a (HashSet<String>, HashSet<String>)>,
}

/// How [`commit_drain`] ended. Only [`Self::Recorded`] wrote anything.
enum Committed {
    Recorded,
    /// This member of the closure (`blob <hex>`, `tree <hex>`) is in no pack
    /// the record may stand on.
    Lost(String),
    /// The fence has a success record already.
    RecordStands,
}

/// The drain's one transaction: pack rows, the claim, the record. An error
/// leaves nothing behind.
async fn commit_drain(
    state: &WorkspaceState,
    DrainCommit {
        key,
        stored,
        record_json,
        sealed,
        commit,
        closure,
    }: &DrainCommit<'_>,
) -> Result<Committed, WsError> {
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
        insert_pack_rows(&mut tx, key, &stored.run, sealed, commit).await?;

        // The claim (git-bugs ad79c90, ec294b7): the gate above ran BEFORE
        // this transaction, and a pack-reclaim or an expiry pass may have
        // deleted rows it counted since. Committing here would then write a
        // success record backed by nothing. So the whole published closure is
        // asked for again HERE, strictly after `insert_pack_rows`'
        // committed-flip UPDATE and on this transaction's own connection, and
        // each member the fence does not hold itself gets a borrow edge that
        // commits with the record or not at all.
        // Airtight at READ COMMITTED against the reclaimer because the flip
        // UPDATE and the reclaimer's single-transaction DELETE target the same
        // `NOT committed` rows: reclaim-first means the flip missed them and
        // the claim sees the absence (rollback, 422 re-drive); flip-first
        // means the reclaimer blocks on the row locks, re-evaluates
        // `NOT committed`, and skips. Against expiry, see [`claim_closure`].
        // Success records only: an error record commits no evidence and pins
        // nothing.
        let (trees, blobs) = closure.expect("success records were validated above");
        match claim_closure(&mut tx, key, &stored.run, trees, blobs, now_secs()).await? {
            Claim::Stands { own, owners } => tracing::debug!(
                run = %stored.run,
                step = %stored.step,
                attempt = %stored.attempt,
                members = trees.len() + blobs.len(),
                own,
                owners,
                "drain: claimed the packs the closure stands on"
            ),
            Claim::Lost(member) => {
                tx.rollback()
                    .await
                    .map_err(|e| fence_rows_error("roll back drain transaction", e))?;
                return Ok(Committed::Lost(member));
            }
        }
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
    .bind(key)
    .bind(&stored.run)
    .bind(&stored.step)
    .bind(&stored.attempt)
    .bind(i32::try_from(stored.version).expect("DRAIN_RECORD_VERSION fits i32"))
    .bind(stored.posted_at)
    .bind(record_json)
    .execute(&mut *tx)
    .await
    .map_err(|e| fence_rows_error("persist drain record", e))?
    .rows_affected();
    if persisted == 0 {
        // The answer is known; a dropped transaction rolls back anyway.
        let _ = tx.rollback().await;
        return Ok(Committed::RecordStands);
    }
    tx.commit()
        .await
        .map_err(|e| fence_rows_error("commit drain transaction", e))?;
    Ok(Committed::Recorded)
}

/// `POST /v1/drains` — an in-Pod drain deposits its record, and the answer is
/// the deposit having *happened*: persisted on disk, keyed by the **token's**
/// fence, before the 200.
///
/// Validation before persistence, in the pinned order (git-bug `212bb13`):
/// the named roots must be in this fence's write ledger; the effective root's
/// whole closure must walk: every tree in this fence's ledger, read from warm
/// or from a pack; and — success records only — the same closure must be
/// DURABLE (sealed into this POST's own packs or already in the pack index)
/// before anything commits, because warm and the ledger both survive the Depot
/// restart that destroys the in-memory pack session. That last refusal's `422`
/// names up to 20 missing addresses and how many there are. Only then is the
/// record written. An **error** record skips the closure validation entirely — it exists precisely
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
        match validate_drain_closure(&state, &ledger, effective).await? {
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
    // `depot_pack_members` in a pack this fence may stand on
    // ([`durable_present_of`]: a COMMITTED pack, for a blob only one of the
    // Run's Org; this fence's own staged rows count too, because this very
    // transaction commits them). Without it, a
    // Depot restart between the drain's PUTs and its record POST destroys
    // the in-memory pack session, `seal_fence_bodies` answers empty, the
    // validation above still passes (the trees survive on the PVC, the
    // ledger in Postgres) — and the commit would write a success record backed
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
            // The walk above found every tree in the fence's ledger. A blob
            // it only named.
            let asker = match kind {
                PackMemberKind::Tree => DurableFor::Ledgered { key: &caller },
                PackMemberKind::Blob => DurableFor::Publishing {
                    key: &caller,
                    run: &fence.run,
                },
            };
            for chunk in unsealed.chunks(HAVE_MAX_HASHES) {
                let durable =
                    durable_present_of(&state.db, kind, chunk.iter().copied(), asker).await?;
                lost.extend(
                    chunk
                        .iter()
                        .filter(|hex| !durable.contains(**hex))
                        .map(|hex| format!("{} {hex}", kind.as_str())),
                );
            }
        }
        if !lost.is_empty() {
            lost.sort_unstable();
            let named = &lost[..lost.len().min(LOST_MEMBERS_NAMED)];
            let mut detail = format!(
                "drain state lost — re-drive: {} member(s) of the published closure are \
                 neither in this drain's sealed packs nor already durable in the pack \
                 index: {}",
                lost.len(),
                named.join(", ")
            );
            if lost.len() > named.len() {
                detail.push_str(&format!(", and {} more", lost.len() - named.len()));
            }
            return Ok(drain_state_incomplete_422(&fence, detail));
        }
    }

    let commit = if record.error.is_none() {
        let effective = record.pruned_root.as_deref().unwrap_or(&record.root);
        Some(write_commit_pack(&state, &fence, &record.root, effective, &sealed).await?)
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

    let to_commit = DrainCommit {
        key: &key,
        stored: &stored,
        record_json: &record_json,
        sealed: &sealed,
        commit: &commit,
        closure: closure.as_ref(),
    };
    // Once more after a deadlock: expiry locks all the packs of the fence it
    // deletes, this transaction locks the packs it claims one member at a
    // time, and with two packs the two can wait for each other. Expiry holds
    // its locks when Postgres ends this one, so the second try waits for it.
    let committed = match commit_drain(&state, &to_commit).await {
        Err(WsError::Deadlock(detail)) => {
            tracing::warn!(
                run = %fence.run,
                step = %fence.step,
                attempt = %fence.attempt,
                detail,
                "drain: a deadlock ended the record transaction; trying once more"
            );
            commit_drain(&state, &to_commit).await?
        }
        answer => answer?,
    };
    match committed {
        Committed::Recorded => {}
        Committed::Lost(member) => {
            discard_commit_pack(&state, &commit).await;
            let detail = format!(
                "drain state lost — re-drive: {member} of the published closure left \
                 the pack index between validation and commit; nothing was persisted"
            );
            return Ok(drain_state_incomplete_422(&fence, detail));
        }
        Committed::RecordStands => {
            discard_commit_pack(&state, &commit).await;
            return Ok(success_record_exists_409(&fence));
        }
    }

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
