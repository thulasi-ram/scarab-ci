//! # `--role workspace` — the workspace service (ADR-0061)
//!
//! A long-lived, Scarab-operated service holding a **warm** content-addressed
//! store on a persistent volume, with the configured object store behind it as
//! the **cold** archive. It is in the *standard path* in every deployment mode —
//! dev, kind, colima, production — because two modes is two mental models and
//! the taxonomy cost is worse than the component cost.
//!
//! ## It is the same binary, and it is a different plane
//!
//! One image means server↔service version skew is structurally impossible under
//! one Helm release, and ADR-0061 books skew as a new cost. ADR-0016 already
//! decided "one converged binary, roles splittable".
//!
//! But this role is **data plane**. It:
//!
//! - **connects to the control plane's Postgres and never runs a migration**
//!   (ADR-0067 part 2). The boundary being protected is "not a system of
//!   record", not "no database": what lives in Postgres from here is derived,
//!   rebuildable rows only — drain records and write ledgers, so ANY replica
//!   can answer for a fence — while the control plane owns every table's DDL
//!   (see [`Role::needs_durable_core`](crate::base::config::Role::needs_durable_core)),
//!   so a Depot rolled ahead of it cannot half-migrate anything. The pool is
//!   built **lazily**: a database outage must not stop a Step from reading its
//!   inputs — a warm read never needs Postgres; the fence-keyed routes fail
//!   per-request instead, and a Cache restore is a miss;
//! - **decrypts nothing** — no `SecretProvider`, no KEK;
//! - **serves its own router**, not the control-plane one. In particular it has
//!   its own [`readyz`], because readiness here means *warm writable + cold
//!   reachable*, and the control plane's `/readyz` asks about the database.
//!
//! In Kubernetes, capability comes from the ServiceAccount and the mounted
//! Secrets, not from the image: the chart's workspace StatefulSet gets no
//! RoleBinding, and only the settings it reads. Its Postgres login is the
//! server's, or one of its own that the server limits to the Depot's tables
//! (git-bug 39b9c85). A query that needs another right adds it to `GRANTS` in
//! `scarab-db-postgres`; the Depot's tests run with those rights and no more.
//!
//! ## Vocabulary
//!
//! This service serves **Workspace Snapshots** — immutable, content-addressed
//! trees that flow along DAG edges and that an Attempt owns as evidence. It
//! never sees a **Workspace**, which is the mutable pod-local filesystem a Step
//! executes in and which dies with the Pod (CONTEXT.md §4.2). Every route, type
//! and log line here is about snapshots.
//!
//! ## Tree bytes are the hash preimage
//!
//! **The single most dangerous detail in the whole protocol.** A tree's hash is
//! the SHA-256 of its canonical JSON. So:
//!
//! > the client canonicalises; this service hashes the received bytes
//! > **verbatim**, stores them **verbatim**, and returns them **verbatim**.
//!
//! If this service ever re-serialised a tree before hashing or storing it, every
//! tree hash in the system would change the moment `serde_json`'s output shifted
//! by one byte and nothing would interoperate. That is why tree and blob bodies
//! move as **raw keyed bytes** — reads through [`TieredObjectStore`], the PUT
//! verbs onto the warm store alone (ADR-0064) — rather than through
//! [`Cas::put_tree`]/[`Cas::tree_entries`], which round-trip through a
//! `Vec<TreeEntry>`. (`put_tree` does *re-serialise to compare* — the
//! canonicalisation-skew check — but what it stores is the received bytes.)
//!
//! ## Authorization, stated honestly
//!
//! Every `/v1/cas/*` request needs a valid, unexpired **workspace token**
//! ([`scarab_executor_k8s::workspace_token`]). On top of that:
//!
//! - **tree reads** (`GET .../trees/{hash}` and `.../flat`) require `{hash}` to
//!   be in the token's `roots` claim, unless the token's scope is `browse`.
//!   Enforced, cheap, exact — and sufficient in practice *only because* `/flat`
//!   returns a whole subtree in one call, so a Pod never needs to walk
//!   sub-trees by hash;
//! - **blob reads** (`GET`/`HEAD`/ranged `GET .../blobs/{hash}`) are
//!   **fence-*authorized*** (ticket 52ef3aa): a fenced token may read only
//!   blobs in the closure of its own `roots` claim, checked against a
//!   per-token in-memory allowlist ([`BlobAllowlist`]) populated as a side
//!   effect of the token's authorized `/flat` and rebuilt on miss by a
//!   roots-only closure walk. Browse bypasses it (its authorization is the
//!   API's RBAC, upstream). The old justification — a blob name is 256
//!   unguessable bits — was a secrecy claim about addresses this system
//!   itself reprints (drain records, ledgers, logs, `/have` echoes); the
//!   allowlist makes confidentiality a reachability check at the door
//!   instead. `SCARAB_DEPOT_BLOB_AUTHZ` picks the mode: `enforce`, the
//!   default, answers 403; `log` does the same work, counts the read and
//!   serves it; `off` does no work;
//! - **a Cache restore** (`.../flat` of a root that only the `cache_roots`
//!   claim names) is a 404, so a miss, unless the Run's own Org stored
//!   everything under the root ([`marks`], git-bug 0543d7c). Nothing checked a
//!   Cache's children when it was saved, so a saved root could name another
//!   Org's trees and blobs. The 404 is in force whatever
//!   `SCARAB_DEPOT_BLOB_AUTHZ` says; such a root also grants no blob read,
//!   which `log` and `off` do not refuse;
//! - **`/have`** answers a fenced token about its own Org's content only;
//! - **writes** accept any valid token. Safe by construction: a
//!   content-addressed write whose hash this service verified cannot overwrite
//!   or corrupt anything. The worst case is disk consumption, which is the warm
//!   tier's bounded resource;
//!   (There used to be a fourth bullet here: the archival flush RPC, gated to
//!   [`Scope::Browse`]. ADR-0067 part 4 retired the flush — the drain's packs
//!   are the durable write, so there is no second pass left to gate.)
//!
//! Every 401 emits a `tracing::warn!` naming the run and step. The results
//! endpoint (ADR-0042) emits nothing on failure; that is a gap, not a pattern.
//!
//! ## Durability is one pass (ADR-0061 part 4, ADR-0067 part 4)
//!
//! **A drain does not report success until its snapshot is durable.** The
//! service's own disk *is* the warm tier, and ADR-0061's retention table says
//! warm promises nothing — a green Attempt whose evidence sits only in warm is
//! a durable record making a claim it cannot back.
//!
//! ADR-0067 part 4 makes the durable write **one pass, no second one**: a
//! drain's durable bytes stream into packs as they arrive, commit pack last,
//! then one index transaction with the drain record. Nothing here archives
//! asynchronously — that would make durability depend on warm — and
//! there is no deferred flush and no warm-only deployment mode: a Depot whose
//! object store cannot take the bytes fails the drain rather than succeeding
//! with a smaller promise (ADR-0067 part 1).
//!
//! (The ADR-0062 Workspace Export lifecycle — Snapshot Farms, overlay Exports
//! and their settle path — lived here until ADR-0066 cancelled lazy delivery;
//! git-bug `0ec3b39` removed it. Its overlay change-set reader, `changeset.rs`,
//! was deleted on 2026-11-01; git history keeps it.)

mod auth;
mod blob_authz;
mod blob_body;
mod blobs;
mod drain;
mod have;
mod health;
mod marks;
mod pack;
mod reclaim;
mod trees;
mod warm;

pub use drain::{DrainErrorDto, DrainErrorKind, DrainRecord};
pub use have::{HaveRequest, HaveResponse};
pub use reclaim::{reclaim_orphan_packs_once, reclaim_stale_staging_once};
pub use warm::warm_evict_once;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::DefaultBodyLimit;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;

use scarab_executor_k8s::workspace_token::{self, Fence};
use scarab_storage::tiered::{TieredCas, TieredObjectStore, WarmReadErrors};
use scarab_storage::{Cas, ObjectStore, StorageError};
use scarab_storage_s3::S3Storage;
use sha2::{Digest, Sha256};

use crate::base::config::{BlobAuthzMode, Config, Role, DEFAULT_WARM_MIN_FREE_INODES_PERCENT};

use crate::depot::bucket::open_bucket;
use crate::depot::workspaced::blob_authz::BlobAllowlist;
use crate::depot::workspaced::blobs::{get_blob, head_blob, put_blob};
use crate::depot::workspaced::drain::{get_drain, post_drain};
use crate::depot::workspaced::have::have;
use crate::depot::workspaced::health::{healthz, metrics, readyz};
use crate::depot::workspaced::marks::{probe_marks, RunOrgs};
use crate::depot::workspaced::pack::PackSession;
use crate::depot::workspaced::reclaim::{pack_reclaim_pass, sweep_residue_once};
use crate::depot::workspaced::trees::{get_flat, get_tree, put_tree};
use crate::depot::workspaced::warm::{reap_farm_residue, resolve_warm_budget, WarmLimits};

/// How many hashes one `POST /v1/cas/have` may ask about. The client chunks;
/// an uncapped batch is a trivially-mounted amplification.
///
/// `/have` says whether a known hash is stored, up to this many per request:
/// to a Step's token for its own Org's content only (git-bug 0543d7c), to
/// the control plane's browse token for everything.
const HAVE_MAX_HASHES: usize = 10_000;

/// How many questions Cache restore checks may ask the pack index at one
/// time, per replica. The pool has sqlx's default of 10 connections, and `/have` and
/// the drain records need the others.
const RESTORE_CHECKS_ASKING: usize = 4;

/// Global byte cap on the blob-authz allowlist ([`BlobAllowlist`], ticket
/// 52ef3aa): ~32 B per authorized blob, so 128 MiB holds ~80 concurrent
/// 50k-file tokens. Over it, least-recently-used entries are dropped —
/// eviction only costs the next miss a rebuild walk, never a wrong answer.
const BLOB_AUTHZ_LRU_CAP_BYTES: usize = 128 * 1024 * 1024;

/// Per-entry blob cap (ticket 52ef3aa F4): half the LRU's bytes, about two
/// million blobs, so one token's entry never takes the whole LRU from every
/// other token. A closure over it is NOT cached, and then each of its blob
/// reads walks every tree again; a fixed cap of 200,000 made a large but
/// ordinary workspace pay that on every GET. Knob-less on purpose.
const BLOB_AUTHZ_MAX_ENTRY_BLOBS: usize = BLOB_AUTHZ_LRU_CAP_BYTES / 2 / 32;

/// Sample rate for the would-deny warn (ticket 52ef3aa amendment 8): the
/// 1st, 101st, 201st… would-denied read logs; the counter
/// (`scarab_depot_blob_authz_would_deny_total`) carries the full rate.
/// Never one warn per blob — a single out-of-closure `/flat`-less fetch
/// would otherwise write tens of thousands of warn lines.
const BLOB_AUTHZ_WARN_SAMPLE: u64 = 100;

/// Ceiling on a single blob body. Matches the CAS's whole-file blob model
/// (chunking a large blob into a rolling-hash sub-tree stays deferred,
/// ADR-0029): the service must be able to hold one blob, not one workspace.
const MAX_BLOB_BYTES: usize = 2 * 1024 * 1024 * 1024;

/// Ceiling on a tree body (`PUT /v1/cas/trees/{hash}`, CodeQL #263). A tree
/// is one directory level, so the largest legitimate body is the largest
/// directory: one canonical JSON entry per name, about 130 bytes plus the
/// name (a `sha256:` address, mode and mtime). 64 MiB holds about 450,000
/// entries with 20-byte names, or about 170,000 with 255-byte names, the
/// longest a Linux file name can be. The handler holds about three copies of
/// the body (the bytes, the parsed entries and the re-serialised form it
/// compares), so sharing the 2 GiB blob limit let any token holder make a
/// replica allocate several GiB per request.
pub(crate) const MAX_TREE_BYTES: usize = 64 * 1024 * 1024;

/// Bytes of blob PUT bodies one replica holds at once: each
/// `PUT /v1/cas/blobs/{hash}` takes its `Content-Length`, capped at this,
/// before its body is read ([`blob_body::read_blob_body`]). Before it,
/// nothing limited how many 2 GiB bodies a token holder could send in
/// parallel. A body is held once: the warm write takes the handler's buffer,
/// and the pack append copies one 8 MiB part at a time.
///
/// 1 GiB is half the chart's default Depot memory limit (2Gi), which leaves
/// the other half for what the replica holds besides PUT bodies: the open
/// pack writers' parts, tree PUTs (up to [`MAX_TREE_BYTES`] about three
/// times each), the blob-authz allowlist ([`BLOB_AUTHZ_LRU_CAP_BYTES`]) and
/// buffered cold reads. One blob larger than this still fits under
/// [`MAX_BLOB_BYTES`]: it takes the whole budget and runs alone, so the
/// bound on bodies held is the larger of this and one maximum-size blob, as
/// it already was for a single PUT. It is a constant and not a knob because
/// the body limits it sits beside are constants too; the memory limit to
/// size against is `workspace.resources` in the chart.
const BLOB_PUT_BUDGET_BYTES: u32 = 1024 * 1024 * 1024;

/// How long a blob PUT waits for its share of [`BLOB_PUT_BUDGET_BYTES`]
/// before it is refused with 503. Long enough that a burst of parallel
/// uploads from one drain queues instead of failing (an in-cluster PUT of a
/// few hundred MiB takes seconds), and shorter than the smallest time a
/// client waits for response headers: 10 s for the control plane's Run file
/// store (`depot::run_files::fail_fast`, which retries a 503), 30 s for the
/// in-Pod helpers (`HttpTuning`'s default `read_idle`). reqwest's
/// `read_timeout` runs from the request's start to the response headers, so
/// the wait, the body read and the write all count against it.
const BLOB_PUT_BUDGET_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a blob PUT body may send no bytes before the request is dropped
/// with 408 and its share of the budget released ([`blob_body`]). The
/// in-Pod client's own idle bound is 30 s.
const BLOB_BODY_IDLE: std::time::Duration = std::time::Duration::from_secs(30);

/// Ceiling on a `POST /v1/cas/have` body. [`HAVE_MAX_HASHES`] addresses of
/// at most 71 bytes (`sha256:` and 64 hex digits) plus quotes and commas
/// come to about 740 KB; 2 MiB leaves room for whitespace.
const MAX_HAVE_BYTES: usize = 2 * 1024 * 1024;

/// Warm-volume reads that failed with something other than "not there".
///
/// Broken out from every other counter because it is the one that says *the
/// PersistentVolume is bad* — an `EACCES` after a remount-read-only, an `EIO` on
/// a failing disk. Before this existed, those were indistinguishable from a cache
/// miss at every content route, while `/readyz` (which write-probes) would have
/// reported the same volume unready. See [`warm_has`].
static WARM_READ_FAILED: AtomicU64 = AtomicU64::new(0);

/// Warm PUTs refused because the warm volume is out of space ([`warm_put`]).
/// Added to the tiering crate's `warm_full` count on `/metrics`: the PUT
/// routes write warm directly, not through the tiered store that counts.
static WARM_PUT_FULL: AtomicU64 = AtomicU64::new(0);

/// Pack copies that were missing or corrupt when a read wanted them; the read
/// went on to the next copy. On `/metrics`; anything above zero is lost bytes.
static PACK_COPY_BAD: AtomicU64 = AtomicU64::new(0);

/// Pack-reclaimer counters (git-bug ad79c90), exposed on `/metrics`.
/// Process-wide like [`WARM_READ_FAILED`]: the reclaimer is one loop per
/// replica and the numbers are operator evidence, not correctness state.
static PACK_RECLAIM_ROWS: AtomicU64 = AtomicU64::new(0);

static PACK_RECLAIM_PACKS: AtomicU64 = AtomicU64::new(0);

static PACK_RECLAIM_ORPHAN_OBJECTS: AtomicU64 = AtomicU64::new(0);

static PACK_RECLAIM_ORPHAN_BYTES: AtomicU64 = AtomicU64::new(0);

static PACK_RECLAIM_PASS_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// Warm-eviction evidence (git-bug cba7165), exposed on `/metrics`.
/// Process-wide like the reclaim counters: one sweep loop per replica.
/// The budget gauge holds the bound in force — the explicit env override or
/// the statvfs-90% default — and `u64::MAX` means "effectively unbounded"
/// (statvfs itself failed; the pass then only ever gauges).
static WARM_BUDGET_BYTES: AtomicU64 = AtomicU64::new(u64::MAX);

static WARM_EVICTED_BYTES_DURABLE: AtomicU64 = AtomicU64::new(0);

static WARM_EVICTED_BYTES_CACHE: AtomicU64 = AtomicU64::new(0);

static WARM_EVICTED_OBJECTS_DURABLE: AtomicU64 = AtomicU64::new(0);

static WARM_EVICTED_OBJECTS_CACHE: AtomicU64 = AtomicU64::new(0);

static WARM_EVICT_PASS_SKIPPED: AtomicU64 = AtomicU64::new(0);

/// The warm filesystem's inodes as the last sweep pass read them (git-bug
/// 6daae1d), and the floor the sweep keeps free, as a count. All 0 when
/// `statvfs` failed or the filesystem has no inode table (`f_files == 0`).
static WARM_INODES_FREE: AtomicU64 = AtomicU64::new(0);

static WARM_INODES_TOTAL: AtomicU64 = AtomicU64::new(0);

static WARM_INODES_FLOOR: AtomicU64 = AtomicU64::new(0);

/// How often the warm-tier size gauge is recomputed. Read on `/metrics` from an
/// atomic rather than measured per scrape: a warm tier is tens of thousands of
/// files, and walking it on every Prometheus scrape would make the observability
/// more expensive than the thing observed.
const WARM_SIZE_REFRESH_SECS: u64 = 60;

/// The warm tier's recency grain (git-bug cba7165): a warm HIT refreshes the
/// file's mtime to *now*, but only when the current mtime is at least this
/// old. mtime is the eviction sweep's LRU key — it is the only timestamp the
/// filesystem keeps for us across restarts, and before this a hit never moved
/// it, so "least recently used" silently meant "least recently *written*",
/// which is meaningless for immutable content (the banked 24476bc finding).
///
/// Coarse on purpose: the hit paths already `stat`, so the age check is free,
/// and the `utimensat` write amortises to at most one syscall per object per
/// grain — the 16-wide eager feed re-reading a hot workspace costs one touch
/// per file per hour, not one per read. Backfill composes with this for free:
/// it rewrites the file, and a refetch IS a use.
///
/// The honest edge: protection lapses one grain after the last WRITE or
/// touch, not the last use — a hit inside the grain does not extend it.
const WARM_TOUCH_GRAIN_SECS: u64 = 3600;

/// The eviction floor (git-bug cba7165): the sweep never unlinks a warm file
/// whose mtime is younger than this, whatever the pressure. One hour is
/// ≥ 12× the control plane's 5-minute drain clock, so everything an
/// in-flight drain PUT-seals-records sits safely inside it — without going
/// to [`FENCE_RESIDUE_TTL_SECS`] (~24h), which would starve eviction on a
/// volume hot enough to fill in a day. Under the floor, warm `put` ENOSPC
/// stays the loud failure it already is (`warm_full_total`).
const WARM_EVICT_MIN_AGE_SECS: u64 = 3600;

/// How often the residue sweep runs — expired fence rows
/// ([`sweep_fence_residue`]) and abandoned pack sessions.
///
/// Minutes rather than seconds because everything it collects is bounded by a
/// whole token lifetime ([`FENCE_RESIDUE_TTL_SECS`]), not by how promptly we
/// notice; minutes rather than hours so a leaked multipart upload's staged
/// parts are reclaimed the same day they leak, not the same week.
const RESIDUE_SWEEP_SECS: u64 = 120;

/// The stored drain record's format version (the `depot_drain_records.version`
/// column). The contract: a future reader refuses what it would mis-parse,
/// rather than guessing.
///
/// The record and each fence's **write ledger** (`depot_fence_writes`) are
/// Postgres rows, not replica-local files (ADR-0067 part 2): the control plane
/// GETs a drain record through the ClusterIP — an arbitrary replica — and
/// closure validation must see the same ledger whichever replica the trees
/// were PUT through. The rows are derived and rebuildable (losing a ledger row
/// only re-restricts reads; losing a record row costs one re-drain), which is
/// what licenses the connection at all: nothing here makes the Depot a system
/// of record.
const DRAIN_RECORD_VERSION: u32 = 1;

/// How long fence residue — a write-ledger row, a drain-record row — may sit
/// before the sweep collects it. The bound is the credential's, not a guess: no
/// workspace token outlives [`workspace_token::WORKSPACE_TOKEN_MAX_TTL_SECS`]
/// plus its grace, so a ledger row this old can never again be extended or read
/// by the fence that owns it, and a record this old belongs to an Attempt the
/// control plane long ago classified (its 5-minute drain clock is three orders
/// of magnitude shorter). Sweeping a ledger only *re-restricts* reads — the
/// safe direction.
const FENCE_RESIDUE_TTL_SECS: i64 =
    workspace_token::WORKSPACE_TOKEN_MAX_TTL_SECS + workspace_token::WORKSPACE_TOKEN_GRACE_SECS;

/// How often the pack reclaimer runs (git-bug ad79c90) — the stale-staging
/// row pass and the orphan-byte scan behind it.
///
/// Hourly, and the cadence is LOAD-BEARING for the byte half: the row pass
/// returns the pack keys it deleted as an in-memory skip set, so a pack's
/// bytes outlive its pointers by at least one full cadence. One hour is over
/// 12x the longest read a deleted row could strand — a ranged read issued
/// after `pack_copies_of` answered, plus the client's whole in-process retry
/// (`scarab-wsfetch.rs`, capped at 10 s), all bounded by the control plane's
/// 5-minute drain clock.
const PACK_RECLAIM_SWEEP_SECS: u64 = 3600;

/// How old a fence's LAST sign of life must be before its staged
/// (`NOT committed`) pack rows are reclaimed: **2 x [`FENCE_RESIDUE_TTL_SECS`]**
/// (~48h20m), measured against Postgres `now()` — one clock authority, never
/// a replica's.
///
/// The derivation (git-bug ad79c90): staging happens only under a live fence
/// token, and no token outlives [`FENCE_RESIDUE_TTL_SECS`]. A retry is a NEW
/// attempt and a NEW fence; only a crash-resume re-drive reuses one, and it
/// is launchable only within the attempt deadline — one more token. So the
/// last legitimate touch is at most 2 TTLs after the last sign of life, and
/// any live drain refreshes that sign (a re-driven drain re-PUTs every
/// closure tree, and `ledger_append` refreshes `written_at` on conflict).
///
/// The KNOWN case that exceeds this bound: a Step whose `timeout:` is over
/// 24 hours, crash-resumed near its deadline — the resumed drain's staging
/// can be older than 2 TTLs while the drain is still legitimate. The cost is
/// a 422 "drain state lost — re-drive" (the post-drain gate asks for the
/// rows before its transaction, and the claim inside it) = a re-upload, NEVER silent loss; silent
/// loss needs bytes gone while rows survive, which pointers-before-bytes
/// forbids. That is why this bound stays a constant derived from the
/// credential's TTL and is NEVER fed from per-step timeout config — a
/// config-fed bound would turn a tuning mistake into a correctness lever.
const PACK_RECLAIM_STALE_SECS: i64 = 2 * FENCE_RESIDUE_TTL_SECS;

/// The advisory-lock key serialising the pack reclaimer across replicas —
/// and, since git-bug 6499fb1, the control plane's committed-fence expiry
/// pass (`crate::depot::depot_expiry`), which takes the SAME key so the two
/// pack-deleting passes never overlap. Economy only, never correctness:
/// every delete below is idempotent and row-guarded, so two replicas racing
/// a pass would merely duplicate work (and S3 LISTs). `pg_try_advisory_lock`
/// on a dedicated pooled connection; a replica that loses the race simply
/// skips its pass.
pub(crate) const PACK_RECLAIM_ADVISORY_LOCK: i64 = 0x5cab_ad79_c90;

/// How long an OPEN pack writer may sit idle before the linger ticker seals
/// and stages it (git-bug afb13c2). The tail-pack visibility bound for a
/// scattered drain: a replica that received PUTs but will never see the POST
/// makes its tail durable-index-visible this soon after the last append, and
/// the client's in-process record retry is sized against it (>= 3x). Two
/// seconds: long enough that one drain's 16-wide PUT bursts do not shear
/// into per-burst packs, short enough that the retry converges fast.
const PACK_IDLE_LINGER: std::time::Duration = std::time::Duration::from_secs(2);

/// The machine-readable `code` of the durable-presence gate's 422 (git-bug
/// afb13c2) — the ONE refusal a drain client may retry in-process, because it
/// names a timing condition (another replica's tail pack inside its linger
/// window), not a contract violation. Closure/ledger 422s stay prose-only on
/// purpose: retrying those cannot help. Mirrored verbatim in
/// `scarab-workspace-client` (`DRAIN_STATE_INCOMPLETE_CODE`).
const DRAIN_STATE_INCOMPLETE_CODE: &str = "drain_state_incomplete";

/// The request header labelling a CAS PUT's durability (ADR-0067 part 6):
/// `durable` (streamed into the fence's pack) or `cache-only` (warm only,
/// unpromised and evictable). **Absent defaults by fence** (see
/// [`durability_of`]): a FENCED absent-header PUT is durable — an old
/// `scarab-wsfetch` image sends no label, and defaulting the other way would
/// silently demote its whole drain to a promise nothing keeps — while a
/// FENCELESS absent-header PUT is cache-only, because without a fence there
/// is no pack and nothing here could ever keep a durable promise (an old
/// control-plane binary's warm-cache leg keeps working, on the promise it
/// always actually had).
const DURABILITY_HEADER: &str = "x-scarab-durability";

/// Where one body pack rolls over to the next (ADR-0067 part 7: size-capped,
/// always closed at the drain boundary). 64 MiB: large enough that a typical
/// drain is one or two packs (one PUT-equivalent each), small enough that
/// reading three files out of a pack is never a multi-gigabyte range's
/// neighbourhood. A member LARGER than the cap gets its own single-member
/// pack — there is deliberately no loose-durable side channel, so pack
/// footers alone describe everything durable the bucket holds.
const PACK_SIZE_CAP_BYTES: u64 = 64 * 1024 * 1024;

/// Everything the service handlers need. Cheap to clone (all `Arc`).
#[derive(Clone)]
struct WorkspaceState {
    /// Warm-then-cold, for the tree walks `/flat` needs — the holder of the
    /// two tiers as one thing, so the read path cannot disagree about which
    /// disk is which. The PUT verbs do not write through it (warm plus the
    /// fence's pack, ADR-0067 part 4).
    cas: Arc<TieredCas>,
    /// Warm-then-cold **raw keyed bytes** — the verbatim path, for **reads**:
    /// a warm miss falls through to cold and backfills. The PUT verbs do not
    /// write through it (warm plus the fence's pack, ADR-0067 part 4). See the
    /// module docs on why this is not `Cas`.
    objects: Arc<TieredObjectStore>,
    /// The warm tier alone: the readiness write probe. Concrete rather than
    /// `dyn ObjectStore` for the same reason `cold` is.
    warm: Arc<S3Storage>,
    /// The cold tier alone: the readiness reachability probe, and **where the
    /// packs land** ([`S3Storage::open_pack`]). Same reason it is concrete.
    cold: Arc<S3Storage>,
    /// The warm volume's root on disk. The service reaches it directly to
    /// stream blob bodies and to `stat` sizes — neither of which [`Cas`] can
    /// express (see [`scarab_storage::content`]).
    warm_dir: std::path::PathBuf,
    token_secret: Arc<Vec<u8>>,
    warm_used_bytes: Arc<AtomicU64>,
    /// The control plane's Postgres (ADR-0067 part 2) — for the fence rows
    /// (`depot_drain_records`, `depot_fence_writes`) and the pack index
    /// (`depot_packs`, `depot_pack_members`), all derived and rebuildable,
    /// all shared across replicas. Connected **lazily** ([`serve`]) so a
    /// database outage degrades exactly the fence-keyed routes — and turns
    /// durable-only reads into retryable 500s, never 404s — while the
    /// warm-served content path keeps answering; this role NEVER migrates.
    db: sqlx::PgPool,
    /// `fence_key → the fence's open pack session` (ADR-0067 parts 4–8): the
    /// per-drain state between "durable bytes started arriving" and "the
    /// drain record sealed them". In memory, and safely so: a restart forgets
    /// the session, the
    /// abandoned multipart uploads publish nothing, and the re-driven drain
    /// re-uploads. The outer lock is sync and never held across an `await`;
    /// each session's own lock is async because appending IS I/O.
    packs: Arc<Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<PackSession>>>>>,
    /// The per-token blob-read allowlist (ticket 52ef3aa) and its mode knob
    /// (`SCARAB_DEPOT_BLOB_AUTHZ`). Replica-local, rebuildable, never
    /// correctness state — see [`BlobAllowlist`].
    blob_allow: Arc<BlobAllowlist>,
    /// The blob PUT body budget, one permit per byte
    /// ([`BLOB_PUT_BUDGET_BYTES`], [`blob_body::read_blob_body`]). Replica-local,
    /// like the memory it bounds.
    blob_put_budget: Arc<tokio::sync::Semaphore>,
    /// The Orgs of the Runs heard from lately ([`marks`]). Replica-local: a
    /// lost entry costs one read of the Run's row.
    run_orgs: Arc<RunOrgs>,
    /// One permit per question a Cache restore check asks the pack index
    /// ([`RESTORE_CHECKS_ASKING`]).
    restore_checks: Arc<tokio::sync::Semaphore>,
}

/// Serve the workspace service. Called from the composition root **before** it
/// touches Postgres, and it never returns to it.
pub async fn serve(config: &Config) -> Result<(), Box<dyn std::error::Error>> {
    debug_assert!(matches!(config.role, Role::Workspace));
    let ws = config.workspace.as_ref().ok_or_else(|| {
        // Unreachable: the config gate refuses `--role workspace` without a
        // token secret. Belt and braces, because an open data plane is the
        // failure mode.
        "workspace service enabled without SCARAB_WORKSPACE_TOKEN_SECRET".to_string()
    })?;

    // Cold tier: exactly as the composition root builds it, so the two roles
    // cannot disagree about where the archive is — **including the in-flight limit.**
    // `with_concurrency` is not decoration here: it is how `SCARAB_CAS_CONCURRENCY`
    // reaches this role at all. Without the call the knob would be honoured in the
    // control plane (`main.rs`) and silently ignored in the Depot, which is exactly
    // the drift ADR-0048's "one documented place" rule exists to prevent.
    let cold_store = Arc::new(open_bucket(config)?);

    // Fail-closed boot (ADR-0067 part 1): the object store is a HARD
    // requirement, so prove it reachable AND writable before serving a single
    // request. This replaces the old unprobed assumption (any configured
    // bucket, existent or not, used to be taken on faith): a write, a ranged
    // read back, and a delete — the three verbs the pack path lives on. A
    // Depot that cannot do these would accept drains it can never make
    // durable, which is exactly the smaller-promise failure part 1 retires.
    boot_probe_cold(&cold_store).await.map_err(|e| {
        format!(
            "refusing to serve: the cold object store failed its boot \
             write-probe (ADR-0067 part 1 — object storage is mandatory, \
             warm-only is not a deployment mode). Fix the bucket/credentials/\
             endpoint (SCARAB_S3_*) or the local object dir and restart: {e}"
        )
    })?;

    // The control plane's Postgres, for the fence rows (ADR-0067 part 2).
    // `connect_lazy` on purpose: this role must keep serving content THROUGH a
    // database outage (a Step reading its inputs does not care that the fence
    // rows are briefly unreachable), so boot validates the URL and nothing
    // else — the fence-keyed routes fail per-request instead. And it NEVER
    // migrates: the control plane owns every table's DDL, which is the
    // deployment-ordering property the old "never connects" guard defended.
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&config.database_url)
        .map_err(|e| format!("SCARAB_DATABASE_URL does not parse: {e}"))?;
    if let Some(login) = &config.depot_database_login {
        check_login(&db, login).await?;
    }

    let (app, state) = router_and_state(
        &ws.data_dir,
        cold_store,
        ws.token_secret.clone(),
        db,
        Some(PACK_IDLE_LINGER),
        WarmLimits {
            budget_bytes: ws.warm_budget_bytes,
            min_free_inodes_percent: ws.warm_min_free_inodes_percent,
        },
        ws.blob_authz,
    )?;
    let listener = tokio::net::TcpListener::bind(&config.addr).await?;
    tracing::info!(
        addr = %config.addr,
        warm_dir = %ws.data_dir,
        blob_authz = ws.blob_authz.as_str(),
        "workspace service listening (ADR-0061 data plane; connects Postgres for the \
         fence rows, never migrates — ADR-0067 part 2; no secrets store)"
    );
    println!("workspace service listening on {}", config.addr);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    // Graceful shutdown reached: abort every open pack writer, best-effort
    // (git-bug ad79c90). A dropped multipart upload never sends its abort;
    // on real S3 the staged parts would bill until the bucket lifecycle rule
    // collects them. `try_lock` only — a session a request still holds is
    // that request's to finish, and a crash gets no courtesy pass either
    // way: the lifecycle rule (see the chart's `scarab.s3` comment) is the
    // backstop this abort merely economises.
    let sessions: Vec<Arc<tokio::sync::Mutex<PackSession>>> = {
        let map = state.packs.lock().unwrap_or_else(PoisonError::into_inner);
        map.values().cloned().collect()
    };
    for session in sessions {
        let Ok(mut guard) = session.try_lock() else {
            continue;
        };
        guard.abort_open_pack().await;
    }
    tracing::info!("workspace service shutdown complete");
    Ok(())
}

/// Refuse to serve when the database URL is not that of the Depot's own
/// `login` (git-bug 39b9c85), or Postgres does not let it in: with the
/// server's URL everything would work, and the limit would be gone without a
/// word. A database that cannot be reached is no reason to stop, as in
/// [`serve`].
async fn check_login(db: &sqlx::PgPool, login: &str) -> Result<(), String> {
    let asked = sqlx::query_scalar::<_, String>("SELECT session_user::text").fetch_one(db);
    match tokio::time::timeout(LOGIN_CHECK_TIMEOUT, asked).await {
        Ok(Ok(user)) if user == login => Ok(()),
        Ok(Ok(user)) => Err(format!(
            "refusing to serve: SCARAB_DATABASE_URL connects as {user:?}, and the Data Depot's \
             own login is {login:?} (SCARAB_DEPOT_DATABASE_LOGIN). Put a URL with that login in \
             the Secret of workspace.database.urlSecret"
        )),
        // Class 28: no such login, or a wrong password.
        Ok(Err(sqlx::Error::Database(e))) if e.code().is_some_and(|c| c.starts_with("28")) => {
            Err(format!(
                "refusing to serve: Postgres does not let the Data Depot's login {login:?} in: {e}"
            ))
        }
        Ok(Err(e)) => {
            tracing::warn!(login, error = %e, "could not check the Depot's database login");
            Ok(())
        }
        Err(_) => {
            tracing::warn!(
                login,
                "no answer from Postgres: the Depot's database login is not checked"
            );
            Ok(())
        }
    }
}

/// How long the start waits for [`check_login`].
const LOGIN_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The boot write-probe of the cold store (ADR-0067 part 1): `put`, `get_range`
/// back, `delete` — refuse to serve when any of the three fails.
///
/// A probe key per boot (never a fixed name): two replicas booting into the
/// same bucket must not race each other's probe — one's `delete` landing
/// between the other's `put` and `get_range` would refuse a perfectly healthy
/// boot. The key lives under its own `probe/` prefix so a crash between `put`
/// and `delete` leaves one orphan byte-string no content path can ever collide
/// with, not a fake object under `blobs/` or `packs/`.
///
/// Deliberately `get_range`, not plain `get`: ranged reads are the verb the
/// pack index resolves every durable miss through, and S3-compatible stores
/// exist that answer `GET` but not `Range` — a boot that only proved `get`
/// would come up green and then 500 the first warm-missed read.
async fn boot_probe_cold(cold: &S3Storage) -> Result<(), String> {
    let key = format!("probe/boot-{}", uuid::Uuid::new_v4());
    let body = b"scarab depot boot probe".to_vec();
    cold.put(&key, body.clone())
        .await
        .map_err(|e| format!("write probe (put {key}): {e}"))?;
    let read = cold
        .get_range(&key, 0, body.len() as u64)
        .await
        .map_err(|e| format!("ranged read-back (get_range {key}): {e}"))?;
    if read != body {
        return Err(format!(
            "ranged read-back (get_range {key}) returned {} bytes that do not \
             match what was written — the store is reachable but not trustworthy",
            read.len()
        ));
    }
    cold.delete(&key)
        .await
        .map_err(|e| format!("probe cleanup (delete {key}): {e}"))?;
    Ok(())
}

/// The workspace service's router — **not** the control-plane router.
///
/// Public and parameterised over the two tiers so the service can be driven for
/// real over tempdirs (`crates/scarab-workspace-client/tests/`). A feature is not
/// done without an acceptance test at its own grain (ADR-0017 addendum), and the
/// grain of this feature is *the HTTP surface over a real `TieredCas`* — a test
/// that could only reach the handlers by calling them directly would be testing
/// something else.
///
/// `db` (ADR-0067 part 2) is the pool holding the fence rows — drain records
/// and write ledgers. A parameter for the same reason `cold` is: [`serve`] builds
/// it from the validated config (lazily), and the acceptance tests hand in a
/// pool over a real, migrated throwaway database — two routers over two warm
/// tempdirs sharing one pool IS the replicaCount > 1 test.
pub fn router(
    warm_dir: impl AsRef<std::path::Path>,
    cold: Arc<S3Storage>,
    token_secret: Vec<u8>,
    db: sqlx::PgPool,
) -> Result<Router, StorageError> {
    router_with_pack_linger(warm_dir, cold, token_secret, db, Some(PACK_IDLE_LINGER))
}

/// [`router`] with the idle-pack linger injectable (git-bug afb13c2) — for
/// the acceptance tests: `None` disables the ticker (the per-pack ordering
/// test must hold a tail pack open), a short `Some` lets the cross-replica
/// scatter test converge without waiting out the production two seconds.
pub fn router_with_pack_linger(
    warm_dir: impl AsRef<std::path::Path>,
    cold: Arc<S3Storage>,
    token_secret: Vec<u8>,
    db: sqlx::PgPool,
    pack_linger: Option<std::time::Duration>,
) -> Result<Router, StorageError> {
    // The acceptance tests get the production DEFAULT mode (`enforce`, ticket
    // 52ef3aa) — the in-file tests that exercise `log`/`off` flip the live
    // state's knob instead of a second constructor.
    router_and_state(
        warm_dir,
        cold,
        token_secret,
        db,
        pack_linger,
        WarmLimits {
            budget_bytes: None,
            min_free_inodes_percent: DEFAULT_WARM_MIN_FREE_INODES_PERCENT,
        },
        BlobAuthzMode::default(),
    )
    .map(|(router, _)| router)
}

/// [`router_with_pack_linger`], also handing back the state — for [`serve`],
/// whose graceful-shutdown path aborts every open pack writer (git-bug
/// ad79c90: a dropped multipart upload never sends its abort, and on real S3
/// the staged parts bill until the bucket lifecycle rule collects them).
fn router_and_state(
    warm_dir: impl AsRef<std::path::Path>,
    cold: Arc<S3Storage>,
    token_secret: Vec<u8>,
    db: sqlx::PgPool,
    pack_linger: Option<std::time::Duration>,
    warm_limits: WarmLimits,
    blob_authz: BlobAuthzMode,
) -> Result<(Router, WorkspaceState), StorageError> {
    let warm_dir = warm_dir.as_ref().to_path_buf();
    let state = open_state(&warm_dir, cold, token_secret, db)?;
    state.blob_allow.set_mode(blob_authz);

    // The warm-tier size gauge + LRU sweep (git-bug cba7165; ADR-0066 §4 in
    // its post-0067 form). One walk per cadence answers the gauge AND, over
    // the byte budget or under the inode floor (git-bug 6daae1d), evicts to
    // the low-water mark — committed-durable content first (free: the packs
    // serve it back), cache-only second (licensed loss). A budget of `None`
    // = the statvfs-90% default ([`resolve_warm_budget`]).
    {
        let state = state.clone();
        let budget = resolve_warm_budget(&warm_dir, warm_limits.budget_bytes);
        WARM_BUDGET_BYTES.store(budget, Ordering::Relaxed);
        tokio::spawn(async move {
            loop {
                if let Some(used) = warm_evict_once(
                    &state.warm_dir,
                    &state.db,
                    budget,
                    warm_limits.min_free_inodes_percent,
                    std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
                    in_flight_objects(
                        &state,
                        std::time::Duration::from_secs(WARM_EVICT_MIN_AGE_SECS),
                    ),
                )
                .await
                {
                    state.warm_used_bytes.store(used, Ordering::Relaxed);
                }
                tokio::time::sleep(std::time::Duration::from_secs(WARM_SIZE_REFRESH_SECS)).await;
            }
        });
    }

    // The residue sweep. Same shape as the gauge loop above — a
    // `tokio::spawn` that never returns — and work-first rather than
    // sleep-first on purpose: fence rows and pack sessions may have outlived
    // the last process, and nothing else will ever collect them.
    {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                sweep_residue_once(&state).await;
                tokio::time::sleep(std::time::Duration::from_secs(RESIDUE_SWEEP_SECS)).await;
            }
        });
    }

    // The pack reclaimer (git-bug ad79c90), on its own slow cadence beside
    // the residue sweep: stale STAGED pack rows, then the orphan bytes behind
    // them. Work-first for the same reason as the sweep — the staging it
    // collects belongs to drains that died before the last restart, and
    // nothing else will ever collect it.
    {
        let state = state.clone();
        tokio::spawn(async move {
            // The first-seen-rowless map is per replica and per PROCESS —
            // a restart forgets it, which only lengthens the byte grace.
            let mut pending_rowless: HashSet<String> = HashSet::new();
            loop {
                pack_reclaim_pass(&state, &mut pending_rowless).await;
                tokio::time::sleep(std::time::Duration::from_secs(PACK_RECLAIM_SWEEP_SECS)).await;
            }
        });
    }

    // The idle-pack linger ticker (git-bug afb13c2), on its own fast cadence
    // beside the sweep above: an open pack writer idle past the linger is
    // sealed-and-staged, so a replica that received a scattered drain's PUTs
    // — and will never receive its POST — publishes its tail pack into the
    // shared index without any cross-replica signalling. Sleep-first: at
    // boot there is nothing to seal.
    if let Some(linger) = pack_linger {
        let state = state.clone();
        tokio::spawn(async move {
            let cadence = std::cmp::max(linger / 4, std::time::Duration::from_millis(100));
            loop {
                tokio::time::sleep(cadence).await;
                seal_idle_packs_once(&state, linger).await;
            }
        });
    }

    Ok((build_router(state.clone()), state))
}

/// One pass of the linger ticker: seal-and-stage every open pack writer idle
/// past `linger`. The same collect-Arcs → `try_lock` → check-under-guard
/// shape as the abandoned-session sweep in [`sweep_residue_once`], and the
/// same skip rules: a locked session is in active use, a tombstoned one is
/// the sweep's (git-bug 022aec8). A seal failure discarded the writer and
/// forgot its members ([`PackSession::seal_open`]), so retried PUTs re-pack
/// them — logged, never fatal.
async fn seal_idle_packs_once(state: &WorkspaceState, linger: std::time::Duration) {
    let sessions: Vec<(String, Arc<tokio::sync::Mutex<PackSession>>)> = {
        let map = state.packs.lock().unwrap_or_else(PoisonError::into_inner);
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let cutoff_ms = now_ms() - i64::try_from(linger.as_millis()).unwrap_or(i64::MAX);
    for (key, session) in sessions {
        let Ok(mut guard) = session.try_lock() else {
            continue;
        };
        if guard.aborted || guard.open.is_none() || guard.last_touched_ms > cutoff_ms {
            continue;
        }
        if let Err(e) = guard.seal_open().await {
            tracing::warn!(
                fence_key = %key,
                error = %e,
                "idle-seal of an open pack failed — the writer was discarded, its members \
                 forgotten, so retried PUTs re-pack them"
            );
        }
    }
}

/// Everything [`router`] needs, built once — and **the only constructor**, so the
/// tests below get the same wiring the binary does rather than a plausible-looking
/// second copy of it.
fn open_state(
    warm_dir: &std::path::Path,
    cold: Arc<S3Storage>,
    token_secret: Vec<u8>,
    db: sqlx::PgPool,
) -> Result<WorkspaceState, StorageError> {
    // Warm tier: a local-filesystem `Cas` over the persistent volume. NO new
    // adapter is needed for this — `S3Storage::local` is already a local
    // filesystem store behind the same two ports.
    let warm_store = Arc::new(S3Storage::local(warm_dir)?);

    // One-shot: reap the dead Snapshot Farm root an upgraded volume may still
    // carry (cba7165 A4). Here rather than in the loops, because this is the
    // one constructor — the binary and the tests boot the same way.
    reap_farm_residue(warm_dir);
    probe_marks(warm_dir);

    let warm_cas: Arc<dyn Cas> = warm_store.clone();
    let cold_cas: Arc<dyn Cas> = cold.clone();
    let warm_objects: Arc<dyn ObjectStore> = warm_store.clone();
    let cold_objects: Arc<dyn ObjectStore> = cold.clone();

    Ok(WorkspaceState {
        // The tiered READ handles: a warm miss falls through to cold —
        // loose legacy objects and pack ranges alike — and backfills.
        cas: Arc::new(TieredCas::new(
            warm_cas,
            cold_cas,
            WarmReadErrors::Propagate,
        )),
        objects: Arc::new(TieredObjectStore::new(warm_objects, cold_objects)),
        warm: warm_store,
        cold,
        warm_dir: warm_dir.to_path_buf(),
        token_secret: Arc::new(token_secret),
        warm_used_bytes: Arc::new(AtomicU64::new(0)),
        db,
        packs: Arc::new(Mutex::new(BTreeMap::new())),
        // The shipped default (ticket 52ef3aa). `serve` overrides it from
        // `SCARAB_DEPOT_BLOB_AUTHZ` via `router_and_state`; tests flip it
        // through `set_mode`.
        blob_allow: Arc::new(BlobAllowlist::new(BlobAuthzMode::default())),
        blob_put_budget: Arc::new(tokio::sync::Semaphore::new(BLOB_PUT_BUDGET_BYTES as usize)),
        run_orgs: Arc::new(RunOrgs::default()),
        restore_checks: Arc::new(tokio::sync::Semaphore::new(RESTORE_CHECKS_ASKING)),
    })
}

fn build_router(state: WorkspaceState) -> Router {
    let cas = Router::new()
        // A blob body is a whole file (ADR-0029), up to `MAX_BLOB_BYTES`. The
        // PUT handler reads its raw body itself and enforces that limit
        // (`blob_body`), so the route has no `DefaultBodyLimit`: that layer
        // binds only the `Bytes`/`Json` extractors. Trees and `/have` get
        // their own, much smaller limits: see their constants.
        .route(
            "/v1/cas/blobs/{hash}",
            get(get_blob).head(head_blob).put(put_blob),
        )
        .route(
            "/v1/cas/trees/{hash}",
            get(get_tree)
                .put(put_tree)
                .layer(DefaultBodyLimit::max(MAX_TREE_BYTES)),
        )
        .route("/v1/cas/trees/{hash}/flat", get(get_flat))
        .route(
            "/v1/cas/have",
            post(have).layer(DefaultBodyLimit::max(MAX_HAVE_BYTES)),
        );

    // The drain rendezvous (git-bug `212bb13`): the in-Pod drain POSTs its record
    // with its own fence-claimed token, the control plane GETs it with Browse.
    // The fence in the record's address comes from the *claims* on the POST —
    // there is no path or body fence to mismatch. The GET addresses the record
    // by its FENCE KEY, never by `{run}/{step}/{attempt}` path segments: a step
    // id may contain `/` (invoke-namespaced steps are `{prefix}/{id}`), which no
    // segment-per-field route can ever match.
    let drains = Router::new()
        .route("/v1/drains", post(post_drain))
        .route("/v1/drains/{fence_key}", get(get_drain));

    Router::new()
        .merge(cas)
        .merge(drains)
        // Unauthenticated, exactly like the control plane's: a probe that needs
        // a credential cannot report the credential being wrong.
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .with_state(state)
}

/// Resolves on SIGTERM (k8s rollout) or ctrl-c (dev).
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        sig.recv().await;
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("workspace service: shutdown signal received — draining");
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// One error type for the whole surface, so every handler's failure mapping is
/// in one readable place.
#[derive(Debug)]
enum WsError {
    /// No token, a bad MAC, or an expired one. Always 401 to the caller, with
    /// no detail: which check failed goes to the log, never to the wire.
    Unauthorized,
    /// A valid token that does not name this snapshot root.
    Forbidden,
    /// A valid fenced token whose roots closure does not reach this blob
    /// (ticket 52ef3aa, enforce mode). Carries the blob and the fence so the
    /// 403 body is actionable at the client's exit-3 stderr (amendment F2a) —
    /// naming them discloses nothing the caller did not already present.
    BlobForbidden {
        blob: String,
        fence: String,
    },
    /// A valid token whose **scope** may not drive this operation. Distinct from
    /// [`Forbidden`](WsError::Forbidden) because the refusal is about what kind of
    /// caller this is, not which snapshot it asked for. Its users today: the
    /// drain-record GET (`require_browse` — a control-plane operation a fenced
    /// Step token must not drive), and the drain-record POST's inverse gate
    /// (posted only under a fence-claimed token — a Browse token reads records,
    /// it does not write them).
    ScopeForbidden(&'static str),
    NotFound,
    /// The client sent a hash that does not match the bytes, an unparseable
    /// body, or too many hashes.
    BadRequest(String),
    /// A warm write failed because the warm volume is out of space or inodes
    /// (`ENOSPC`/`EDQUOT`, git-bug 6daae1d). 507, not the generic 500, so a
    /// drain can tell the Step's Attempt that the Depot is full.
    WarmFull,
    /// A blob PUT waited [`BLOB_PUT_BUDGET_WAIT`] and the replica's PUT body
    /// budget stayed full. 503 with `Retry-After`: the clients retry it.
    Busy,
    /// A blob PUT with no length: no exact body size and no `Content-Length`.
    LengthRequired,
    /// A blob PUT whose length is over `MAX_BLOB_BYTES`.
    PayloadTooLarge,
    /// A blob PUT body that stopped arriving ([`BLOB_BODY_IDLE`]) or took
    /// longer than its length allows.
    BodyTimeout,
    /// Postgres ended this transaction to break a deadlock (`40P01`). Nothing
    /// of it was written, so its caller may run it again; 500 when it does not.
    Deadlock(String),
    Backend(String),
}

impl IntoResponse for WsError {
    fn into_response(self) -> Response {
        match self {
            WsError::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized").into_response(),
            WsError::Forbidden => (
                StatusCode::FORBIDDEN,
                "this token does not name that snapshot root",
            )
                .into_response(),
            WsError::BlobForbidden { blob, fence } => (
                StatusCode::FORBIDDEN,
                format!(
                    "this token's roots do not reach blob {blob} (fence {fence}) — \
                     a Step reads only the blob closure of its declared workspace \
                     inputs (ticket 52ef3aa)"
                ),
            )
                .into_response(),
            WsError::ScopeForbidden(m) => (StatusCode::FORBIDDEN, m).into_response(),
            WsError::NotFound => (StatusCode::NOT_FOUND, "not found").into_response(),
            WsError::BadRequest(m) => (StatusCode::BAD_REQUEST, m).into_response(),
            WsError::WarmFull => (
                StatusCode::INSUFFICIENT_STORAGE,
                "the Data Depot's warm tier is out of space (no space left on device); \
                 see the Depot's log and the scarab_workspace_warm_* metrics",
            )
                .into_response(),
            WsError::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                [(axum::http::header::RETRY_AFTER, "5")],
                "the Data Depot is holding as many upload bodies as its memory budget \
                 allows; retry shortly",
            )
                .into_response(),
            // The body is not read to its end (see `blob_body`), so the
            // connection closes after the answer rather than being reused.
            WsError::LengthRequired => (
                StatusCode::LENGTH_REQUIRED,
                [(axum::http::header::CONNECTION, "close")],
                "a blob PUT must carry a Content-Length; a scarab-wsfetch image older \
                 than 0.25.0 sends none on one of its PUTs: use the wsfetch image that \
                 matches the server",
            )
                .into_response(),
            WsError::PayloadTooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("a blob body may hold at most {MAX_BLOB_BYTES} bytes"),
            )
                .into_response(),
            WsError::BodyTimeout => (
                StatusCode::REQUEST_TIMEOUT,
                "the blob body stopped arriving or arrived too slowly",
            )
                .into_response(),
            WsError::Deadlock(m) | WsError::Backend(m) => {
                tracing::error!(error = %m, "workspace service backend error");
                (StatusCode::INTERNAL_SERVER_ERROR, "storage backend error").into_response()
            }
        }
    }
}

impl From<StorageError> for WsError {
    fn from(e: StorageError) -> Self {
        match e {
            StorageError::NotFound => WsError::NotFound,
            other => WsError::Backend(other.to_string()),
        }
    }
}

/// Whether a rate-limited event may fire now: true at most once per
/// `every_secs`, recording the time in `last` (unix seconds).
pub(super) fn rate_limited(last: &AtomicU64, every_secs: u64) -> bool {
    let now = u64::try_from(now_secs()).unwrap_or(0);
    let prev = last.load(Ordering::Relaxed);
    (prev == 0 || now.saturating_sub(prev) >= every_secs)
        && last
            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

/// The bare hex of every object held by a pack session that appended within
/// `active_within`: the drains in progress on this replica. The warm sweep
/// never unlinks these, so a drain longer than the eviction floor does not
/// lose its own objects before its record (git-bug 6daae1d review). A
/// session idle longer than that belongs to a drain that stopped (a killed
/// Pod, a cancelled Run): its objects get no protection, or a flood of
/// never-recorded objects would hold the volume full until the residue
/// sweep aborts the session a day later.
async fn in_flight_objects(
    state: &WorkspaceState,
    active_within: std::time::Duration,
) -> HashSet<String> {
    let cutoff_ms =
        now_ms().saturating_sub(i64::try_from(active_within.as_millis()).unwrap_or(i64::MAX));
    let sessions: Vec<Arc<tokio::sync::Mutex<PackSession>>> = {
        let map = state.packs.lock().unwrap_or_else(PoisonError::into_inner);
        map.values().cloned().collect()
    };
    let mut held = HashSet::new();
    for session in sessions {
        // A session held through a slow upload must not stall the sweep:
        // past a few seconds its objects go unprotected for this pass, as
        // they were before the in-flight rule.
        let Ok(session) =
            tokio::time::timeout(std::time::Duration::from_secs(5), session.lock()).await
        else {
            continue;
        };
        if session.last_touched_ms < cutoff_ms {
            continue;
        }
        held.extend(session.held_objects().map(str::to_string));
    }
    held
}

/// Write a content object to the warm tier, for the PUT routes. A write that
/// failed for lack of space (`ENOSPC`, `EDQUOT`) is [`WsError::WarmFull`],
/// logged at ERROR with the warm directory and counted on
/// `scarab_workspace_warm_full_total`: before git-bug 6daae1d it was a bare
/// 500, and the Step's Attempt blamed a lost egress sidecar.
async fn warm_put(state: &WorkspaceState, key: &str, bytes: Vec<u8>) -> Result<(), WsError> {
    match state.warm.put(key, bytes).await {
        Ok(()) => Ok(()),
        Err(e) if scarab_storage::tiered::is_out_of_space(&e) => {
            WARM_PUT_FULL.fetch_add(1, Ordering::Relaxed);
            tracing::error!(
                warm_dir = %state.warm_dir.display(),
                key,
                error = %e,
                "warm tier out of space (ENOSPC/EDQUOT): the write is refused with 507 and \
                 the Step's drain fails. Check free bytes AND free inodes on the warm \
                 volume (scarab_workspace_warm_used_bytes, scarab_workspace_warm_inodes_free); \
                 lower workspace.warmBudgetBytes or grow the volume"
            );
            Err(WsError::WarmFull)
        }
        Err(e) => Err(e.into()),
    }
}

// ---------------------------------------------------------------------------
// The clock
// ---------------------------------------------------------------------------

/// Unix seconds now.
///
/// **This role has no `Clock` port** (see the module docs), and every expiry it
/// enforces — the workspace token's — is an absolute unix
/// second computed elsewhere and *checked* here. So the clock reading is not injected
/// from the wire and must not be: a caller that could name `now` could name one before
/// its own credential expired.
///
/// That is also why nothing here needs a clock seam to be testable. Expiry is asserted
/// by choosing an `exp` in the past, not by moving the clock.
fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Unix milliseconds now — the grain the pack linger's idle clock is in
/// ([`PackSession::last_touched_ms`], [`seal_idle_packs_once`]).
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// One fence as one safe path segment: SHA-256 over a length-prefixed encoding,
/// lowercase hex.
/// Length prefixes, not separators: no `{run, step, attempt}` an adapter can
/// mint may collide with or escape into another's key.
///
/// Delegates to [`scarab_workspace_client::drain_fence_key`] — the SAME bytes
/// the control plane hashes to address `GET /v1/drains/{fence_key}` — so the
/// record's storage key and its lookup key are one function, not two copies.
fn fence_key(fence: &Fence) -> String {
    scarab_workspace_client::drain_fence_key(&fence.run, &fence.step, &fence.attempt)
}

/// The content address of `data`: its SHA-256, lowercase hex.
///
/// Duplicated from the `scarab-storage-s3` adapter's private helper on purpose —
/// exporting it would make the *digest choice* part of the adapter's public API,
/// and this service must be able to reject a mismatched PUT without depending on
/// which backend happens to be wired. The two must agree, and
/// `crates/scarab-workspace-client/tests/service_roundtrip.rs` fails loudly if
/// they ever stop agreeing.
fn hash_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

// ---------------------------------------------------------------------------
// Warm-tier paths and store errors
// ---------------------------------------------------------------------------

fn warm_blob_path(state: &WorkspaceState, hash: &str) -> std::path::PathBuf {
    state.warm_dir.join("blobs").join(hash)
}

fn warm_tree_path(state: &WorkspaceState, hash: &str) -> std::path::PathBuf {
    state.warm_dir.join("trees").join(hash)
}

/// Does the warm volume hold this object?
///
/// **`Ok(false)` means "not there"; an `Err` means the volume could not answer.**
/// The two must not be conflated, and conflating them is exactly what
/// `metadata(..).is_ok()` does: an `EACCES` on a remounted-read-only volume, an
/// `EIO` on a failing disk and a genuine miss all collapse into `false`. That is
/// asymmetric with [`readyz`], which deliberately *write*-probes in order to
/// catch precisely those two failures — a service whose volume has gone bad would
/// report itself unready while every content route quietly claimed the volume was
/// merely empty.
///
/// Downstream of this the answers are: a miss falls through to cold (slower,
/// never wrong), and a broken volume is a `500` the client will retry.
async fn warm_has(path: &std::path::Path) -> Result<bool, WsError> {
    match tokio::fs::metadata(path).await {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(warm_volume_error("stat", path, e)),
    }
}

/// Fire-and-forget touch-on-read (git-bug cba7165): refresh a warm hit's
/// mtime — the eviction sweep's LRU key — at most once per
/// [`WARM_TOUCH_GRAIN_SECS`].
///
/// `known_mtime` is the hit path's already-paid `stat` answer, when it has
/// one: a hit younger than the grain returns without spawning anything, which
/// is what keeps the hot path at zero added syscalls. Callers that hold no
/// metadata (`get_tree`'s `warm.get`) pass `None` and the age check moves
/// into the blocking task with the write — so the zero-added-syscall claim
/// is blob-only; a tree hit pays one off-path `lstat` per read.
///
/// Fire-and-forget because recency is advice, never correctness: the read was
/// already served off the open handle, and the worst a lost touch costs is an
/// earlier (still safe) eviction. In particular `ENOENT` — the sweep
/// unlinking this very file between the read and the touch — is swallowed in
/// [`touch_if_stale`], not surfaced.
fn touch_warm_read(path: std::path::PathBuf, known_mtime: Option<std::time::SystemTime>) {
    let grain = std::time::Duration::from_secs(WARM_TOUCH_GRAIN_SECS);
    if let Some(mtime) = known_mtime {
        match std::time::SystemTime::now().duration_since(mtime) {
            Ok(age) if age >= grain => {}
            // Within the grain — or an mtime in the future (clock skew), which
            // the sweep reads as recent, the safe direction. No task, no write.
            _ => return,
        }
    }
    tokio::task::spawn_blocking(move || {
        touch_if_stale(&path, grain);
    });
}

/// Blocking half of [`touch_warm_read`]: re-check the age on the path itself,
/// then bump. Returns whether it wrote — the tests' observable.
///
/// Every error is swallowed by design: a missing file was just evicted (the
/// read it belonged to was already answered), and a volume that cannot
/// `utimensat` still serves reads — the content routes' own error handling is
/// where a broken volume gets loud ([`warm_volume_error`]), not here.
fn touch_if_stale(path: &std::path::Path, grain: std::time::Duration) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    match std::time::SystemTime::now().duration_since(mtime) {
        Ok(age) if age >= grain => {}
        _ => return false,
    }
    filetime::set_file_mtime(path, filetime::FileTime::now()).is_ok()
}

/// Record and log a warm-volume failure that is **not** a miss, and turn it into
/// a backend error.
///
/// A `500` rather than a fall-through to cold, matching
/// [`scarab_storage::tiered`]'s default for this composition: inside the service
/// the warm tier is its own PersistentVolume, and serving around a broken volume
/// would make it indistinguishable from an empty one — which is how a torn CAS
/// goes unnoticed for a week. A `500` is retried; the counter and the log line are
/// what an operator acts on.
/// A query against the fence rows (`depot_fence_writes`,
/// `depot_drain_records`) failed. Always a `500`, retried by the caller —
/// never a miss: an unreachable database must not read as "empty ledger"
/// (which would 422 an honest drain) or "no record" (which the control
/// plane's classifier treats as *no drain happened*). ADR-0067 part 2 accepts
/// exactly this coupling: the content path never touches Postgres, the
/// fence-keyed routes degrade with it.
fn fence_rows_error(op: &str, e: sqlx::Error) -> WsError {
    if is_deadlock(&e) {
        // Not the database's fault, and its caller may run it again.
        return WsError::Deadlock(format!("fence rows ({op}): {e}"));
    }
    tracing::warn!(
        op,
        error = %e,
        "workspace service: a fence-rows query FAILED — the control plane's Postgres is \
         unreachable or the schema is behind this binary (the Depot never migrates; \
         deploy the control plane first — ADR-0067 part 2)"
    );
    WsError::Backend(format!("fence rows ({op}): {e}"))
}

/// Whether an sqlx error is a Postgres deadlock (SQLSTATE `40P01`): the
/// transaction is gone and wrote nothing, and nothing is wrong with the
/// database.
pub(crate) fn is_deadlock(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == "40P01")
}

fn warm_volume_error(op: &str, path: &std::path::Path, e: std::io::Error) -> WsError {
    WARM_READ_FAILED.fetch_add(1, Ordering::Relaxed);
    tracing::warn!(
        op,
        path = %path.display(),
        error = %e,
        kind = ?e.kind(),
        "workspace service: the warm volume FAILED a read — this is not a cache miss \
         (ADR-0061). Check the PersistentVolume: /readyz write-probes for the same class \
         of fault."
    );
    WsError::Backend(e.to_string())
}

#[cfg(test)]
mod tests;
