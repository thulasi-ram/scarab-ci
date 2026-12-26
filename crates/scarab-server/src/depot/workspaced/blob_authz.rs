//! Blob-read authorization (ticket 52ef3aa): the closure of blobs a token's
//! roots reach, walked once per token and cached, and the deny that follows.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use sha2::{Digest, Sha256};

use scarab_executor_k8s::workspace_token::{Fence, Scope, WorkspaceClaims, WORKSPACE_TOKEN_HEADER};
use scarab_storage::{TreeEntry, TreeHash, TreeTarget};
use scarab_storage_s3::pack::PackMemberKind;

use crate::base::config::BlobAuthzMode;

use crate::depot::workspaced::fence_key;
use crate::depot::workspaced::have::{durable_present_of, DurableFor};
use crate::depot::workspaced::marks::{org_mark, OrgMark};
use crate::depot::workspaced::pack::{pack_rows_error, tree_entries_anywhere};
use crate::depot::workspaced::{
    now_secs, WorkspaceState, WsError, BLOB_AUTHZ_LRU_CAP_BYTES, BLOB_AUTHZ_MAX_ENTRY_BLOBS,
    BLOB_AUTHZ_WARN_SAMPLE, HAVE_MAX_HASHES,
};

// ---------------------------------------------------------------------------
// Blob-read authorization (ticket 52ef3aa)
// ---------------------------------------------------------------------------
//
// Everything in this section runs strictly BEHIND [`authenticate`]
// (amendment F5): an unauthenticated flood can force neither a closure walk
// nor an LRU eviction — only a valid-token holder can, and each of those is
// bounded by the walk cost of its own roots claim.

/// The wire encoding of a [`BlobAuthzMode`] in [`BlobAllowlist::mode`] — an
/// atomic so tests (and only tests) can flip a live state's mode; production
/// sets it once at construction.
fn mode_to_u8(mode: BlobAuthzMode) -> u8 {
    match mode {
        BlobAuthzMode::Off => 0,
        BlobAuthzMode::Log => 1,
        BlobAuthzMode::Enforce => 2,
    }
}

fn mode_from_u8(raw: u8) -> BlobAuthzMode {
    match raw {
        0 => BlobAuthzMode::Off,
        2 => BlobAuthzMode::Enforce,
        _ => BlobAuthzMode::Log,
    }
}

/// A fallback closure walk's shared future (per-token singleflight): `Ok` is
/// the COMPLETE sorted blob closure of the roots it names (every required
/// root, plus the cache roots this replica could walk); `Err` is a walk that
/// could not complete a REQUIRED root — which is the caller's 500, never a
/// 403 (amendment F3). `String` rather than [`WsError`] because
/// [`futures::future::Shared`] requires `Clone`.
type BlobWalkShared =
    futures::future::Shared<futures::future::BoxFuture<'static, Result<Arc<BlobClosure>, String>>>;

/// What one fallback walk proved.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct BlobClosure {
    /// Sorted, deduped: the blobs reachable from `roots`. Shared, not copied,
    /// with the entry and every waiter.
    pub(super) blobs: Arc<Vec<[u8; 32]>>,
    /// The claimed roots this closure is complete for — every required root,
    /// and only the cache roots that walked (git-bug 2a79b73). A cache root
    /// that did not walk is in `unwalkable` instead: it grants no blob.
    roots: Vec<String>,
    /// The cache roots this replica could not walk, or would not: they grant
    /// nothing here (a Cache restore goes to the Cache's home replica), so
    /// they count toward completeness without contributing a blob. Without
    /// this, an entry for a token naming another replica's Cache is never
    /// complete, and every denied blob GET walks the required roots again.
    unwalkable: Vec<String>,
}

/// One token's cached authorization: which blobs its roots reach, and how
/// much of the claim that answer covers.
pub(super) struct BlobAllowEntry {
    /// Sorted, deduped — membership is one binary search.
    blobs: Arc<Vec<[u8; 32]>>,
    /// Which of the token's claimed roots contributed (piggybacked `/flat`s
    /// insert one root each; the fallback walk inserts them all).
    roots_seen: BTreeSet<String>,
    /// Cache roots a fallback walk on this replica could not walk
    /// ([`BlobClosure::unwalkable`]). They grant no blob; they only let the
    /// entry be complete, so a denial is answered from the entry.
    unwalkable: BTreeSet<String>,
    /// The token's `exp`: an expired entry is a miss (and is dropped), so the
    /// allowlist can never outlive the credential it answers for. Belt and
    /// braces — an expired token already dies at [`authenticate`].
    exp: i64,
    /// LRU recency.
    tick: u64,
}

pub(super) struct BlobAllowInner {
    pub(super) entries: HashMap<[u8; 32], BlobAllowEntry>,
    /// ~bytes held (32 per blob hash), the LRU's eviction key.
    bytes: usize,
    tick: u64,
    /// [`BLOB_AUTHZ_LRU_CAP_BYTES`], a field so the eviction test can shrink
    /// it without fixturing gigabytes.
    pub(super) cap_bytes: usize,
    /// [`BLOB_AUTHZ_MAX_ENTRY_BLOBS`], a field for the same reason.
    pub(super) max_entry_blobs: usize,
}

/// What one allowlist lookup concluded.
pub(super) enum BlobAllowVerdict {
    /// The blob is in the cached closure.
    Allowed,
    /// The entry covers the WHOLE roots claim and the blob is not in it —
    /// the memoized result of a complete walk, so it may deny (F3).
    DeniedComplete,
    /// No entry, an expired one, or one that covers only some roots (a
    /// partial piggyback) — absence proves nothing; the caller walks.
    Miss,
}

/// The per-token blob allowlist (ticket 52ef3aa): key = SHA-256 of the
/// presented token string (binding the exact claims+exp+signature that were
/// verified), value = the blob closure of that token's `roots` claim.
///
/// Replica-local by design: every input it is built from (the token's claims,
/// trees from warm or the pack index) is readable on any replica, so an entry
/// lost to a restart, an eviction or a request landing on another replica
/// only costs that read a rebuild walk. No affinity is needed for
/// correctness (drains are scatter-safe since git-bug afb13c2).
pub(super) struct BlobAllowlist {
    /// The [`BlobAuthzMode`] in force (see [`mode_to_u8`]).
    mode: AtomicU8,
    pub(super) inner: Mutex<BlobAllowInner>,
    /// Per-token singleflight for the fallback walk: concurrent misses on one
    /// token drive ONE walk. The id disambiguates removal — a waiter that
    /// finishes late must not evict a NEWER walk under the same key.
    pub(super) inflight: Mutex<HashMap<[u8; 32], (u64, BlobWalkShared)>>,
    next_walk_id: AtomicU64,
    /// Fallback walks actually run (not coalesced waiters) — the miss-rate
    /// evidence on `/metrics`.
    pub(super) walks: AtomicU64,
    /// Would-deny counters, by the mode that observed them (amendment 8).
    pub(super) would_deny_log: AtomicU64,
    pub(super) would_deny_enforce: AtomicU64,
}

impl BlobAllowlist {
    pub(super) fn new(mode: BlobAuthzMode) -> Self {
        Self {
            mode: AtomicU8::new(mode_to_u8(mode)),
            inner: Mutex::new(BlobAllowInner {
                entries: HashMap::new(),
                bytes: 0,
                tick: 0,
                cap_bytes: BLOB_AUTHZ_LRU_CAP_BYTES,
                max_entry_blobs: BLOB_AUTHZ_MAX_ENTRY_BLOBS,
            }),
            inflight: Mutex::new(HashMap::new()),
            next_walk_id: AtomicU64::new(0),
            walks: AtomicU64::new(0),
            would_deny_log: AtomicU64::new(0),
            would_deny_enforce: AtomicU64::new(0),
        }
    }

    pub(super) fn mode(&self) -> BlobAuthzMode {
        mode_from_u8(self.mode.load(Ordering::Relaxed))
    }

    /// Count one would-deny under `mode`; the count before this one, so the
    /// caller can sample its warning.
    fn count_would_deny(&self, mode: BlobAuthzMode) -> u64 {
        let counter = match mode {
            BlobAuthzMode::Enforce => &self.would_deny_enforce,
            _ => &self.would_deny_log,
        };
        counter.fetch_add(1, Ordering::Relaxed)
    }

    /// `(would-deny under log, would-deny under enforce, walks run)`, for
    /// `/metrics`.
    pub(super) fn counters(&self) -> (u64, u64, u64) {
        (
            self.would_deny_log.load(Ordering::Relaxed),
            self.would_deny_enforce.load(Ordering::Relaxed),
            self.walks.load(Ordering::Relaxed),
        )
    }

    /// The walk in flight for token `key` and its id, or a new one `start`
    /// builds: concurrent misses on one token share one walk.
    fn join_or_start_walk(
        &self,
        key: [u8; 32],
        start: impl FnOnce() -> BlobWalkShared,
    ) -> (u64, BlobWalkShared) {
        let mut inflight = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((id, shared)) = inflight.get(&key) {
            return (*id, shared.clone());
        }
        let id = self.next_walk_id.fetch_add(1, Ordering::Relaxed);
        let fut = start();
        inflight.insert(key, (id, fut.clone()));
        (id, fut)
    }

    /// The walk `walk_id` for `key` finished. The first finisher removes the
    /// entry; the id check keeps a slow waiter from evicting a NEWER walk
    /// inserted after removal.
    fn finish_walk(&self, key: &[u8; 32], walk_id: u64) {
        let mut inflight = self.inflight.lock().unwrap_or_else(PoisonError::into_inner);
        if inflight.get(key).is_some_and(|(id, _)| *id == walk_id) {
            inflight.remove(key);
        }
    }

    /// One fallback walk actually ran (not a coalesced waiter).
    fn count_walk(&self) {
        self.walks.fetch_add(1, Ordering::Relaxed);
    }

    /// Tests only in spirit: production sets the mode at construction and
    /// never flips it live.
    pub(super) fn set_mode(&self, mode: BlobAuthzMode) {
        self.mode.store(mode_to_u8(mode), Ordering::Relaxed);
    }

    /// One membership question. `claimed_roots` is the token's WHOLE roots
    /// claim — completeness is "this entry has seen every claimed root, or
    /// a walk here found the (cache) root unwalkable".
    pub(super) fn lookup(
        &self,
        key: &[u8; 32],
        blob: &[u8; 32],
        claimed_roots: &[String],
        now: i64,
    ) -> BlobAllowVerdict {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.tick += 1;
        let tick = inner.tick;
        let Some(entry) = inner.entries.get_mut(key) else {
            return BlobAllowVerdict::Miss;
        };
        if now > entry.exp {
            let bytes = entry.blobs.len() * 32;
            inner.entries.remove(key);
            inner.bytes = inner.bytes.saturating_sub(bytes);
            return BlobAllowVerdict::Miss;
        }
        entry.tick = tick;
        if entry.blobs.binary_search(blob).is_ok() {
            return BlobAllowVerdict::Allowed;
        }
        if claimed_roots
            .iter()
            .all(|r| entry.roots_seen.contains(r) || entry.unwalkable.contains(r))
        {
            BlobAllowVerdict::DeniedComplete
        } else {
            BlobAllowVerdict::Miss
        }
    }

    /// Merge `blobs` — the complete closure of `granted_roots`, sorted and
    /// deduplicated by whoever built it — into the token's entry. Over [`BlobAllowInner::max_entry_blobs`] the entry is
    /// dropped instead of cached (F4); over [`BlobAllowInner::cap_bytes`]
    /// least-recent OTHER entries are evicted.
    pub(super) fn grant(
        &self,
        key: [u8; 32],
        exp: i64,
        granted_roots: &[String],
        blobs: Arc<Vec<[u8; 32]>>,
    ) {
        self.grant_with_unwalkable(key, exp, granted_roots, &[], blobs);
    }

    /// [`Self::grant`] for a fallback walk's result: also records the cache
    /// roots the walk could not walk here ([`BlobClosure::unwalkable`]).
    pub(super) fn grant_with_unwalkable(
        &self,
        key: [u8; 32],
        exp: i64,
        granted_roots: &[String],
        unwalkable: &[String],
        blobs: Arc<Vec<[u8; 32]>>,
    ) {
        debug_assert!(blobs.windows(2).all(|w| w[0] < w[1]), "sorted, deduped");
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.tick += 1;
        let tick = inner.tick;

        // Every waiter of one shared walk grants the same result. A root's
        // closure never changes, so an entry that has seen these roots gains
        // nothing, and merging millions of hashes once per waiter would hold
        // this lock, and every other blob read, for seconds.
        if let Some(entry) = inner.entries.get_mut(&key) {
            if granted_roots.iter().all(|r| entry.roots_seen.contains(r))
                && unwalkable
                    .iter()
                    .all(|r| entry.roots_seen.contains(r) || entry.unwalkable.contains(r))
            {
                entry.tick = tick;
                return;
            }
        }

        let existing = inner.entries.remove(&key);
        if let Some(existing) = &existing {
            inner.bytes = inner.bytes.saturating_sub(existing.blobs.len() * 32);
        }
        // Before the union is built: a side over the cap makes it so.
        let largest = existing
            .as_ref()
            .map_or(0, |e| e.blobs.len())
            .max(blobs.len());
        if largest > inner.max_entry_blobs {
            warn_closure_over_cap(largest, inner.max_entry_blobs);
            return;
        }
        let merged = match existing {
            Some(existing) => {
                let mut union: Vec<[u8; 32]> = existing
                    .blobs
                    .iter()
                    .copied()
                    .chain(blobs.iter().copied())
                    .collect();
                union.sort_unstable();
                union.dedup();
                // The LRU counts 32 bytes per hash held, not the capacity.
                union.shrink_to_fit();
                let mut roots_seen = existing.roots_seen;
                roots_seen.extend(granted_roots.iter().cloned());
                let mut unwalkable_seen = existing.unwalkable;
                unwalkable_seen.extend(unwalkable.iter().cloned());
                // A root that walked (a later /flat, a later walk) is a
                // grant, not an absence.
                unwalkable_seen.retain(|r| !roots_seen.contains(r));
                BlobAllowEntry {
                    blobs: Arc::new(union),
                    roots_seen,
                    unwalkable: unwalkable_seen,
                    exp,
                    tick,
                }
            }
            None => BlobAllowEntry {
                blobs,
                roots_seen: granted_roots.iter().cloned().collect(),
                unwalkable: unwalkable
                    .iter()
                    .filter(|r| !granted_roots.contains(r))
                    .cloned()
                    .collect(),
                exp,
                tick,
            },
        };

        // F4: a closure over half the LRU is never cached — walking
        // per-request (behind the singleflight) is slow for its own token;
        // thrashing every other token out of the LRU is slow for all.
        if merged.blobs.len() > inner.max_entry_blobs {
            warn_closure_over_cap(merged.blobs.len(), inner.max_entry_blobs);
            return;
        }

        inner.bytes += merged.blobs.len() * 32;
        inner.entries.insert(key, merged);

        while inner.bytes > inner.cap_bytes && inner.entries.len() > 1 {
            let Some(victim) = inner
                .entries
                .iter()
                .filter(|(k, _)| **k != key)
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(evicted) = inner.entries.remove(&victim) {
                inner.bytes = inner.bytes.saturating_sub(evicted.blobs.len() * 32);
            }
        }
    }
}

/// Said once per process: such a token stays slow, it is not a fault.
fn warn_closure_over_cap(blobs: usize, cap: usize) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            blobs,
            cap,
            "blob authz: a token's roots reach more blobs than the allowlist keeps for one              token, so each blob read with it walks its trees again (said once per process)"
        );
    });
}

/// SHA-256 of the presented token string — the allowlist key. Binds the
/// EXACT credential [`authenticate`] verified (claims, exp, signature): a
/// re-minted token is a new key and rebuilds, which is the accepted cost of
/// never answering for a credential this replica has not seen.
pub(super) fn blob_authz_key(headers: &HeaderMap) -> Option<[u8; 32]> {
    let raw = headers.get(WORKSPACE_TOKEN_HEADER)?.to_str().ok()?;
    Some(Sha256::digest(raw.as_bytes()).into())
}

/// Decode a validated 64-lowercase-hex address into its 32 bytes. `None` is
/// unreachable for anything that passed [`valid_hash`]; callers treat it as
/// a walk that could not complete (500, F3) rather than guessing.
pub(super) fn hex32(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, chunk) in hex.as_bytes().chunks_exact(2).enumerate() {
        let hi = (chunk[0] as char).to_digit(16)?;
        let lo = (chunk[1] as char).to_digit(16)?;
        out[i] = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// The walk [`BLOB_WALK_GATE`] parks.
#[cfg(test)]
pub(super) struct WalkGate {
    pub(super) run: String,
    pub(super) arrived: tokio::sync::oneshot::Sender<()>,
    pub(super) proceed: tokio::sync::oneshot::Receiver<()>,
}

/// A one-shot seam for the singleflight test ONLY (the repo's
/// concurrency-test lesson: construct the interleaving, never schedule it).
/// Keyed by the fence's run id so parallel tests cannot trip each other.
/// The walk that matches sends on `arrived` (the test now KNOWS the inflight
/// entry exists) and parks until `proceed` fires.
#[cfg(test)]
pub(super) static BLOB_WALK_GATE: Mutex<Option<WalkGate>> = Mutex::new(None);

/// The blob closure of `roots` — the fallback walk.
///
/// **SECURITY-LOAD-BEARING (ticket 52ef3aa amendment F1, the keystone):**
/// `roots` comes EXCLUSIVELY from the token's `roots` claim (and
/// `cache_roots`, see [`walk_token_closure`]). The write
/// ledger (`depot_fence_writes`) is NEVER an input to blob authorization —
/// [`authorize_tree`]'s Single arm (the ledger consult) is the anti-pattern
/// here, because `put_tree` ledgers a parent without verifying its children
/// are the fence's own: consulting the ledger would let any fence PUT a tree
/// naming a foreign blob hash, walk it, and read the blob (the `:1508`
/// escalation, restated for blobs). The one other population path, the
/// `/flat` piggyback in [`get_flat`], is roots-claim-gated for the same
/// reason (`authorize_tree` Flat has no ledger arm).
///
/// Errors mean the walk could not COMPLETE (a tree unreadable in warm,
/// packs and cold alike — outage or absence): the caller answers 500, never
/// 403 (amendment F3). Only an `Ok` that lacks the blob proves
/// non-membership.
async fn walk_blob_closure(
    state: &WorkspaceState,
    roots: &[String],
) -> Result<Vec<[u8; 32]>, String> {
    let mut blobs: Vec<[u8; 32]> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut queue: std::collections::VecDeque<TreeHash> =
        roots.iter().map(|r| TreeHash(r.clone())).collect();
    while let Some(tree) = queue.pop_front() {
        if !seen.insert(tree.0.clone()) {
            continue;
        }
        let entries = tree_entries_anywhere(state, &tree).await.map_err(|e| {
            format!(
                "blob-authz closure walk could not complete at tree {}: {}",
                tree.0,
                match e {
                    WsError::NotFound => "not in warm, the pack index, or cold".to_string(),
                    WsError::Backend(m) => m,
                    other => format!("{other:?}"),
                }
            )
        })?;
        for entry in entries {
            match entry.target {
                TreeTarget::Blob(blob) => {
                    let Some(bytes) = hex32(&blob.0) else {
                        return Err(format!(
                            "blob-authz closure walk: tree {} names a non-hex blob \
                             address {:?}",
                            tree.0, blob.0
                        ));
                    };
                    blobs.push(bytes);
                }
                TreeTarget::Tree(sub) => queue.push_back(sub),
            }
        }
    }
    blobs.sort_unstable();
    blobs.dedup();
    Ok(blobs)
}

/// How long the check of one Cache restore may take, pack reads included. A
/// Step waits for the restore, so a miss is the better answer after this.
const RESTORE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// How many trees a restore check reads from packs at one time.
const RESTORE_CHECK_READS: usize = 16;

/// May `fence` restore the Cache rooted at `root`: did its own Org store
/// everything under it?
///
/// The drain that saved the Cache proved only that it wrote the root. Every
/// tree and blob under it must be here with the Org's mark, or be durable in
/// the fence's scope. The save PUT the trees to the replica that serves it,
/// except those the published workspace holds too: they went to any replica,
/// and are in a pack.
///
/// Any failure is a no: a restore that cannot be checked is a Cache miss.
pub(super) async fn cache_root_in_scope(state: &WorkspaceState, fence: &Fence, root: &str) -> bool {
    let deadline = Instant::now() + RESTORE_CHECK_TIMEOUT;
    let checked = tokio::time::timeout_at(deadline.into(), async {
        let mark = org_mark(state, &fence.run).await;
        let mut check = RestoreCheck {
            state,
            fence,
            mark,
            deadline,
            chunk: HAVE_MAX_HASHES,
            #[cfg(test)]
            asked: 0,
        };
        check.all_in_scope(root).await
    })
    .await
    .unwrap_or_else(|_| Err(out_of_time()));
    match checked {
        Ok(true) => true,
        Ok(false) => {
            tracing::info!(
                run = %fence.run,
                step = %fence.step,
                cache_root = %root,
                "cache restore: not all of it was stored by the Run's Org; a miss"
            );
            false
        }
        Err(e) => {
            tracing::warn!(
                run = %fence.run,
                step = %fence.step,
                cache_root = %root,
                error = ?e,
                "cache restore: could not check whose content it is; a miss"
            );
            false
        }
    }
}

fn out_of_time() -> WsError {
    WsError::Backend(format!(
        "the check took longer than {} s",
        RESTORE_CHECK_TIMEOUT.as_secs()
    ))
}

/// One Cache restore's check ([`cache_root_in_scope`]).
struct RestoreCheck<'a> {
    state: &'a WorkspaceState,
    fence: &'a Fence,
    mark: OrgMark,
    deadline: Instant,
    /// The most addresses one index question holds.
    chunk: usize,
    /// How many index questions were asked.
    #[cfg(test)]
    asked: usize,
}

/// Tests only: the check with `chunk` addresses to a question, instead of the
/// [`HAVE_MAX_HASHES`] that no fixture can afford. The answer, how many
/// questions it took, and how many permits were free before the check ended.
#[cfg(test)]
pub(super) async fn restore_check_in_chunks(
    state: &WorkspaceState,
    fence: &Fence,
    root: &str,
    chunk: usize,
) -> Result<(bool, usize, usize), WsError> {
    let mut check = RestoreCheck {
        state,
        fence,
        mark: org_mark(state, &fence.run).await,
        deadline: Instant::now() + RESTORE_CHECK_TIMEOUT,
        chunk,
        asked: 0,
    };
    let hit = check.all_in_scope(root).await?;
    let free = state.restore_checks.available_permits();
    Ok((hit, check.asked, free))
}

impl RestoreCheck<'_> {
    /// Walk the snapshot level by level. Whose a tree is gets decided before
    /// it is read, so another Org's tree never reaches the pack reader.
    async fn all_in_scope(&mut self, root: &str) -> Result<bool, WsError> {
        use futures::{StreamExt, TryStreamExt};

        let mut level = vec![root.to_string()];
        let mut seen_trees: HashSet<String> = HashSet::from([root.to_string()]);
        let mut seen_blobs: HashSet<String> = HashSet::new();
        let mut pending: Vec<String> = Vec::new();
        while !level.is_empty() {
            let foreign = self.not_ours("trees", level.clone()).await?;
            if !self.in_scope(PackMemberKind::Tree, &foreign).await? {
                return Ok(false);
            }
            let foreign: HashSet<String> = foreign.into_iter().collect();
            let (packed, ours): (Vec<String>, Vec<String>) =
                level.drain(..).partition(|tree| foreign.contains(tree));
            let mut entries = self.warm_entries(ours).await?;
            let state = self.state;
            let read: Vec<Vec<TreeEntry>> =
                futures::stream::iter(packed.into_iter().map(|tree| async move {
                    tree_entries_anywhere(state, &TreeHash(tree)).await
                }))
                .buffer_unordered(RESTORE_CHECK_READS)
                .try_collect()
                .await?;
            entries.extend(read.into_iter().flatten());

            let mut blobs = Vec::new();
            for entry in entries {
                match entry.target {
                    TreeTarget::Tree(sub) => {
                        if seen_trees.insert(sub.0.clone()) {
                            level.push(sub.0);
                        }
                    }
                    TreeTarget::Blob(blob) => {
                        if seen_blobs.insert(blob.0.clone()) {
                            blobs.push(blob.0);
                        }
                    }
                }
            }
            pending.extend(self.not_ours("blobs", blobs).await?);
            while pending.len() >= self.chunk {
                let chunk = pending.split_off(pending.len() - self.chunk);
                if !self.in_scope(PackMemberKind::Blob, &chunk).await? {
                    return Ok(false);
                }
            }
        }
        self.in_scope(PackMemberKind::Blob, &pending).await
    }

    /// Which of these are not here with the Org's mark, sorted.
    async fn not_ours(
        &self,
        dir: &'static str,
        hashes: Vec<String>,
    ) -> Result<Vec<String>, WsError> {
        let (dir, mark, deadline) = (
            self.state.warm_dir.join(dir),
            self.mark.clone(),
            self.deadline,
        );
        blocking(move || {
            let mut marks = mark.reader();
            let mut foreign = Vec::new();
            for hash in hashes {
                in_time(deadline)?;
                if marks.stored_by_us(&dir.join(&hash))? != Some(true) {
                    foreign.push(hash);
                }
            }
            foreign.sort_unstable();
            Ok(foreign)
        })
        .await
    }

    /// The entries of trees that are here with the Org's mark.
    async fn warm_entries(&self, trees: Vec<String>) -> Result<Vec<TreeEntry>, WsError> {
        let (dir, deadline) = (self.state.warm_dir.join("trees"), self.deadline);
        blocking(move || {
            let mut entries: Vec<TreeEntry> = Vec::new();
            for tree in trees {
                in_time(deadline)?;
                let read = std::fs::read(dir.join(&tree))
                    .and_then(|bytes| Ok(serde_json::from_slice::<Vec<TreeEntry>>(&bytes)?))
                    .map_err(|e| WsError::Backend(format!("reading the warm tree {tree}: {e}")))?;
                entries.extend(read);
            }
            Ok(entries)
        })
        .await
    }

    /// Does the pack index hold all of `hashes` in the fence's scope? Stops at
    /// the first chunk with a gap, so a root over any number of made-up hashes
    /// costs one statement.
    async fn in_scope(&mut self, kind: PackMemberKind, hashes: &[String]) -> Result<bool, WsError> {
        let dir = match kind {
            PackMemberKind::Blob => "blobs",
            PackMemberKind::Tree => "trees",
        };
        let key = fence_key(self.fence);
        for chunk in hashes.chunks(self.chunk) {
            // For this question only. Held to the end of the check, a root
            // over millions of made-up blobs would keep it while it reads the
            // warm volume, and every other restore would wait for nothing.
            let permit = self.state.restore_checks.acquire().await;
            let permit = permit.map_err(|e| WsError::Backend(e.to_string()))?;
            #[cfg(test)]
            {
                self.asked += 1;
            }
            let failed = |e| pack_rows_error("check a cache restore", e);
            let mut tx = self.state.db.begin().await.map_err(failed)?;
            // Dropping this future at the deadline does not stop the statement.
            let left = self.deadline.saturating_duration_since(Instant::now());
            sqlx::query("SELECT set_config('statement_timeout', $1, true)")
                .bind(left.as_millis().max(1).to_string())
                .execute(&mut *tx)
                .await
                .map_err(failed)?;
            let durable = durable_present_of(
                &mut *tx,
                kind,
                chunk.iter().map(String::as_str),
                DurableFor::Scoped {
                    key: &key,
                    run: &self.fence.run,
                },
            )
            .await?;
            tx.commit().await.map_err(failed)?;
            drop(permit);
            // A second look: another Org's PUT replaces the file, and puts
            // the marks back a moment later.
            let unknown = chunk
                .iter()
                .filter(|hash| !durable.contains(*hash))
                .cloned()
                .collect();
            if !self.not_ours(dir, unknown).await?.is_empty() {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Blocking work outlives the future that waits for it, so it looks at the
/// deadline itself.
fn in_time(deadline: Instant) -> Result<(), WsError> {
    if Instant::now() < deadline {
        Ok(())
    } else {
        Err(out_of_time())
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, WsError> + Send + 'static,
) -> Result<T, WsError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| WsError::Backend(format!("reading warm files: {e}")))?
}

/// The whole token's closure (git-bug 2a79b73): the required `roots` must
/// walk (an `Err` is the caller's 500, exactly as before), then each
/// `cache_roots` member is walked on its own and is LEFT OUT when it cannot
/// be, or when the token's Org did not store all of it (git-bug 0543d7c) — a
/// Cache is warm-only and lives on one replica, so a replica that does
/// not hold it would otherwise fail every required read of a Step that merely
/// declared a cache. Leaving it out only narrows the grant: that root's blobs
/// are not allowed here. It is returned in [`BlobClosure::unwalkable`] so the
/// entry can still be complete — a denial is then answered from the entry
/// instead of a walk per denied GET. If the Cache tree reaches this replica
/// while the entry lives, its blobs stay denied here until the entry is
/// rebuilt; that only narrows the grant further.
///
/// Each cache root is walked with its own visited set: a failed cache walk
/// must not mark trees seen that a later cache root still needs.
async fn walk_token_closure(
    state: &WorkspaceState,
    fence: &Fence,
    roots: Vec<String>,
    cache_roots: Vec<String>,
) -> Result<BlobClosure, String> {
    let mut blobs = walk_blob_closure(state, &roots).await?;
    let mut granted = roots;
    let mut unwalkable = Vec::new();
    for cache_root in cache_roots {
        // It logged why. Only the root itself was checked when the Cache was
        // saved, so its closure may name another Org's content.
        if !cache_root_in_scope(state, fence, &cache_root).await {
            unwalkable.push(cache_root);
            continue;
        }
        match walk_blob_closure(state, std::slice::from_ref(&cache_root)).await {
            Ok(more) => {
                blobs.extend(more);
                granted.push(cache_root);
            }
            Err(e) => {
                tracing::info!(
                cache_root = %cache_root,
                error = %e,
                "blob authz: a cache root is not walkable on this replica — left out of \
                 the grant (a cache restore here is a miss; required inputs are \
                 unaffected, git-bug 2a79b73)"
                );
                unwalkable.push(cache_root);
            }
        }
    }
    blobs.sort_unstable();
    blobs.dedup();
    Ok(BlobClosure {
        blobs: Arc::new(blobs),
        roots: granted,
        unwalkable,
    })
}

/// The walk, singleflighted per token: concurrent misses on one credential
/// share one walk; a second walk for the same token starts only after the
/// first finished (and, if cacheable, already granted).
pub(super) async fn singleflight_walk(
    state: &WorkspaceState,
    key: [u8; 32],
    claims: &WorkspaceClaims,
) -> Result<Arc<BlobClosure>, String> {
    use futures::FutureExt;

    let (walk_id, shared) = state.blob_allow.join_or_start_walk(key, || {
        let owned_state = state.clone();
        let roots = claims.roots.clone();
        let cache_roots = claims.cache_roots.clone();
        let fence = claims.fence.clone();
        async move {
            #[cfg(test)]
            {
                let gate = {
                    let mut slot = BLOB_WALK_GATE
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    match slot.take() {
                        Some(gate) if gate.run == fence.run => Some(gate),
                        other => {
                            *slot = other;
                            None
                        }
                    }
                };
                if let Some(gate) = gate {
                    let _ = gate.arrived.send(());
                    let _ = gate.proceed.await;
                }
            }
            owned_state.blob_allow.count_walk();
            walk_token_closure(&owned_state, &fence, roots, cache_roots)
                .await
                .map(Arc::new)
        }
        .boxed()
        .shared()
    });

    let result = shared.await;
    state.blob_allow.finish_walk(&key, walk_id);
    result
}

/// Authorize one blob read (GET, ranged GET, HEAD — one gate for all three,
/// amendment F7). Runs strictly AFTER [`authenticate`] (F5) and after
/// [`valid_address`] normalized `hash` to bare hex.
///
/// Browse bypasses by design: the control plane's own token is not
/// root-limited and its authorization is the API's RBAC, upstream of here —
/// exactly as for tree reads.
///
/// In `Log` mode the identical allowlist is computed — same piggyback
/// population, same fallback walk, same completeness rule — and ONLY the
/// deny site differs: a counter and a sampled warn instead of the 403
/// (amendment 8), so the flip-to-enforce criterion measures the real thing.
pub(super) async fn authorize_blob(
    state: &WorkspaceState,
    headers: &HeaderMap,
    claims: &WorkspaceClaims,
    hash: &str,
) -> Result<(), WsError> {
    let mode = state.blob_allow.mode();
    if mode == BlobAuthzMode::Off {
        return Ok(());
    }
    if matches!(claims.scope, Scope::Browse) {
        return Ok(());
    }
    let Some(key) = blob_authz_key(headers) else {
        // Unreachable behind `authenticate` (the header verified); refuse
        // fail-closed rather than allow on a state we cannot key.
        return Err(WsError::Backend(
            "blob authz: the verified token header is unreadable".into(),
        ));
    };
    let Some(blob) = hex32(hash) else {
        return Err(WsError::Backend(format!(
            "blob authz: {hash} passed valid_address but does not decode"
        )));
    };

    // Completeness is judged over EVERY claimed root, cache roots included:
    // an entry that has not seen a cache root cannot deny a blob under it.
    let claimed: Vec<String> = claims.claimed_roots().map(String::from).collect();
    match state.blob_allow.lookup(&key, &blob, &claimed, now_secs()) {
        BlobAllowVerdict::Allowed => return Ok(()),
        BlobAllowVerdict::DeniedComplete => return blob_authz_deny(state, claims, hash, mode),
        BlobAllowVerdict::Miss => {}
    }

    // Miss (or partial piggyback): ONE complete walk of the token's roots
    // claim — see the F1 keystone comment on `walk_blob_closure`.
    let closure = singleflight_walk(state, key, claims)
        .await
        .map_err(WsError::Backend)?; // F3: an incomplete REQUIRED walk is a 500.
                                     // Granted for the roots that walked — a cache root this replica could
                                     // not walk is not among them (git-bug 2a79b73), and is recorded as
                                     // unwalkable so the entry is complete and the next denial needs no walk.
    state.blob_allow.grant_with_unwalkable(
        key,
        claims.exp,
        &closure.roots,
        &closure.unwalkable,
        Arc::clone(&closure.blobs),
    );
    if closure.blobs.binary_search(&blob).is_ok() {
        Ok(())
    } else {
        blob_authz_deny(state, claims, hash, mode)
    }
}

/// The deny site (amendment 8): count by mode, warn sampled, and only
/// `Enforce` turns it into the 403 (whose body names blob + fence, F2a).
fn blob_authz_deny(
    state: &WorkspaceState,
    claims: &WorkspaceClaims,
    hash: &str,
    mode: BlobAuthzMode,
) -> Result<(), WsError> {
    let n = state.blob_allow.count_would_deny(mode);
    if n.is_multiple_of(BLOB_AUTHZ_WARN_SAMPLE) {
        tracing::warn!(
            run = %claims.fence.run,
            step = %claims.fence.step,
            attempt = %claims.fence.attempt,
            blob = %hash,
            mode = mode.as_str(),
            "workspace service: blob read outside the token's roots closure \
             (ticket 52ef3aa; sampled 1-in-{})",
            BLOB_AUTHZ_WARN_SAMPLE
        );
    }
    match mode {
        BlobAuthzMode::Enforce => Err(WsError::BlobForbidden {
            blob: hash.to_string(),
            fence: format!(
                "{}/{}/{}",
                claims.fence.run, claims.fence.step, claims.fence.attempt
            ),
        }),
        _ => Ok(()),
    }
}
