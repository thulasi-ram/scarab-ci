//! The pack: the one-pass durable write (ADR-0067 parts 4-10). A fence's
//! writes are appended to its open pack, sealed to the cold store and
//! recorded in Postgres; reads find a member through its pack row.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::HeaderMap;
use serde::Serialize;

use scarab_executor_k8s::workspace_token::Fence;
use scarab_storage::{
    tagged_address, BlobHash, Cas, HashAlgo, ObjectStore, StorageError, TreeEntry, TreeHash,
};
use scarab_storage_s3::pack::{FinishedPack, PackMember, PackMemberKind, PackWriter};
use scarab_storage_s3::S3Storage;

use crate::depot::workspaced::{fence_key, hash_hex, is_deadlock};
use crate::depot::workspaced::{
    now_ms, WorkspaceState, WsError, DURABILITY_HEADER, PACK_COPY_BAD, PACK_SIZE_CAP_BYTES,
};
use crate::depot::workspaced::{touch_warm_read, warm_tree_path};

// ---------------------------------------------------------------------------
// The pack: the one-pass durable write (ADR-0067 parts 4–10)
// ---------------------------------------------------------------------------

/// A PUT's declared durability (ADR-0067 part 6), off [`DURABILITY_HEADER`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Durability {
    /// Streamed into the posting fence's pack as it arrives — durable at the
    /// drain, no second pass.
    Durable,
    /// Warm only: the build-scratch remainder, unpromised and evictable, kept
    /// for the post-hoc "what did this build actually produce" view.
    CacheOnly,
}

/// Resolve a PUT's effective durability from its label and its token's fence.
///
/// The matrix (ADR-0067 part 6 + OQ1 compat):
/// - fenced, absent → **durable** (an old `scarab-wsfetch` sends no label;
///   demoting it would silently unback its whole drain);
/// - fenced, labelled → as labelled;
/// - fenceless, absent → **cache-only** (an old control-plane binary's warm
///   leg; nothing fenceless can ever become durable here — there is no pack);
/// - fenceless, `durable` → **400**: refused at the door rather than accepted
///   warm-only under a promise nothing keeps — a durable PUT is kept by the
///   posting fence's pack, and a fenceless PUT has none;
/// - unknown value → 400, fail-closed — a typo'd label must not silently pick
///   either promise.
pub(super) fn durability_of(
    headers: &HeaderMap,
    fence: Option<&Fence>,
) -> Result<Durability, WsError> {
    match headers.get(DURABILITY_HEADER) {
        None => Ok(if fence.is_some() {
            Durability::Durable
        } else {
            Durability::CacheOnly
        }),
        Some(v) => match v.to_str() {
            Ok("durable") if fence.is_none() => Err(WsError::BadRequest(
                "a durable-labelled PUT requires a fence claim: durability is kept by the \
                 posting fence's pack (ADR-0067 part 4) and a fenceless PUT has no pack — \
                 label it cache-only, or send it under a fenced token"
                    .to_string(),
            )),
            Ok("durable") => Ok(Durability::Durable),
            Ok("cache-only") => Ok(Durability::CacheOnly),
            _ => Err(WsError::BadRequest(format!(
                "unknown {DURABILITY_HEADER} value — expected `durable` or `cache-only`"
            ))),
        },
    }
}

/// One fence's drain-in-progress: its open pack, the packs already sealed,
/// and the addresses packed so far (a client retry re-PUTs idempotently and
/// must not file the same bytes twice).
///
/// Lives from the fence's first durable PUT until its drain record commits
/// (`post_drain` removes the session only after the index transaction). A
/// 422'd or error-record drain leaves the session in place on purpose: the
/// retried drain appends what is still missing and seals then.
pub(super) struct PackSession {
    fence_key: String,
    /// The control plane's Postgres — where a sealed pack's rows are staged
    /// the moment its multipart upload completes (git-bug afb13c2): rows with
    /// `committed = FALSE`, per-pack bytes-before-pointers, so another
    /// replica's drain POST can see this replica's sealed bytes mid-drain.
    db: sqlx::PgPool,
    /// The cold store the packs land in: where [`Self::append`] opens them,
    /// and where a sealed pack whose rows may not be staged (its fence
    /// already has a success record; see [`Self::seal_open`]) is deleted
    /// again at once.
    cold: Arc<S3Storage>,
    /// Unique per in-memory session (R2). The sequence alone restarts at 1
    /// with every session, so two sessions for one fence — concurrent
    /// duplicate POSTs on two replicas, or a restart-recreated session — would
    /// complete multipart uploads at the SAME key: the last completer
    /// overwrites the pack while the other's `(offset, len)` member rows
    /// survive and range into the wrong bytes. A session-unique component
    /// makes every body-pack key write-once. The commit pack's key is unique
    /// too, per POST (see [`write_commit_pack`]).
    session: String,
    next_seq: u32,
    pub(super) open: Option<PackWriter>,
    pub(super) sealed: Vec<FinishedPack>,
    packed: HashSet<String>,
    /// The packs of the Run's finished drains, read at the first tree
    /// ([`run_packs`]).
    run_packs: Option<Arc<[String]>>,
    /// Unix milliseconds of the last append — what the abandoned-session
    /// sweep compares against [`FENCE_RESIDUE_TTL_SECS`] (a session that old
    /// belongs to a fence no live token can extend) and what the linger
    /// ticker compares against [`PACK_IDLE_LINGER`]. Milliseconds because the
    /// linger is seconds-scale and injectable smaller in tests.
    pub(super) last_touched_ms: i64,
    /// Tombstone (git-bug 022aec8): set — under this session's own lock — by
    /// the abandoned-session sweep before it removes the map entry, so a
    /// racer that cloned the `Arc` earlier and appends AFTER the abort gets a
    /// loud error instead of filing bytes into a ghost session no drain will
    /// ever seal.
    pub(super) aborted: bool,
}

impl PackSession {
    /// The bare hex of every object this session has packed: the drain in
    /// progress needs them until its record commits, so the warm sweep
    /// spares them (git-bug 6daae1d).
    pub(super) fn held_objects(&self) -> impl Iterator<Item = &str> {
        self.packed
            .iter()
            .filter_map(|tagged| scarab_storage::parse_address(tagged).ok())
            .map(|(_, hex)| hex)
    }

    /// Abort the pack being written, if one is open: its multipart upload
    /// is dropped and nothing of it is staged.
    pub(super) async fn abort_open_pack(&mut self) {
        if let Some(writer) = self.open.take() {
            writer.abort().await;
        }
    }

    fn new(fence_key: String, db: sqlx::PgPool, cold: Arc<S3Storage>) -> Self {
        Self {
            fence_key,
            db,
            cold,
            session: uuid::Uuid::new_v4().simple().to_string(),
            next_seq: 1,
            open: None,
            sealed: Vec::new(),
            packed: HashSet::new(),
            run_packs: None,
            last_touched_ms: now_ms(),
            aborted: false,
        }
    }

    /// The packs of `run`, the fence's: see [`run_packs`].
    async fn packs_of(&mut self, run: &str) -> Result<Arc<[String]>, sqlx::Error> {
        self.last_touched_ms = now_ms();
        if let Some(packs) = &self.run_packs {
            return Ok(packs.clone());
        }
        let packs: Vec<String> = sqlx::query_scalar(
            "SELECT p.pack_key FROM depot_drain_records d \
             JOIN depot_packs p ON p.fence_key = d.fence_key \
             WHERE d.run = $1 AND p.committed AND p.kind = 'body'",
        )
        .bind(run)
        .fetch_all(&self.db)
        .await?;
        let packs: Arc<[String]> = packs.into();
        self.run_packs = Some(packs.clone());
        Ok(packs)
    }

    /// `packs/<fence_key>/<session>-<seq>.pack` — drain-aligned keys
    /// (ADR-0067 part 7): a pack never shares a fence, so retention that
    /// expires the fence expires whole packs. The session component keeps
    /// two sessions of one fence from ever completing at the same key (R2 —
    /// see [`PackSession::session`]).
    fn next_key(&mut self) -> String {
        let key = format!(
            "packs/{}/{}-{:06}.pack",
            self.fence_key, self.session, self.next_seq
        );
        self.next_seq += 1;
        key
    }

    /// Append one verified member, rolling at [`PACK_SIZE_CAP_BYTES`]. An
    /// oversized member gets its own single-member pack, sealed immediately —
    /// no loose-durable side channel, so the footers stay the whole story.
    ///
    /// On any storage failure the open writer is discarded whole and its
    /// members are forgotten from `packed`, so the client's retried PUTs
    /// re-append them into a fresh pack rather than being deduped into loss.
    /// The same happens when this future is dropped mid-append (hyper drops
    /// a handler whose connection closed): the writer is out of `open` while
    /// it awaits and comes back only when its append returned `Ok`.
    async fn append(
        &mut self,
        kind: PackMemberKind,
        tagged: String,
        data: &[u8],
    ) -> Result<(), StorageError> {
        if self.aborted {
            return Err(StorageError::Backend(format!(
                "pack session for fence {} was aborted by the residue sweep — the fence \
                 outlived every token that could seal it, so this write can never become \
                 durable (git-bug 022aec8)",
                self.fence_key
            )));
        }
        self.last_touched_ms = now_ms();
        if self.packed.contains(&tagged) {
            return Ok(());
        }
        let len = data.len() as u64;
        let oversized = len > PACK_SIZE_CAP_BYTES;
        if oversized
            || self
                .open
                .as_ref()
                .is_some_and(|w| w.body_bytes() + len > PACK_SIZE_CAP_BYTES)
        {
            self.seal_open().await?;
        }
        if self.open.is_none() {
            let key = self.next_key();
            self.open = Some(self.cold.open_pack(&key).await?);
        }
        let writer = self.open.take().expect("opened above");
        let mut in_flight = InFlightWriter::holding(&mut self.packed, writer);
        in_flight.append(kind, tagged.clone(), data).await?;
        self.open = in_flight.keep();
        self.packed.insert(tagged);
        if oversized {
            self.seal_open().await?;
        }
        Ok(())
    }

    /// Complete the open pack's multipart upload — the atomic publish. On
    /// failure the writer's members leave `packed` (see [`Self::append`]).
    ///
    /// A sealed pack's index rows are STAGED right here (git-bug afb13c2):
    /// one small transaction, `committed = FALSE`, strictly after the
    /// multipart completes — per-pack bytes-before-pointers. Staged rows are
    /// what lets a drain whose PUTs scattered across replicas find every
    /// sealed byte at POST time; the record transaction flips them committed.
    /// A staging failure does NOT fail the seal: the pack stays in `sealed`
    /// (the fence's own POST re-inserts it, `ON CONFLICT DO NOTHING`), and
    /// its members leave `packed` so a retried PUT re-packs them — the path
    /// a cross-replica POST needs when this replica's rows never landed.
    ///
    /// A pack sealed after its fence's SUCCESS record committed (git-bug
    /// 10502a1) is not staged at all: a success record is write-once, so no
    /// record transaction will ever flip such rows, and staged they would sit
    /// `committed = FALSE` under a success record for good — a state the
    /// pack reclaimer leaves alone on purpose. The pack is left out of
    /// `sealed` (no commit pack may name it and no record transaction may
    /// insert its rows), its members leave `packed`, and its object is
    /// deleted at once: it never had a row, so no read can resolve into it.
    /// The usual source is a re-driven drain whose first run already posted
    /// its record: its re-PUT trees fill a new session, and the linger ticker
    /// seals that session after the POST answered 409.
    pub(super) async fn seal_open(&mut self) -> Result<(), StorageError> {
        if self.aborted {
            return Err(StorageError::Backend(format!(
                "pack session for fence {} was aborted by the residue sweep — nothing may \
                 seal it (git-bug 022aec8)",
                self.fence_key
            )));
        }
        let Some(writer) = self.open.take() else {
            return Ok(());
        };
        // Armed until the pack is in `sealed` with its rows staged: a seal
        // that fails, or whose future is dropped before then, forgets the
        // members so retried PUTs re-pack them. Until the upload completes
        // the guard holds the writer, so it aborts the upload too.
        let mut in_flight = InFlightWriter::holding(&mut self.packed, writer);
        let finished = in_flight.finish().await?;
        // Completed: nothing is left to abort, only the members to forget.
        drop(in_flight.keep());
        let in_flight = InFlightWriter::forgetting(
            &mut self.packed,
            finished.members.iter().map(|m| m.address.clone()).collect(),
        );
        match stage_pack_rows(&self.db, &self.fence_key, &finished).await {
            Ok(Staging::Staged) => {
                in_flight.keep();
            }
            Ok(Staging::FenceRecorded) => {
                drop(in_flight);
                let deleted = self.cold.delete(&finished.key).await;
                tracing::info!(
                    fence_key = %self.fence_key,
                    pack_key = %finished.key,
                    deleted = deleted.is_ok(),
                    delete_error = ?deleted.err(),
                    "a pack sealed after its fence's success record was not staged \
                     (git-bug 10502a1): no record can commit it; its object was \
                     deleted, or stays rowless until the fence expires"
                );
                return Ok(());
            }
            Err(e) => {
                tracing::warn!(
                    fence_key = %self.fence_key,
                    pack_key = %finished.key,
                    error = %e,
                    "staging a sealed pack's index rows failed — the pack is durable \
                     in the bucket and stays in this session (its own POST will \
                     re-insert the rows); its members will re-pack if re-PUT"
                );
                drop(in_flight);
            }
        }
        self.sealed.push(finished);
        Ok(())
    }
}

/// A pack writer, or the members of one, while the session awaits on it.
///
/// Until [`Self::keep`] runs, dropping this forgets the members from the
/// session's `packed` set and aborts the writer's upload. That covers an
/// `Err` and a future dropped mid-await alike: hyper drops a handler when
/// its connection closes, and a writer whose part upload was cut off has
/// lost bytes; filing more members into it would seal a pack whose offsets
/// are wrong. Forgetting the members makes the client's retried PUTs re-pack
/// them into a fresh writer instead of being deduped into loss.
struct InFlightWriter<'a> {
    packed: &'a mut HashSet<String>,
    /// The writer of an append or a finish in progress.
    writer: Option<PackWriter>,
    /// The members of a pack whose upload completed and whose rows are
    /// being staged.
    members: Vec<String>,
}

impl<'a> InFlightWriter<'a> {
    fn holding(packed: &'a mut HashSet<String>, writer: PackWriter) -> Self {
        Self {
            packed,
            writer: Some(writer),
            members: Vec::new(),
        }
    }

    fn forgetting(packed: &'a mut HashSet<String>, members: Vec<String>) -> Self {
        Self {
            packed,
            writer: None,
            members,
        }
    }

    /// [`PackWriter::append`] on the held writer.
    async fn append(
        &mut self,
        kind: PackMemberKind,
        address: String,
        data: &[u8],
    ) -> Result<(), StorageError> {
        self.held().append(kind, address, data).await
    }

    /// [`PackWriter::finish`] on the held writer.
    async fn finish(&mut self) -> Result<FinishedPack, StorageError> {
        self.held().finish().await
    }

    fn held(&mut self) -> &mut PackWriter {
        self.writer
            .as_mut()
            .expect("a holding guard holds its writer")
    }

    /// The await returned `Ok`: disarm, and hand back the writer, if any.
    fn keep(mut self) -> Option<PackWriter> {
        self.members.clear();
        self.writer.take()
    }
}

impl Drop for InFlightWriter<'_> {
    fn drop(&mut self) {
        for address in self.members.drain(..) {
            self.packed.remove(&address);
        }
        let Some(writer) = self.writer.take() else {
            return;
        };
        for member in writer.members() {
            self.packed.remove(&member.address);
        }
        // Spawned, not dropped (git-bug ad79c90): a dropped writer never
        // sends the AbortMultipartUpload, and on real S3 the staged parts
        // bill until a bucket lifecycle rule collects them. Spawned, not
        // awaited: this runs in a destructor holding the session lock, and
        // abort is best-effort reclamation either way — an incomplete upload
        // publishes nothing. Deliberately NOTHING more aggressive than the
        // error paths and shutdown: an in-process abort sweep could kill a
        // live scattered drain's tail; crashes and leaks stay the deployment
        // lifecycle rule's job (see the chart's `scarab.s3` comment). No
        // runtime (shutdown) means no abort; the lifecycle rule covers it.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(writer.abort());
        }
    }
}

/// This fence's pack session, created on first use. The map guard is sync and
/// dropped before anything awaits.
pub(super) fn pack_session(
    state: &WorkspaceState,
    fence_key: &str,
) -> Arc<tokio::sync::Mutex<PackSession>> {
    let mut map = state.packs.lock().unwrap_or_else(PoisonError::into_inner);
    map.entry(fence_key.to_string())
        .or_insert_with(|| {
            Arc::new(tokio::sync::Mutex::new(PackSession::new(
                fence_key.to_string(),
                state.db.clone(),
                state.cold.clone(),
            )))
        })
        .clone()
}

/// The body packs that finished drains of the fence's Run have committed, for
/// [`is_in_packs`](super::have::is_in_packs). Read once a session: a Run of
/// many Steps has many, and a drain PUTs thousands of trees.
///
/// An old answer does no harm. The trees of a pack that went since are no
/// longer found in it, and those of a Step that finished since are stored
/// once more.
pub(super) async fn run_packs(
    state: &WorkspaceState,
    fence: &Fence,
) -> Result<Arc<[String]>, WsError> {
    let session = pack_session(state, &fence_key(fence));
    let mut session = session.lock().await;
    session
        .packs_of(&fence.run)
        .await
        .map_err(|e| pack_rows_error("list the packs of the Run", e))
}

/// Stream one verified durable member into the posting fence's pack (ADR-0067
/// part 5: the Depot streams; the pod never holds a storage credential). A
/// failure fails the PUT — the client's re-PUT is idempotent, and a durable
/// PUT the pack silently missed would be a `/have`-shaped lie later.
pub(super) async fn pack_append(
    state: &WorkspaceState,
    fence: &Fence,
    kind: PackMemberKind,
    hex: &str,
    data: &[u8],
) -> Result<(), WsError> {
    let key = fence_key(fence);
    let session = pack_session(state, &key);
    let mut session = session.lock().await;
    session
        .append(kind, tagged_address(HashAlgo::Sha256, hex), data)
        .await
        .map_err(|e| {
            WsError::Backend(format!(
                "streaming {kind} {hex} into pack for fence {key} failed: {e}",
                kind = kind.as_str()
            ))
        })
}

/// The commit pack's body (ADR-0067 part 8): the fence, the published root,
/// the sibling list, and every sibling's index — written LAST, as one atomic
/// PUT at `packs/<fence_key>/commit-<uuid>.pack`. It is both the receipt and
/// the ledger's durable half ("what did this fence write durable" = the
/// indexes in here). The fence's `kind = 'commit'` row names the one that
/// counts; an object without a row belongs to a POST that recorded nothing.
#[derive(Serialize)]
struct CommitPackDoc<'a> {
    version: u32,
    run: &'a str,
    step: &'a str,
    attempt: &'a str,
    fence_key: &'a str,
    /// Tagged (ADR-0067 part 12), like every address in a footer or index row.
    root: String,
    /// The effective published root: `pruned_root` when the drain pruned.
    published_root: String,
    packs: Vec<CommitPackEntry>,
}

#[derive(Serialize)]
struct CommitPackEntry {
    key: String,
    bytes: u64,
    members: Vec<PackMember>,
}

/// Seal the pack this replica's session has open for `fence`, and return every
/// body pack the session sealed: the first half of a drain's bytes, before the
/// durable-presence gate and [`write_commit_pack`].
///
/// Empty when this replica has no session for the fence, which does not mean
/// nothing is durable: another replica (or this one before a restart) may have
/// staged rows already.
///
/// On failure the session survives with what it managed to seal, minus the
/// members of any pack that failed mid-flight (see [`PackSession::seal_open`])
/// — the re-driven drain re-PUTs those and this seals again, idempotently.
pub(super) async fn seal_fence_bodies(
    state: &WorkspaceState,
    fence: &Fence,
) -> Result<Vec<FinishedPack>, WsError> {
    let key = fence_key(fence);
    let session = {
        let map = state.packs.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(&key).cloned()
    };
    let Some(session) = session else {
        return Ok(Vec::new());
    };
    let mut session = session.lock().await;
    session.seal_open().await.map_err(|e| {
        WsError::Backend(format!("sealing the open pack for fence {key} failed: {e}"))
    })?;
    Ok(session.sealed.clone())
}

/// Write one POST's commit pack: one atomic PUT, after every body pack is
/// complete and before the index transaction that names it (ADR-0067 parts 4
/// and 8). Returns its `(key, bytes)` for that transaction. A drain that
/// stored nothing, because its Run had all of it (git-bug 0bd6b39), has a
/// receipt that lists no pack: every success record has one.
///
/// **The key is new for each POST** (git-bug 79c7855). Two POSTs of one fence
/// can run at once, and only the record transaction decides which one counts,
/// after both have written. At a shared key the loser, or a late write,
/// replaced the winner's receipt. Here each writes its own object, the
/// winner's row names the winner's, and a loser that knows it lost deletes its
/// own ([`discard_commit_pack`]). The unique part is random, not a hash of the
/// document: two POSTs with equal documents would share the object, and the
/// loser's delete would take the winner's.
///
/// The sibling list is built from **the fence's staged index rows ∪ this
/// session's seals** (git-bug afb13c2) — the union across replicas: a
/// scattered drain seals packs on several replicas, each staging its rows at
/// seal time, and the one replica that receives the POST must write a receipt
/// naming all of them. Rows, deliberately NOT a bucket prefix list: the prefix
/// also holds sealed-but-abandoned orphans whose members were re-PUT into
/// later packs, and the receipt must not claim those (bucket listing stays
/// additive part-11 rebuild material only).
///
/// `root`/`published_root` are the receipt's coordinates: the drain's record
/// roots.
pub(super) async fn write_commit_pack(
    state: &WorkspaceState,
    fence: &Fence,
    root: &str,
    published_root: &str,
    sealed: &[FinishedPack],
) -> Result<(String, u64), WsError> {
    let key = fence_key(fence);
    // The union, keyed by pack key: staged rows first, then this session's
    // seals — the backstop for a seal whose row staging failed.
    let mut packs: BTreeMap<String, CommitPackEntry> = staged_body_packs(&state.db, &key).await?;
    for p in sealed {
        packs
            .entry(p.key.clone())
            .or_insert_with(|| CommitPackEntry {
                key: p.key.clone(),
                bytes: p.bytes,
                members: p.members.clone(),
            });
    }

    let doc = CommitPackDoc {
        version: PACK_RECORD_VERSION,
        run: &fence.run,
        step: &fence.step,
        attempt: &fence.attempt,
        fence_key: &key,
        root: tagged_address(HashAlgo::Sha256, root),
        published_root: tagged_address(HashAlgo::Sha256, published_root),
        packs: packs.into_values().collect(),
    };
    let bytes = serde_json::to_vec(&doc)
        .map_err(|e| WsError::Backend(format!("serialising the commit pack: {e}")))?;
    let commit_key = format!("packs/{key}/commit-{}.pack", uuid::Uuid::new_v4().simple());
    let commit_bytes = bytes.len() as u64;
    state.cold.put(&commit_key, bytes).await.map_err(|e| {
        WsError::Backend(format!("writing the commit pack {commit_key} failed: {e}"))
    })?;
    Ok((commit_key, commit_bytes))
}

/// Delete the commit pack of a POST whose transaction was rolled back, so no
/// row names it. Best effort: one that stays is removed by the orphan scan
/// once the fence is quiet, or expired if it has a success record. Call it
/// only after the rollback: the fence's commit lock must not be held across
/// object store I/O. Never call it when COMMIT returned an error: the
/// transaction may have committed, and its row then names this object.
pub(super) async fn discard_commit_pack(state: &WorkspaceState, commit: &Option<(String, u64)>) {
    let Some((key, _)) = commit else { return };
    if let Err(e) = state.cold.delete(key).await {
        tracing::warn!(pack_key = %key, error = %e, "deleting an unrecorded commit pack failed");
    }
}

/// The commit pack's format version. Distinct constant from
/// [`DRAIN_RECORD_VERSION`] because the two documents evolve independently.
const PACK_RECORD_VERSION: u32 = 1;

/// Every body pack the index holds for one fence — staged or committed, any
/// replica — grouped back into commit-pack entries. The read behind
/// [`write_commit_pack`]'s union; a query failure is the usual retryable 500
/// ([`pack_rows_error`]), never an empty answer (an empty answer would write
/// a receipt that disowns sealed bytes).
async fn staged_body_packs(
    db: &sqlx::PgPool,
    fence_key: &str,
) -> Result<BTreeMap<String, CommitPackEntry>, WsError> {
    let rows: Vec<(String, i64, String, String, i64, i64)> = sqlx::query_as(
        "SELECT p.pack_key, p.bytes, m.address, m.kind, m.byte_offset, m.byte_len \
         FROM depot_packs p JOIN depot_pack_members m ON m.pack_key = p.pack_key \
         WHERE p.fence_key = $1 AND p.kind = 'body' \
         ORDER BY p.pack_key, m.byte_offset",
    )
    .bind(fence_key)
    .fetch_all(db)
    .await
    .map_err(|e| pack_rows_error("read the fence's staged packs", e))?;
    let mut packs: BTreeMap<String, CommitPackEntry> = BTreeMap::new();
    for (pack_key, bytes, address, kind, offset, len) in rows {
        let kind = match kind.as_str() {
            "blob" => PackMemberKind::Blob,
            "tree" => PackMemberKind::Tree,
            other => {
                return Err(WsError::Backend(format!(
                    "pack member row {address} in {pack_key} has an unknown kind {other:?}"
                )))
            }
        };
        packs
            .entry(pack_key.clone())
            .or_insert_with(|| CommitPackEntry {
                key: pack_key,
                bytes: u64::try_from(bytes).unwrap_or(0),
                members: Vec::new(),
            })
            .members
            .push(PackMember {
                address,
                kind,
                offset: u64::try_from(offset).unwrap_or(0),
                len: u64::try_from(len).unwrap_or(0),
            });
    }
    Ok(packs)
}

/// Stage ONE sealed pack's index rows — `committed = FALSE` — in a small
/// transaction of its own, right after the pack's multipart upload completed
/// (git-bug afb13c2): per-pack bytes-before-pointers. Visible only to the
/// staging fence until its record transaction flips the rows (see
/// [`durable_present_of`]); `ON CONFLICT DO NOTHING` keeps the POST-time
/// re-insert of the same pack idempotent.
///
/// Writes nothing when the fence already has a SUCCESS record (git-bug
/// 10502a1): rows staged after the record's flip would stay uncommitted
/// forever. The check runs under [`lock_fence_commit`], the lock the record
/// transaction takes before its flip, so every staging lands on one side of
/// the flip: committed before it (and flipped by it), or after the record
/// committed (and seeing the record here).
///
/// The lock wait is capped by [`STAGING_LOCK_TIMEOUT_SQL`]; a timeout is an
/// `Err`, which takes the caller's staging-failure path.
async fn stage_pack_rows(
    db: &sqlx::PgPool,
    fence_key: &str,
    pack: &FinishedPack,
) -> Result<Staging, sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query(STAGING_LOCK_TIMEOUT_SQL)
        .execute(&mut *tx)
        .await?;
    lock_fence_commit(&mut tx, fence_key).await?;
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM depot_drain_records \
                        WHERE fence_key = $1 AND record->>'error' IS NULL)",
    )
    .bind(fence_key)
    .fetch_one(&mut *tx)
    .await?;
    if recorded {
        // The answer is known; the transaction wrote nothing, and a dropped
        // transaction rolls back anyway. A failed rollback must not turn
        // this pack into a staging failure, which would keep it in
        // `sealed` and leave its object behind.
        let _ = tx.rollback().await;
        return Ok(Staging::FenceRecorded);
    }
    insert_one_body_pack(&mut tx, fence_key, pack).await?;
    tx.commit().await?;
    Ok(Staging::Staged)
}

/// How long seal-time staging waits for the fence's commit lock
/// ([`lock_fence_commit`]). The holder is either another staging (three
/// short statements) or a record transaction, which holds it for Postgres
/// statements only, never object store I/O: the commit flip and the
/// closure's claim, milliseconds normally and about a second when 20k members
/// are all in other fences' packs. Ten seconds covers that on a slow
/// database with margin, and bounds how long one stuck holder (an
/// orphaned transaction) can stall the linger ticker, which seals one
/// session at a time. A timeout takes the staging-failure path: the pack
/// stays in `sealed`, its members leave `packed`, and the fence's own POST
/// re-inserts its rows; under a committed record nothing can, and the
/// object stays rowless until the fence expires.
const STAGING_LOCK_TIMEOUT_SQL: &str = "SET LOCAL lock_timeout = '10s'";

/// What [`stage_pack_rows`] did with one sealed pack.
enum Staging {
    /// The rows are in, `committed = FALSE`, for the fence's record
    /// transaction to flip.
    Staged,
    /// The fence already has a success record, so nothing would ever flip
    /// these rows: none were written (git-bug 10502a1).
    FenceRecorded,
}

/// Take the fence's commit lock for the rest of `tx` (git-bug 10502a1): a
/// transaction-scoped advisory lock keyed on the fence, held by seal-time
/// staging ([`stage_pack_rows`]) and by the record transaction's commit flip
/// ([`insert_pack_rows`]). It orders the two. A staging that commits first
/// is visible to the flip's UPDATE, which runs after the lock is granted (at
/// READ COMMITTED each statement takes a new snapshot); a record that
/// commits first is visible to the staging's record check, for the same
/// reason. Both take it before any row lock, so it adds no lock cycle.
async fn lock_fence_commit(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    fence_key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("depot_fence_commit:{fence_key}"))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// One body pack's `depot_packs` + `depot_pack_members` rows, into an open
/// transaction — shared by seal-time staging ([`stage_pack_rows`]) and the
/// record transaction's backstop re-insert ([`insert_pack_rows`]).
///
/// `created_at` is stamped by **Postgres**, not by this process's clock, and
/// that is load-bearing: the expiry pass classifies a fence *pre-epoch* by
/// `created_at < depot_borrow_tracking_epoch.epoch` — a STRICT second-grain
/// comparison against a value migration 0048 stamped from Postgres `now()`.
/// Stamping rows from the host clock let a pack staged moments after that
/// migration land a second BELOW the epoch whenever Postgres runs
/// fractionally ahead (a VM-hosted database does), silently parking the fence
/// behind the pre-epoch reachability floor. One clock authority — the same
/// rule `depot_expiry`'s pass already states for its own reads.
async fn insert_one_body_pack(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    fence_key: &str,
    pack: &FinishedPack,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO depot_packs (pack_key, fence_key, kind, created_at, bytes) \
         VALUES ($1, $2, 'body', EXTRACT(EPOCH FROM now())::bigint, $3) \
         ON CONFLICT (pack_key) DO NOTHING",
    )
    .bind(&pack.key)
    .bind(fence_key)
    .bind(i64::try_from(pack.bytes).unwrap_or(i64::MAX))
    .execute(&mut **tx)
    .await?;
    let mut addresses = Vec::with_capacity(pack.members.len());
    let mut kinds = Vec::with_capacity(pack.members.len());
    let mut offsets = Vec::with_capacity(pack.members.len());
    let mut lens = Vec::with_capacity(pack.members.len());
    for m in &pack.members {
        addresses.push(m.address.clone());
        kinds.push(m.kind.as_str().to_string());
        offsets.push(i64::try_from(m.offset).unwrap_or(i64::MAX));
        lens.push(i64::try_from(m.len).unwrap_or(i64::MAX));
    }
    sqlx::query(
        "INSERT INTO depot_pack_members (address, kind, pack_key, byte_offset, byte_len) \
         SELECT a, k, $1, o, l FROM UNNEST($2::text[], $3::text[], $4::bigint[], $5::bigint[]) \
         AS t(a, k, o, l) ON CONFLICT (address, pack_key) DO NOTHING",
    )
    .bind(&pack.key)
    .bind(&addresses)
    .bind(&kinds)
    .bind(&offsets)
    .bind(&lens)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Insert one sealed drain's pack rows + member rows into an open index
/// transaction — the POINTERS half of ADR-0067 part 10, shared by the drain
/// path, whose transaction also carries the drain record.
///
/// Also the **commit flip** (git-bug afb13c2): every `depot_packs` row of this
/// fence — inserted here, or staged earlier at seal time, on this replica or
/// another — turns `committed = TRUE` inside the same transaction, atomically
/// with the record that makes the drain real. Until this runs, staged rows
/// are visible only to their own fence (see [`durable_present_of`]). The flip
/// also stamps `dedup_scope`, which says whose drains may stand on the packs
/// once they are committed: those of the Run's Org, or of the Run itself
/// while it has none (git-bug 0543d7c).
///
/// Takes the fence's commit lock first ([`lock_fence_commit`]), so a pack
/// staged concurrently is either flipped here or refused by its staging
/// (git-bug 10502a1).
pub(super) async fn insert_pack_rows(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    fence_key: &str,
    run: &str,
    sealed: &[FinishedPack],
    commit: &Option<(String, u64)>,
) -> Result<(), WsError> {
    lock_fence_commit(tx, fence_key)
        .await
        .map_err(|e| pack_rows_error("take the fence's commit lock", e))?;
    for pack in sealed {
        insert_one_body_pack(tx, fence_key, pack)
            .await
            .map_err(|e| pack_rows_error("insert pack rows", e))?;
    }
    if let Some((commit_key, commit_bytes)) = commit {
        // `created_at` from Postgres, same as the body rows — see
        // [`insert_one_body_pack`] on why the clock authority matters.
        sqlx::query(
            "INSERT INTO depot_packs (pack_key, fence_key, kind, created_at, bytes) \
             VALUES ($1, $2, 'commit', EXTRACT(EPOCH FROM now())::bigint, $3) \
             ON CONFLICT (pack_key) DO NOTHING",
        )
        .bind(commit_key)
        .bind(fence_key)
        .bind(i64::try_from(*commit_bytes).unwrap_or(i64::MAX))
        .execute(&mut **tx)
        .await
        .map_err(|e| pack_rows_error("insert commit pack row", e))?;
    }
    sqlx::query(
        "UPDATE depot_packs SET committed = TRUE, dedup_scope = COALESCE( \
             (SELECT 'org:' || r.tenant_org FROM runs r WHERE r.id = $2), 'run:' || $2::text) \
         WHERE fence_key = $1 AND NOT committed",
    )
    .bind(fence_key)
    .bind(run)
    .execute(&mut **tx)
    .await
    .map_err(|e| pack_rows_error("commit the fence's pack rows", e))?;
    Ok(())
}

/// A query against the pack index (`depot_packs`, `depot_pack_members`)
/// failed. A 500 the caller retries — never a miss: a durable-only object
/// must not read as absent because the database blinked (the absent verdict
/// is what tells a client to skip an upload, the one unrecoverable direction).
pub(super) fn pack_rows_error(op: &str, e: sqlx::Error) -> WsError {
    if is_deadlock(&e) {
        // The database answers and the schema is right: the caller may run its
        // transaction again, and says so.
        return WsError::Deadlock(format!("pack index ({op}): {e}"));
    }
    tracing::warn!(
        op,
        error = %e,
        "workspace service: a pack-index query FAILED — the control plane's Postgres is \
         unreachable or the schema is behind this binary (the Depot never migrates; \
         deploy the control plane first — ADR-0067 parts 2 and 11)"
    );
    WsError::Backend(format!("pack index ({op}): {e}"))
}

/// Where one copy of a member is: `(pack_key, offset, len)`.
type PackCopy = (String, i64, i64);

/// How many pack rows one lookup reads.
const PACK_COPIES_PAGE: i64 = 4;

/// How many bad copies of a member [`read_packed`] passes over before it gives
/// up with an error.
const PACK_COPIES_TRIED: usize = 64;

/// The next pack rows for one address after the pack `after` (empty: from the
/// first), at most [`PACK_COPIES_PAGE`] of them, by pack key. One address may
/// sit in many packs (drains that publish a shared blob), and any row serves.
///
/// Rows of either kind: a pack has one row per address, so a file whose bytes
/// are `[]` beside an empty directory is there as one of the two. The same
/// address is the same bytes.
///
/// **Not only committed rows, and no preference for an owner.** A drain's
/// closure walk reads trees that another replica has only staged, and a reader
/// does not know the record it reads for. A row that is there has its bytes:
/// rows are deleted first, the bytes two orphan scans later.
async fn pack_copies_of(
    state: &WorkspaceState,
    hex: &str,
    after: &str,
) -> Result<Vec<PackCopy>, WsError> {
    sqlx::query_as(
        "SELECT pack_key, byte_offset, byte_len FROM depot_pack_members \
         WHERE address = $1 AND pack_key > $2 ORDER BY pack_key LIMIT $3",
    )
    .bind(tagged_address(HashAlgo::Sha256, hex))
    .bind(after)
    .bind(PACK_COPIES_PAGE)
    .fetch_all(&state.db)
    .await
    .map_err(|e| pack_rows_error("member lookup", e))
}

/// How long a failed read waits for the pack's length. A store that is down has
/// used up one timeout by then; the read does not wait for a second one.
const PACK_LEN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a bad pack is not logged again, and how many packs are remembered
/// for it. Every read of every member of the pack meets it, and
/// [`PACK_COPY_BAD`] counts them all.
const BAD_PACK_LOG_SECS: i64 = 3600;
const BAD_PACKS_REMEMBERED: usize = 1024;

/// Whether to log that `pack_key` is bad now: once an hour for each pack. With
/// [`BAD_PACKS_REMEMBERED`] packs logged in the last hour, no more of them.
fn log_bad_pack(pack_key: &str) -> bool {
    static LOGGED: Mutex<BTreeMap<String, i64>> = Mutex::new(BTreeMap::new());
    let now = now_ms() / 1000;
    let mut logged = LOGGED.lock().unwrap_or_else(PoisonError::into_inner);
    logged.retain(|_, at| now - *at < BAD_PACK_LOG_SECS);
    if logged.contains_key(pack_key) || logged.len() >= BAD_PACKS_REMEMBERED {
        return false;
    }
    logged.insert(pack_key.to_string(), now);
    true
}

/// Why a pack copy cannot be served.
#[derive(Debug)]
enum BadCopy {
    /// The bucket no longer has the pack.
    Missing,
    /// The row's range is no range or ends after the pack does, or the bytes
    /// there do not hash to the address.
    Corrupt,
}

/// Read one copy and check it against its address.
async fn read_copy(
    state: &WorkspaceState,
    hex: &str,
    (pack_key, offset, len): &PackCopy,
) -> Result<Result<Vec<u8>, BadCopy>, WsError> {
    let (Ok(offset), Ok(len)) = (u64::try_from(*offset), u64::try_from(*len)) else {
        return Ok(Err(BadCopy::Corrupt));
    };
    match state.cold.get_range(pack_key, offset, len).await {
        Ok(bytes) if hash_hex(&bytes) == hex => Ok(Ok(bytes)),
        Ok(_) => Ok(Err(BadCopy::Corrupt)),
        Err(StorageError::NotFound) => Ok(Err(BadCopy::Missing)),
        // A range past the end of the pack is an error like that of a store
        // that is down. The pack's length tells them apart; a store that does
        // not say it is down.
        Err(e) => {
            let pack_len = state.cold.object_len(pack_key);
            match tokio::time::timeout(PACK_LEN_WAIT, pack_len).await {
                Ok(Ok(pack_len)) if pack_len < offset.saturating_add(len) => {
                    Ok(Err(BadCopy::Corrupt))
                }
                Ok(Err(StorageError::NotFound)) => Ok(Err(BadCopy::Missing)),
                Ok(_) | Err(_) => Err(e.into()),
            }
        }
    }
}

/// Read one member out of a pack by ranged read, verify it against its
/// address, and backfill warm so the next read is local.
///
/// A copy that is not there, is cut short or does not hash to its address is
/// counted (`scarab_workspace_pack_copy_bad_total`) and logged, and the next
/// copy is tried, until the rows end: another pack may hold the member. A store
/// that does not answer is an error at once; it says nothing about the copy.
///
/// `Ok(None)` = the index has no row **or** the bucket has none of the packs:
/// the bucket wins over the index (ADR-0067 part 11), so a stale row falls
/// through to the loose object rather than manufacturing a 404. Only a lookup
/// that reached the last row says so. With a corrupt copy and no good one, or
/// after [`PACK_COPIES_TRIED`] bad ones, it is an error.
async fn read_packed(
    state: &WorkspaceState,
    kind: PackMemberKind,
    hex: &str,
) -> Result<Option<Vec<u8>>, WsError> {
    let mut corrupt = None;
    let mut tried = 0;
    let mut after = String::new();
    let bytes = 'copies: loop {
        let page = pack_copies_of(state, hex, &after).await?;
        if page.is_empty() {
            return match corrupt {
                Some(at) => Err(WsError::Backend(format!(
                    "pack member at {at} does not hash to {hex}, and no other pack has a good \
                     copy — refusing to serve corruption"
                ))),
                None => Ok(None),
            };
        }
        for copy in page {
            if tried == PACK_COPIES_TRIED {
                return Err(WsError::Backend(format!(
                    "the first {tried} pack copies of {hex} are bad, and there are more"
                )));
            }
            tried += 1;
            let bad = match read_copy(state, hex, &copy).await? {
                Ok(bytes) => break 'copies bytes,
                Err(bad) => bad,
            };
            let (pack_key, offset, len) = copy;
            PACK_COPY_BAD.fetch_add(1, Ordering::Relaxed);
            if log_bad_pack(&pack_key) {
                tracing::error!(
                    kind = kind.as_str(),
                    hex,
                    pack_key,
                    offset,
                    len,
                    ?bad,
                    "workspace service: a pack copy is bad; trying the next one (logged once \
                     an hour for a pack; scarab_workspace_pack_copy_bad_total counts all)"
                );
            }
            if matches!(bad, BadCopy::Corrupt) {
                corrupt = Some(format!("{pack_key}[{offset}..+{len}]"));
            }
            after = pack_key;
        }
    };
    let prefix = match kind {
        PackMemberKind::Blob => "blobs",
        PackMemberKind::Tree => "trees",
    };
    if let Err(e) = state
        .warm
        .put(&format!("{prefix}/{hex}"), bytes.clone())
        .await
    {
        // Backfill is an optimisation; a full or briefly-broken warm volume
        // must not fail a read the pack just answered correctly.
        tracing::warn!(hex, error = %e, "warm backfill from a pack failed (read still served)");
    }
    Ok(Some(bytes))
}

/// A blob on warm miss: the pack index first, the loose object second — the
/// dual-read migration (ADR-0067 consequences). A pack-index outage must not
/// convert a durable blob into a 404: the loose read is still tried, and only
/// a loose miss surfaces the index error (500, retryable).
pub(super) async fn blob_via_pack_then_loose(
    state: &WorkspaceState,
    hex: &str,
) -> Result<Vec<u8>, WsError> {
    match read_packed(state, PackMemberKind::Blob, hex).await {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Ok(state.cas.get_blob(&BlobHash(hex.to_string())).await?),
        Err(index_err) => match state.cas.get_blob(&BlobHash(hex.to_string())).await {
            Ok(bytes) => Ok(bytes),
            Err(StorageError::NotFound) => Err(index_err),
            Err(e) => Err(e.into()),
        },
    }
}

/// [`blob_via_pack_then_loose`] for a tree's verbatim bytes. The loose leg is
/// the tiered raw read (`trees/<hex>`), which backfills warm on the way past.
pub(super) async fn tree_bytes_via_pack_then_loose(
    state: &WorkspaceState,
    hex: &str,
) -> Result<Vec<u8>, WsError> {
    match read_packed(state, PackMemberKind::Tree, hex).await {
        Ok(Some(bytes)) => Ok(bytes),
        Ok(None) => Ok(state.objects.get(&format!("trees/{hex}")).await?),
        Err(index_err) => match state.objects.get(&format!("trees/{hex}")).await {
            Ok(bytes) => Ok(bytes),
            Err(StorageError::NotFound) => Err(index_err),
            Err(e) => Err(e.into()),
        },
    }
}

/// A blob's size on warm miss, cheapest answer first: the pack index's
/// `byte_len` costs no read at all (ADR-0067 part 9 — the index triples as
/// the size index; the loose cold arm has always been a full download), then
/// the loose read. Index outage handled as everywhere else: loose still
/// tried, only a loose miss surfaces the index error.
pub(super) async fn blob_size_via_pack_then_loose(
    state: &WorkspaceState,
    hex: &str,
) -> Result<u64, WsError> {
    let copies = pack_copies_of(state, hex, "").await;
    match copies.map(|copies| copies.into_iter().next()) {
        Ok(Some((_, _, len))) => u64::try_from(len).map_err(|_| {
            WsError::Backend(format!("pack row for {hex} has a negative length ({len})"))
        }),
        Ok(None) => Ok(state.cas.get_blob(&BlobHash(hex.to_string())).await?.len() as u64),
        Err(index_err) => match state.cas.get_blob(&BlobHash(hex.to_string())).await {
            Ok(bytes) => Ok(bytes.len() as u64),
            Err(StorageError::NotFound) => Err(index_err),
            Err(e) => Err(e.into()),
        },
    }
}

/// One tree's parsed entries, whichever tier or pack holds it — the `/flat`
/// walk's read, so a snapshot that is durable-only (fresh replica, empty
/// warm) still flattens.
pub(super) async fn tree_entries_anywhere(
    state: &WorkspaceState,
    tree: &TreeHash,
) -> Result<Vec<TreeEntry>, WsError> {
    let bytes = match state.warm.get(&format!("trees/{}", tree.0)).await {
        Ok(bytes) => {
            touch_warm_read(warm_tree_path(state, &tree.0), None);
            bytes
        }
        Err(StorageError::NotFound) => tree_bytes_via_pack_then_loose(state, &tree.0).await?,
        Err(e) => return Err(e.into()),
    };
    serde_json::from_slice(&bytes)
        .map_err(|e| WsError::Backend(format!("tree {} does not parse: {e}", tree.0)))
}
