//! # scarab-storage — object store + content-addressed store ports
//!
//! Pure domain crate. Two ports:
//!
//!  * [`ObjectStore`] — a flat key/value blob store (logs, artifacts).
//!  * [`Cas`] — a **per-file merkle content-addressed store** in the spirit of
//!    git / Nix / BuildKit: blobs are addressed by their content hash, and a
//!    tree (directory) is itself a hashed list of `(name -> hash)` entries.
//!    A [`Snapshot`] is the merkle root of a materialized workspace, enabling
//!    cheap dedup, incremental caching and reproducible checkouts.
//!
//! Bodies are stubs; real backends (S3, local FS…) live in adapters.

use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use read::{ChunkSource, ChunkedRead};

/// The data-plane content port (ADR-0061): byte ranges, sizes, batched
/// existence and one-call tree manifests. Additive — [`Cas`] is unchanged.
pub mod content;
/// Reading a stored value in chunks, for callers that pass the bytes on.
pub mod read;
/// Warm-then-cold tiering (ADR-0061): the workspace service's volume in front
/// of the cold object-storage archive.
pub mod tiered;

/// Content hash of a single file blob.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlobHash(pub String);

/// Content hash of a tree (directory) object.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TreeHash(pub String);

/// One stored object as seen by [`ObjectStore::list_objects`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject {
    pub key: String,
    /// Last-modified, unix-ms — what the GC grace window compares against.
    pub modified_ms: i64,
    /// Object size in bytes — observability for the reclaim passes (git-bug
    /// ad79c90); `0` where a backend cannot answer cheaply.
    pub size: u64,
}

/// The mode file-type bits that mark an entry as a symlink — `S_IFLNK`, which
/// is git's `120000`. A symlink is a [`TreeTarget::Blob`] whose *content is the
/// link target path*; the mode is what tells the two apart. Representing it this
/// way (rather than as a third [`TreeTarget`] variant) is deliberate: content
/// addressing already stores the target path perfectly well, and every consumer
/// that walks blobs — GC's mark phase, the browse API — keeps working unchanged.
pub const MODE_SYMLINK: u32 = 0o120_000;

/// The `S_IFMT` mask selecting the file-type bits out of a mode.
const MODE_TYPE_MASK: u32 = 0o170_000;

/// One entry in a tree: a name bound to either a blob or a sub-tree, plus the
/// filesystem metadata that makes a checkout faithful rather than merely
/// byte-correct.
///
/// **Why metadata belongs here and not on the blob** (ADR-0029, ADR-0061):
/// a blob is addressed by its bytes and nothing else, so identical content
/// always dedups and always transfers once, however many trees name it with
/// however many modes and timestamps. The per-*path* facts — this file is
/// executable, this file was last written at T — are properties of the entry,
/// exactly as git puts the mode in the tree entry and the content in the blob.
///
/// A tree's own hash therefore **does** move when an mtime moves. That is right
/// for an *address* — two checkouts with different timestamps are different bytes
/// on disk, and a build tool that decides what to rebuild by comparing them will
/// behave differently in each. It is **wrong for the question "did the content
/// change?"**, which is what restart invalidation asks (ADR-0027). s7 recorded
/// only the first half of that and a live cluster found the second
/// (git-bug `945b1f4`): a producer that re-runs writes identical bytes at a new
/// wall clock, so it can never reproduce its own root. Hence the second digest —
/// see [`content_identity_of`]. Both are computed over these entries; only the
/// hash is an address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeEntry {
    pub name: String,
    pub target: TreeTarget,
    /// Unix mode: permission bits, plus [`MODE_SYMLINK`] in the file-type bits
    /// when the entry is a symlink. `None` for trees written before metadata was
    /// recorded — such an entry materializes with whatever the umask gives,
    /// which is the pre-metadata behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
    /// Last-modified time, unix-ms. `None` for symlinks (there is no portable
    /// `lutimes` in `std`, so materialization cannot restore it and recording it
    /// would be a lie) and for pre-metadata trees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ms: Option<i64>,
}

impl TreeEntry {
    /// An entry with no recorded metadata — the shape every tree had before
    /// mode/mtime existed, and the right constructor for a synthetic tree.
    pub fn new(name: impl Into<String>, target: TreeTarget) -> Self {
        Self {
            name: name.into(),
            target,
            mode: None,
            mtime_ms: None,
        }
    }

    /// A symlink entry: `target` is the blob holding the *link target path*.
    pub fn symlink(name: impl Into<String>, target: BlobHash) -> Self {
        Self {
            name: name.into(),
            target: TreeTarget::Blob(target),
            mode: Some(MODE_SYMLINK),
            mtime_ms: None,
        }
    }

    /// Whether this entry is a symlink (see [`MODE_SYMLINK`]).
    pub fn is_symlink(&self) -> bool {
        matches!(self.mode, Some(m) if m & MODE_TYPE_MASK == MODE_SYMLINK)
    }

    /// The permission bits to restore, or `None` if none were recorded.
    /// A symlink has no meaningful permissions of its own.
    pub fn permissions(&self) -> Option<u32> {
        if self.is_symlink() {
            return None;
        }
        self.mode.map(|m| m & 0o7777)
    }
}

/// What a [`TreeEntry`] points at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TreeTarget {
    Blob(BlobHash),
    Tree(TreeHash),
}

/// The merkle root of a materialized workspace, plus **what** it holds.
///
/// Two coordinates, and the distinction is load-bearing (ADR-0061 s8):
///
/// - [`root`](Snapshot::root) — **where the bytes are.** The storage address:
///   the hash of the canonical tree bytes, mtimes and all. This is the one true
///   root — what [`Cas::materialize`] resolves, what GC's mark walk starts from,
///   what an Attempt records as its evidence.
/// - [`identity`](Snapshot::identity) — **what the bytes are.** The
///   [content identity](content_identity): the same merkle fold with every
///   mtime dropped. **Never an address** — nothing is stored under it and
///   nothing can be fetched by it. It exists so two snapshots can be compared
///   for *sameness of content* without their timestamps voting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub root: TreeHash,
    /// The snapshot's content identity, when the producing store computed one.
    /// `None` from a store that predates it — callers then fall back to `root`,
    /// which is the pre-identity behaviour (see [`content_identity`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<TreeHash>,
}

impl Snapshot {
    /// A snapshot with no computed identity — the shape every snapshot had
    /// before content identity existed.
    pub fn new(root: TreeHash) -> Self {
        Self {
            root,
            identity: None,
        }
    }

    /// The digest to compare two snapshots by when the question is *"is this the
    /// same content?"* — the identity if one was computed, else the root.
    ///
    /// Falling back to the root is the correct degradation, not a fudge: a
    /// snapshot whose entries record no mtimes has an identity *equal* to its
    /// root (dropping a field that is already absent changes no bytes), and a
    /// snapshot that does record them compares by root, which is what the system
    /// did before identity existed — it re-runs a dependent that might have been
    /// skipped. Wasteful, never wrong.
    pub fn comparison(&self) -> &TreeHash {
        self.identity.as_ref().unwrap_or(&self.root)
    }
}

/// A [`TreeEntry::mtime_ms`] as a [`SystemTime`] — what every checkout writer
/// hands to `futimens` when it restores an entry's recorded time. Pre-epoch
/// values are negative and go *backwards* from the epoch rather than being
/// dropped.
///
/// **Here, not in each adapter.** The unix-ms encoding is a property of
/// [`TreeEntry`], so its inverse belongs beside it: three checkout writers
/// (`scarab-storage-s3`, `scarab-workspace-client`, and the workspace service's
/// snapshot farm) each carried a byte-identical copy of this, and a `+`/`-` sign
/// slip in one of them is a silently wrong timestamp in exactly one code path.
///
/// Pure arithmetic despite the type, so it stays inside ADR-0031's I/O ban:
/// [`SystemTime::UNIX_EPOCH`] is a constant, not a clock read. *Applying* the
/// result to a file is filesystem I/O and stays in the adapters — see
/// `scarab_storage_s3::restore_dir_metadata` for the one shared statement of the
/// order those writes must happen in.
pub fn system_time_from_unix_ms(ms: i64) -> SystemTime {
    let epoch = SystemTime::UNIX_EPOCH;
    if ms >= 0 {
        epoch + Duration::from_millis(ms as u64)
    } else {
        epoch - Duration::from_millis(ms.unsigned_abs())
    }
}

/// A [`SystemTime`] as unix-ms — the **forward** direction of
/// [`system_time_from_unix_ms`], and what every snapshot writer records into a
/// [`TreeEntry::mtime_ms`]. Pre-epoch times come back negative rather than being
/// dropped; `None` only when the value does not fit an `i64` of milliseconds.
///
/// **Here, not in each adapter**, for the same reason as its inverse: this
/// arithmetic decides a snapshot *root* (a root moves when an mtime moves), and
/// three private copies — `scarab-storage-s3`, `scarab-workspace-client`, and
/// `scarab-server`'s settle path — were three chances for one of them to round
/// differently and produce a different address for identical bytes. Truncation,
/// not rounding, toward the epoch from both sides: sub-millisecond remainders
/// are discarded (`epoch + 1.5ms` → `1`, `epoch - 1.5ms` → `-1`).
///
/// Pure arithmetic despite the type, so it stays inside ADR-0031's I/O ban —
/// *reading* an mtime off a file is filesystem I/O and stays in the adapters.
pub fn unix_ms_from_system_time(t: SystemTime) -> Option<i64> {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_millis()).ok(),
        Err(before) => i64::try_from(before.duration().as_millis())
            .ok()
            .map(|ms| -ms),
    }
}

/// The SHA-256 of `data`, lowercase hex — **the** content address in this
/// system (ADR-0029). One definition, in the domain crate, because both
/// adapters need to agree on it byte for byte.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    digest_hex(Sha256::digest(data).as_slice())
}

/// [`sha256_hex`] over a reader, 64 KiB at a time — the same address, computed
/// without ever holding the content in memory. For hashing a large file inside
/// a memory-limited container (the in-Pod drain's scan): `sha256_hex` would
/// size the peak by the largest file in the tree.
pub fn sha256_hex_reader<R: std::io::Read>(reader: &mut R) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(digest_hex(hasher.finalize().as_slice()))
}

fn digest_hex(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The hash algorithm an address's tag names (ADR-0067 part 12).
///
/// One variant on purpose. The tag is what keeps the digest choice reversible
/// (ADR-0066 point 11, layer 1): a later `blake3:` address can coexist with
/// every `sha256:` one without a rewrite, but nothing commits to a second
/// algorithm before its verified-streaming story is load-bearing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgo {
    Sha256,
}

impl HashAlgo {
    /// The tag as it appears on the wire, without the `:`.
    pub fn as_str(self) -> &'static str {
        match self {
            HashAlgo::Sha256 => "sha256",
        }
    }
}

/// Split an address into its algorithm and its bare hex (ADR-0067 part 12).
///
/// Accepts both forms every reader must: tagged (`sha256:<hex>`) and legacy
/// bare hex, which is implicitly SHA-256 — the only algorithm any address ever
/// written so far was computed with. An unknown tag is refused, fail-closed: a
/// `blake3:` address must error, never be silently filed under a SHA-256 key
/// its bytes do not hash to.
///
/// This does **not** validate the hex itself — length and charset stay with
/// the caller, which already had that job for bare addresses.
pub fn parse_address(address: &str) -> Result<(HashAlgo, &str), StorageError> {
    match address.split_once(':') {
        None => Ok((HashAlgo::Sha256, address)),
        Some(("sha256", hex)) => Ok((HashAlgo::Sha256, hex)),
        Some((algo, _)) => Err(StorageError::UnknownAlgorithm(algo.to_string())),
    }
}

/// The tagged form of an address: `sha256:<hex>`.
///
/// Everything written from now on — index rows, pack footers, `/have` bodies —
/// is born tagged (ADR-0067 part 12). The tag lives only at those boundaries:
/// storage keys (`blobs/<hex>`, `trees/<hex>`) and tree-internal targets stay
/// bare, because canonical tree bytes are a frozen hash preimage.
pub fn tagged_address(algo: HashAlgo, hex: &str) -> String {
    format!("{}:{hex}", algo.as_str())
}

/// The canonical byte form of a tree — **the hash preimage**: entries sorted by
/// name, then compact `serde_json`. Structurally identical trees therefore share
/// a hash (and thus dedup) regardless of insertion order.
///
/// **Do not change the ordering or the serialisation.** Every tree hash ever
/// stored was computed over exactly these bytes; a change orphans every stored
/// snapshot at once. `scarab-storage-s3/tests/hashing.rs` pins the result
/// against independently-derived literals.
///
/// # The evolution rule, and it is load-bearing
///
/// The tree format may only evolve by **additive `Option` fields** carrying
/// `#[serde(default, skip_serializing_if = "Option::is_none")]` — the shape
/// `mode` and `mtime_ms` already have on [`TreeEntry`]. The Data Depot's
/// `PUT /v1/cas/trees` refuses any body that does not survive
/// parse → re-serialise **byte-identically** through *its* linked copy of this
/// function (the cross-binary canonicalisation-skew tripwire, ADR-0061 s8).
/// Additive-`Option`-with-skip is exactly what keeps that round trip
/// byte-identical across one version of skew: an old client's body simply lacks
/// the new field, the new Depot parses it as `None` and skips it on the way
/// back out, and the bytes match. A non-additive change — a required field, a
/// renamed one, a default that serialises — makes mid-rollout PUTs fail with a
/// `400` **by design**: fail-closed at the door beats two binaries silently
/// filing one tree under two addresses.
pub fn canonical_tree_bytes(mut entries: Vec<TreeEntry>) -> Result<Vec<u8>, StorageError> {
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    serde_json::to_vec(&entries).map_err(|e| StorageError::Backend(e.to_string()))
}

/// The canonical bytes of a tree and the [`TreeHash`] they address.
pub fn canonical_tree(entries: Vec<TreeEntry>) -> Result<(TreeHash, Vec<u8>), StorageError> {
    let bytes = canonical_tree_bytes(entries)?;
    Ok((TreeHash(sha256_hex(&bytes)), bytes))
}

/// The **content identity** of one tree level: the canonical form with every
/// `mtime_ms` dropped.
///
/// # Why this exists (ADR-0061 s8, git-bug `945b1f4`)
///
/// A tree's *hash* moves with its files' mtimes, because the mtimes are in the
/// preimage — deliberately, so a checkout is restored faithfully. The
/// consequence, found on a live cluster rather than reasoned about: **a producer
/// that re-runs can never reproduce its own root**, because it writes the same
/// bytes at a new wall-clock time. That killed [0027](../../../docs/adr/0027-restart-semantics.md)'s
/// skip-if-unchanged, which asks a question the root cannot answer: *did the
/// content change?*
///
/// So there are two digests over one tree, and only one of them is an address:
///
/// | | covers | is an address? | answers |
/// |---|---|---|---|
/// | tree hash | names, targets, modes, **mtimes** | **yes** — `trees/<hash>` | "where are these exact bytes, with these exact timestamps?" |
/// | content identity | names, targets, modes | **no** | "is this the same content?" |
///
/// **`entries` must already name each sub-tree by ITS identity**, not by its
/// tree hash — otherwise a directory whose only change is a nested file's mtime
/// would still get a fresh identity, and the fold would buy nothing. `ingest`
/// substitutes as it folds up; [`content_identity`] does the same walking down.
///
/// Note the pleasing degenerate case: a tree that records **no** mtimes has an
/// identity byte-identical to its canonical form, so its identity *is* its tree
/// hash. Pre-metadata snapshots therefore need no special handling anywhere.
pub fn content_identity_of(entries: &[TreeEntry]) -> Result<TreeHash, StorageError> {
    let stripped: Vec<TreeEntry> = entries
        .iter()
        .map(|e| TreeEntry {
            name: e.name.clone(),
            target: e.target.clone(),
            mode: e.mode,
            mtime_ms: None,
        })
        .collect();
    Ok(canonical_tree(stripped)?.0)
}

/// The [content identity](content_identity_of) of a **stored** tree, resolved by
/// walking it.
///
/// The bottom-up dual of what `Cas::ingest` computes for free while it is
/// already holding the whole tree. Use that when you have it; this is for the
/// cases where a root arrived from somewhere else — a [`prune_tree`] rebuild, or
/// a snapshot recorded before identities existed.
///
/// **Off the default path on purpose.** It costs one `tree_entries` round-trip
/// per *directory*, sequentially — the per-file sequential walk ADR-0061 s2
/// removed, one grain coarser. The one caller on a Step boundary is the drain's
/// `outputs:` branch, where it is affordable for two reasons that both have to
/// hold: a pruned tree is small by construction (that is what `outputs:` is for),
/// and the alternative is the same walk anyway — a wholly-selected sub-tree is
/// kept by hash without being descended into, so its identity is not in hand.
/// The no-`outputs:` path never calls this: `ingest` folds the identity for free.
pub async fn content_identity(cas: &dyn Cas, root: &TreeHash) -> Result<TreeHash, StorageError> {
    let entries = cas.tree_entries(root).await?;
    let mut resolved = Vec::with_capacity(entries.len());
    for entry in entries {
        let target = match &entry.target {
            // A sub-tree contributes its IDENTITY, so a nested mtime cannot
            // reach the root through a child's hash.
            TreeTarget::Tree(sub) => TreeTarget::Tree(Box::pin(content_identity(cas, sub)).await?),
            blob => blob.clone(),
        };
        resolved.push(TreeEntry { target, ..entry });
    }
    content_identity_of(&resolved)
}

/// One directory level of a snapshot, sealed by [`seal_tree_level`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedTree {
    /// The level's tree hash: its address.
    pub hash: TreeHash,
    /// The canonical bytes `hash` addresses — what gets stored.
    pub bytes: Vec<u8>,
    /// The level's [content identity](content_identity_of).
    pub identity: TreeHash,
}

/// Seal one directory level of a snapshot built bottom-up: its canonical
/// bytes, the tree hash they address, and its content identity, with each
/// sub-tree entry named by the identity `sub_identities` holds for its tree
/// hash.
///
/// The one fold every writer that builds a snapshot from a directory runs
/// (`ingest` in `scarab-storage-s3`, the scan in `scarab-workspace-client`),
/// so the address and the identity of a level come from one place: a writer
/// cannot name a sub-tree by its hash in the identity by mistake, which would
/// let a nested mtime reach the root and buy nothing.
///
/// A sub-tree with no identity in `sub_identities` is an error: levels are
/// sealed deepest first, so every sub-tree was sealed before its parent.
pub fn seal_tree_level(
    entries: Vec<TreeEntry>,
    sub_identities: &std::collections::HashMap<TreeHash, TreeHash>,
) -> Result<SealedTree, StorageError> {
    let id_entries = entries
        .iter()
        .map(|entry| {
            let target = match &entry.target {
                TreeTarget::Tree(sub) => {
                    TreeTarget::Tree(sub_identities.get(sub).cloned().ok_or_else(|| {
                        StorageError::Backend(format!(
                            "internal: sub-tree {} was sealed with no content identity",
                            sub.0
                        ))
                    })?)
                }
                blob => blob.clone(),
            };
            Ok(TreeEntry {
                target,
                ..entry.clone()
            })
        })
        .collect::<Result<Vec<_>, StorageError>>()?;
    let identity = content_identity_of(&id_entries)?;
    let (hash, bytes) = canonical_tree(entries)?;
    Ok(SealedTree {
        hash,
        bytes,
        identity,
    })
}

/// Why [`verify_tree_body`] refused a tree body.
#[derive(Debug)]
pub enum TreeBodyRefusal {
    /// The body does not hash to the address it was sent for; `actual` is
    /// what it hashes to.
    WrongHash { actual: String },
    /// The body is not a tree entry list.
    NotATree(serde_json::Error),
    /// The body parses as a tree entry list but is not this binary's
    /// canonical form for it: canonicalisation skew between the binary that
    /// wrote it and this one. `canonical_len` is the length of this binary's
    /// canonical form.
    Skew { canonical_len: usize },
    /// The parsed entries could not be serialised again.
    Canonicalise(StorageError),
}

/// Check a tree body sent to be stored under `addr` (bare hex), in order:
/// it hashes to `addr`, it parses as a tree entry list, and re-serialising
/// what it parses to through **this** binary's [`canonical_tree_bytes`]
/// gives the body back byte for byte.
///
/// The last check is the cross-binary canonicalisation-skew tripwire
/// (ADR-0061 s8): the body was canonicalised by the sender's linked copy of
/// this crate, so a difference means the two binaries disagree on canonical
/// form. Storing such a body would file, under one address, bytes this
/// binary can never reproduce from their parse. The evolution rule on
/// [`canonical_tree_bytes`] (additive `Option` fields only) is what keeps the
/// refusal unreachable across a compatible rollout.
pub fn verify_tree_body(addr: &str, body: &[u8]) -> Result<(), TreeBodyRefusal> {
    let actual = sha256_hex(body);
    if actual != addr {
        return Err(TreeBodyRefusal::WrongHash { actual });
    }
    let entries =
        serde_json::from_slice::<Vec<TreeEntry>>(body).map_err(TreeBodyRefusal::NotATree)?;
    let canonical = canonical_tree_bytes(entries).map_err(TreeBodyRefusal::Canonicalise)?;
    if canonical != body {
        return Err(TreeBodyRefusal::Skew {
            canonical_len: canonical.len(),
        });
    }
    Ok(())
}

/// Errors from storage operations.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("object not found")]
    NotFound,
    #[error("hash mismatch (corruption)")]
    HashMismatch,
    #[error("unknown hash algorithm: {0}")]
    UnknownAlgorithm(String),
    /// The store refused the caller's credential (HTTP 401/403). Split out of
    /// [`Backend`](Self::Backend) (ticket e140121) because the two demand
    /// opposite retry policies: a 5xx/transport failure may heal on its own
    /// and is worth waiting out, while retrying with the SAME token cannot
    /// heal a denial — the caller must fail out to whatever re-mints its
    /// credential (a fresh attempt's fence token, for the in-Pod helpers).
    #[error("access denied: {0}")]
    Denied(String),
    /// A non-2xx HTTP answer from a storage service, with the status carried
    /// (ticket e140121 review fix) so retry policy can split retryable server
    /// weather (5xx, 429, 408) from PERMANENT client errors (any other 4xx —
    /// a malformed or contract-violating request answers identically forever,
    /// and retrying it would grind a whole retry window before failing with
    /// the wrong class). 404 stays [`NotFound`](Self::NotFound), 401/403 stay
    /// [`Denied`](Self::Denied); transport failures — no status at all —
    /// stay [`Backend`](Self::Backend).
    #[error("storage service {status}: {body}")]
    Status { status: u16, body: String },
    /// A local, permanent refusal: the INPUT itself can never be processed
    /// (e.g. a FIFO/device/socket inside a workspace scan). Distinct from
    /// [`Backend`](Self::Backend) (ticket e140121 review fix) because a retry
    /// loop answering "is this weather?" must say no — re-running the
    /// identical scan re-refuses identically, and spending a retry window on
    /// it only delays the honest verdict.
    #[error("{0}")]
    Unsupported(String),
    #[error("storage backend error: {0}")]
    Backend(String),
}

/// A flat key/value blob store.
#[async_trait]
pub trait ObjectStore: Send + Sync {
    async fn get(&self, key: &str) -> Result<Vec<u8>, StorageError>;

    /// The value at `key`, read in chunks: what a download passes on without
    /// holding the whole value. A missing key is `NotFound` here, before any
    /// chunk.
    ///
    /// The default reads the whole value with [`get`](Self::get) and hands it
    /// out as one chunk. That is correct, and it holds the value in memory,
    /// so it is only for stores that hold values in memory anyway (test
    /// stores); every store that serves downloads overrides it.
    async fn open(&self, key: &str) -> Result<ChunkedRead, StorageError> {
        Ok(ChunkedRead::whole(self.get(key).await?))
    }

    async fn put(&self, key: &str, data: Vec<u8>) -> Result<(), StorageError>;
    async fn delete(&self, key: &str) -> Result<(), StorageError>;

    /// Every stored object under `prefix`, with its last-modified time — the
    /// GC sweep's candidate list (ADR-0050). Unsupported backends may return
    /// `Unsupported`; the sweeper then skips CAS GC loudly.
    async fn list_objects(&self, prefix: &str) -> Result<Vec<StoredObject>, StorageError>;
}

/// A per-file merkle content-addressed store.
#[async_trait]
pub trait Cas: Send + Sync {
    /// Store a file blob, returning its content hash.
    async fn put_blob(&self, data: &[u8]) -> Result<BlobHash, StorageError>;

    /// Fetch a file blob by content hash.
    async fn get_blob(&self, hash: &BlobHash) -> Result<Vec<u8>, StorageError>;

    /// A file blob read in chunks, checked against its hash as
    /// [`get_blob`](Self::get_blob) checks it: a blob whose bytes do not
    /// match ends with [`StorageError::HashMismatch`] in place of its last
    /// chunk ([`ChunkedRead::verified`]). A missing blob is `NotFound` here,
    /// before any chunk.
    ///
    /// The default reads the whole blob with `get_blob` and hands it out as
    /// one chunk. That is correct, and it holds the blob in memory, so it is
    /// only for stores that hold blobs in memory anyway (test stores) or
    /// never serve them; every store that serves downloads overrides it.
    async fn open_blob(&self, hash: &BlobHash) -> Result<ChunkedRead, StorageError> {
        Ok(ChunkedRead::whole(self.get_blob(hash).await?))
    }

    /// Store a tree object (a hashed list of entries), returning its hash.
    async fn put_tree(&self, entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError>;

    /// Read a tree object's entries by hash — the GC mark walk (ADR-0050).
    async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError>;

    /// Materialize a tree onto the filesystem at `path`, restoring each entry's
    /// recorded mode and mtime and recreating symlinks as symlinks. Repeated
    /// calls into one `path` overlay (merge-in-order, ADR-0007), so a later
    /// input must be able to replace a read-only file or directory an earlier
    /// one left behind.
    async fn materialize(&self, tree: &TreeHash, path: &str) -> Result<(), StorageError>;

    /// Snapshot the filesystem directory at `path` into the store, returning its
    /// merkle root. The dual of [`materialize`](Cas::materialize): together they
    /// let a step's output workspace flow to a dependent's input (ADR-0029).
    /// Files are stored as blobs and directories as trees; only content not
    /// already present is uploaded (dedup).
    ///
    /// A round-trip is **metadata-faithful**, not merely byte-faithful: modes
    /// (including the exec bit), mtimes, empty directories and symlinks all
    /// survive — the properties the `kubectl exec` `tar` legs ADR-0061 replaces
    /// happened to preserve. Symlinks are recorded, never followed, so a link
    /// cycle cannot hang the walk. The root directory's own mode and mtime are
    /// not recorded (nothing names it); its contents' are.
    async fn ingest(&self, path: &str) -> Result<Snapshot, StorageError>;
}

/// Why [`published_root`] (or [`prune_tree`]) could not narrow a snapshot.
#[derive(Debug, thiserror::Error)]
pub enum PruneError {
    #[error("declared output path not produced by the step: {0}")]
    MissingPath(String),
    #[error("declared output path must be workspace-relative with no `..` segment: {0}")]
    UnsafePath(String),
    /// The prune could not read or write a tree.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Excluding the cache dirs could not read or write a tree.
    #[error("cache exclusion: {0}")]
    CacheExclusion(StorageError),
    /// The published root's content identity could not be walked.
    #[error("content identity: {0}")]
    Identity(StorageError),
    /// A file input path's inherited content cannot be published (ADR 0096
    /// §4): the Step replaced a parent directory of the path with a file, or
    /// an upstream snapshot holds a directory there. The message is the
    /// author-facing cause.
    #[error("{0}")]
    InheritedPath(String),
}

/// Restrict `root` to exactly `paths`, returning the root of a new tree that
/// contains only those paths (ADR-0007 `outputs:`).
///
/// **This is what "CAS sub-tree addressing" turned out to require: nothing new.**
/// A tree is already a hashed list of `name -> blob|tree` entries, so selecting
/// a path subset is a walk with [`Cas::tree_entries`] and a bottom-up rebuild
/// with [`Cas::put_tree`]. Every blob is shared with the full snapshot — nothing
/// is re-uploaded, and the pruned root is a normal snapshot that
/// [`Cas::materialize`] handles with no special case.
///
/// Fail-closed by design: a declared path the step did not produce is
/// [`PruneError::MissingPath`], never a quietly narrower publish. Paths are
/// workspace-relative, `/`-separated; `.`/empty segments are ignored, `..` and
/// absolute paths are rejected (a published path must stay inside the
/// workspace). Selecting a directory keeps its whole subtree; selecting a file
/// keeps just that file. Nested selections merge (`a/b` + `a/c` → one `a`).
pub async fn prune_tree(
    cas: &dyn Cas,
    root: &TreeHash,
    paths: &[String],
) -> Result<TreeHash, PruneError> {
    // Group the selection by first segment, so each sub-tree is visited once
    // however many paths reach into it. `None` in the value = "take all of it".
    let mut wanted: Vec<(String, Option<Vec<String>>)> = Vec::new();
    for path in paths {
        let mut segments = Vec::new();
        for seg in path.split('/') {
            match seg {
                "" | "." => continue,
                ".." => return Err(PruneError::UnsafePath(path.clone())),
                s => segments.push(s.to_string()),
            }
        }
        if path.starts_with('/') || segments.is_empty() {
            return Err(PruneError::UnsafePath(path.clone()));
        }
        let (head, rest) = segments.split_first().expect("non-empty");
        let slot = match wanted.iter_mut().find(|(name, _)| name == head) {
            Some(slot) => slot,
            None => {
                wanted.push((head.clone(), Some(Vec::new())));
                wanted.last_mut().expect("just pushed")
            }
        };
        if rest.is_empty() {
            // The whole entry was selected; any deeper selection is subsumed.
            slot.1 = None;
        } else if let Some(deeper) = &mut slot.1 {
            deeper.push(rest.join("/"));
        }
    }

    let entries = cas.tree_entries(root).await?;
    let mut kept = Vec::new();
    for (name, deeper) in wanted {
        let entry = entries
            .iter()
            .find(|e| e.name == name)
            .ok_or_else(|| PruneError::MissingPath(name.clone()))?;
        match (&entry.target, deeper) {
            // Whole entry (file or directory) selected — keep it as-is.
            (_, None) => kept.push(entry.clone()),
            // Deeper selection into a directory — recurse.
            (TreeTarget::Tree(sub), Some(deeper)) => {
                let pruned = Box::pin(prune_tree(cas, sub, &deeper)).await.map_err(|e| {
                    // Re-root the diagnostic on the authored path.
                    match e {
                        PruneError::MissingPath(p) => {
                            PruneError::MissingPath(format!("{name}/{p}"))
                        }
                        other => other,
                    }
                })?;
                kept.push(TreeEntry {
                    name,
                    target: TreeTarget::Tree(pruned),
                    // The directory itself is the same directory — a narrower
                    // publish must not silently reset its mode or mtime.
                    mode: entry.mode,
                    mtime_ms: entry.mtime_ms,
                });
            }
            // A path reaches *through* something that is a file.
            (TreeTarget::Blob(_), Some(deeper)) => {
                return Err(PruneError::MissingPath(format!(
                    "{name}/{}",
                    deeper.join(",")
                )));
            }
        }
    }
    // Deterministic order — the tree hash must not depend on authoring order.
    kept.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(cas.put_tree(kept).await?)
}

/// The root a drain publishes for `snapshot` and its content identity, or
/// `None` when it publishes `snapshot` as it is.
///
/// Declared `outputs` win: the root is [pruned](prune_tree) to exactly them
/// (ADR-0007 `outputs:`), and is always a new snapshot, even when the prune
/// selects everything. With no outputs but `cache_dirs` (ADR-0065 s1), the
/// root is the snapshot with the cache dirs **excluded**, since a cached dir
/// flows through the cache, not the workspace; when none of them is present
/// nothing is excluded and the answer is `None`. With neither, `None`.
///
/// Both rebuilds mint their narrower parent trees through `cas.put_tree`, so
/// run this over a [`Cas`] whose writes land where the published root must be
/// readable. The new root's identity is [walked](content_identity) over the
/// same `cas`.
///
/// Errors say which step failed: the prune ([`PruneError::MissingPath`],
/// [`PruneError::UnsafePath`], [`PruneError::Storage`]), the exclusion
/// ([`PruneError::CacheExclusion`]) or the identity walk
/// ([`PruneError::Identity`]).
pub async fn published_root(
    cas: &dyn Cas,
    snapshot: &Snapshot,
    outputs: &[String],
    cache_dirs: &[String],
) -> Result<Option<Snapshot>, PruneError> {
    let root = if !outputs.is_empty() {
        prune_tree(cas, &snapshot.root, outputs).await?
    } else if cache_dirs.is_empty() {
        return Ok(None);
    } else {
        let excluded = exclude_paths(cas, &snapshot.root, cache_dirs)
            .await
            .map_err(PruneError::CacheExclusion)?;
        if excluded == snapshot.root {
            // No declared dir was present: nothing was excluded.
            return Ok(None);
        }
        excluded
    };
    // A narrower root is a different tree, so its identity has to be walked.
    let identity = content_identity(cas, &root)
        .await
        .map_err(PruneError::Identity)?;
    Ok(Some(Snapshot {
        root,
        identity: Some(identity),
    }))
}

/// Rebuild `root` with the entries at `paths` **removed**, minting the
/// narrower parent chain through `cas.put_tree` (ADR-0065 s1: a cache dir is
/// pruned from the published root even when `outputs:` is empty). A path that
/// is absent, or whose intermediate components are not directories, excludes
/// nothing. Returns the (possibly unchanged) root.
async fn exclude_paths(
    cas: &dyn Cas,
    root: &TreeHash,
    paths: &[String],
) -> Result<TreeHash, StorageError> {
    let mut current = root.clone();
    for path in paths {
        current = exclude_one(cas, &current, path).await?;
    }
    Ok(current)
}

async fn exclude_one(cas: &dyn Cas, root: &TreeHash, path: &str) -> Result<TreeHash, StorageError> {
    let comps: Vec<&str> = path
        .trim_end_matches('/')
        .split('/')
        .filter(|c| !c.is_empty())
        .collect();
    if comps.is_empty() {
        return Ok(root.clone());
    }
    // Descend, remembering each parent's entries and which entry we followed,
    // then rebuild bottom-up with the leaf entry dropped.
    let mut chain: Vec<(Vec<TreeEntry>, usize)> = Vec::new();
    let mut tree = root.clone();
    for (depth, comp) in comps.iter().enumerate() {
        let entries = cas.tree_entries(&tree).await?;
        let Some(idx) = entries.iter().position(|e| e.name == *comp) else {
            return Ok(root.clone());
        };
        if depth == comps.len() - 1 {
            let mut trimmed = entries;
            trimmed.remove(idx);
            let mut child = cas.put_tree(trimmed).await?;
            for (mut parent, pidx) in chain.into_iter().rev() {
                match &mut parent[pidx].target {
                    TreeTarget::Tree(t) => *t = child,
                    // Unreachable: we only pushed tree-targeted entries.
                    TreeTarget::Blob(_) => {
                        return Err(StorageError::Backend(
                            "exclusion chain crossed a blob entry".to_string(),
                        ))
                    }
                }
                child = cas.put_tree(parent).await?;
            }
            return Ok(child);
        }
        match &entries[idx].target {
            TreeTarget::Tree(sub) => {
                let next = sub.clone();
                chain.push((entries, idx));
                tree = next;
            }
            // An intermediate component is a file: the declared dir cannot
            // exist beneath it — nothing to exclude.
            TreeTarget::Blob(_) => return Ok(root.clone()),
        }
    }
    Ok(root.clone())
}

/// Rebuild `root` with the entry at `path` set to `entry`, or removed when
/// `entry` is `None` (ADR 0096 §4, the inherited-path rule: a drain publishes
/// at a file input's path what the Step inherited, whatever the Step left
/// there). The leaf is replaced whatever its kind; `entry`'s name is set to
/// the path's last segment. Missing parent directories are created when
/// inserting, each with the metadata of `parents[i]` (the directory for path
/// segment `i`, outermost first; a missing element creates it without
/// metadata). New trees are minted through `cas.put_tree`, bottom-up.
///
/// Unlike [`exclude_one`], removal happens only on an explicit `None`: a
/// tracked file inherited at the path is put back, never dropped.
///
/// Removing from a path that is absent, or under a parent that is a file, is a
/// no-op. Inserting under a parent that is a file or symlink is
/// [`PruneError::InheritedPath`]: the Step replaced a directory the input
/// lives in. A path with no segment or a `..` segment is
/// [`PruneError::UnsafePath`].
pub async fn replace_at(
    cas: &dyn Cas,
    root: &TreeHash,
    path: &str,
    entry: Option<TreeEntry>,
    parents: &[content::FlatDir],
) -> Result<TreeHash, PruneError> {
    let comps: Vec<&str> = path
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    if comps.is_empty() || comps.contains(&"..") || path.starts_with('/') {
        return Err(PruneError::UnsafePath(path.to_string()));
    }
    let leaf = comps.len() - 1;
    let entry = entry.map(|e| TreeEntry {
        name: comps[leaf].to_string(),
        ..e
    });
    // Descend while the parents exist, remembering each level's entries and
    // the index of the directory followed.
    let mut chain: Vec<(Vec<TreeEntry>, usize)> = Vec::new();
    let mut depth = 0;
    let mut entries = cas.tree_entries(root).await?;
    while depth < leaf {
        let Some(idx) = entries.iter().position(|e| e.name == comps[depth]) else {
            break;
        };
        match &entries[idx].target {
            TreeTarget::Tree(sub) => {
                let next = cas.tree_entries(sub).await?;
                chain.push((std::mem::replace(&mut entries, next), idx));
                depth += 1;
            }
            TreeTarget::Blob(_) if entry.is_none() => return Ok(root.clone()),
            TreeTarget::Blob(_) => {
                return Err(PruneError::InheritedPath(format!(
                    "the step replaced `{}`, a parent directory of file input path `{path}`, \
                     with a file or symlink, so the input's inherited content cannot be \
                     published there",
                    comps[..=depth].join("/")
                )))
            }
        }
    }
    // `entries` is the deepest existing directory, at `depth`; below the leaf
    // depth it is the level where `comps[depth]` is missing.
    let existing = entries.iter().position(|e| e.name == comps[depth]);
    match (entry, existing) {
        (None, None) => return Ok(root.clone()),
        (None, Some(i)) => {
            entries.remove(i);
        }
        (Some(e), Some(i)) if depth == leaf => entries[i] = e,
        (Some(e), _) => {
            // Create the missing parents comps[depth..leaf], innermost first.
            let mut child = e;
            for k in (depth..leaf).rev() {
                let sub = cas.put_tree(vec![child]).await?;
                let meta = parents.get(k);
                child = TreeEntry {
                    name: comps[k].to_string(),
                    target: TreeTarget::Tree(sub),
                    mode: meta.and_then(|d| d.mode),
                    mtime_ms: meta.and_then(|d| d.mtime_ms),
                };
            }
            entries.push(child);
        }
    }
    let mut child = cas.put_tree(entries).await?;
    for (mut parent, idx) in chain.into_iter().rev() {
        parent[idx].target = TreeTarget::Tree(child);
        child = cas.put_tree(parent).await?;
    }
    Ok(child)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The streaming digest IS the content address: byte-identical to the
    /// one-shot `sha256_hex` on empty input, on input smaller than one chunk,
    /// and on input that crosses the 64 KiB chunk boundary — the case where a
    /// buggy chunk loop would diverge.
    #[test]
    fn sha256_hex_reader_matches_the_one_shot_digest() {
        for data in [Vec::new(), b"abc".to_vec(), vec![0xabu8; 64 * 1024 + 17]] {
            let mut cursor = std::io::Cursor::new(&data);
            assert_eq!(
                sha256_hex_reader(&mut cursor).expect("in-memory read"),
                sha256_hex(&data),
                "len {}",
                data.len()
            );
        }
    }

    /// The forward conversion at its edges: the epoch is 0, pre-epoch is
    /// negative (not dropped), and a far future beyond `i64` milliseconds is a
    /// refusal, never a wrap.
    #[test]
    fn unix_ms_from_system_time_epoch_pre_epoch_and_far_future() {
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(unix_ms_from_system_time(epoch), Some(0));
        assert_eq!(
            unix_ms_from_system_time(epoch + Duration::from_millis(1_700_000_000_000)),
            Some(1_700_000_000_000)
        );
        assert_eq!(
            unix_ms_from_system_time(epoch - Duration::from_millis(86_400_000)),
            Some(-86_400_000)
        );
        // Beyond i64::MAX milliseconds: None, not a silent wrap.
        assert_eq!(
            unix_ms_from_system_time(epoch + Duration::from_millis(u64::MAX)),
            None
        );
    }

    /// Truncation-vs-rounding is exactly where two private copies would have
    /// diverged, so pin it: sub-millisecond remainders truncate toward the
    /// epoch on BOTH sides, and the ms → SystemTime → ms round-trip is exact.
    #[test]
    fn unix_ms_from_system_time_truncates_and_round_trips() {
        let epoch = SystemTime::UNIX_EPOCH;
        assert_eq!(
            unix_ms_from_system_time(epoch + Duration::from_micros(1_500)),
            Some(1)
        );
        assert_eq!(
            unix_ms_from_system_time(epoch - Duration::from_micros(1_500)),
            Some(-1)
        );
        for ms in [0i64, 1, -1, 1_700_000_000_000, -86_400_000] {
            assert_eq!(
                unix_ms_from_system_time(system_time_from_unix_ms(ms)),
                Some(ms),
                "round-trip of {ms}"
            );
        }
    }

    /// ADR-0067 part 12: both spellings parse to the same (algorithm, hex) —
    /// the tag changes nothing about what the address names.
    #[test]
    fn parse_address_accepts_tagged_and_bare_as_one_identity() {
        let hex = "a".repeat(64);
        let tagged = tagged_address(HashAlgo::Sha256, &hex);
        assert_eq!(tagged, format!("sha256:{hex}"));
        assert_eq!(
            parse_address(&hex).unwrap(),
            (HashAlgo::Sha256, hex.as_str())
        );
        assert_eq!(
            parse_address(&tagged).unwrap(),
            (HashAlgo::Sha256, hex.as_str())
        );
    }

    /// An unknown tag errors rather than falling through as SHA-256 — filing
    /// a `blake3:` address under a SHA-256 key would be silent corruption.
    #[test]
    fn parse_address_refuses_an_unknown_algorithm() {
        for bad in ["blake3:aaaa", "sha512:bbbb", ":cccc", "SHA256:dddd"] {
            assert!(
                matches!(parse_address(bad), Err(StorageError::UnknownAlgorithm(_))),
                "{bad:?} must be refused"
            );
        }
    }

    /// Hex validity is deliberately NOT this function's job — the caller keeps
    /// it, exactly as it already had it for bare addresses.
    #[test]
    fn parse_address_leaves_hex_validation_to_the_caller() {
        assert_eq!(
            parse_address("sha256:not-hex").unwrap(),
            (HashAlgo::Sha256, "not-hex")
        );
    }

    /// An in-memory [`Cas`] that addresses trees by their real canonical hash,
    /// so two builds of the same tree are the same root.
    #[derive(Default)]
    struct MemCas {
        trees: std::sync::Mutex<std::collections::HashMap<String, Vec<TreeEntry>>>,
    }

    #[async_trait]
    impl Cas for MemCas {
        async fn put_blob(&self, data: &[u8]) -> Result<BlobHash, StorageError> {
            Ok(BlobHash(sha256_hex(data)))
        }
        async fn get_blob(&self, _: &BlobHash) -> Result<Vec<u8>, StorageError> {
            Err(StorageError::NotFound)
        }
        async fn put_tree(&self, entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError> {
            let (hash, _) = canonical_tree(entries.clone())?;
            self.trees.lock().unwrap().insert(hash.0.clone(), entries);
            Ok(hash)
        }
        async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError> {
            self.trees
                .lock()
                .unwrap()
                .get(&hash.0)
                .cloned()
                .ok_or(StorageError::NotFound)
        }
        async fn materialize(&self, _: &TreeHash, _: &str) -> Result<(), StorageError> {
            Err(StorageError::NotFound)
        }
        async fn ingest(&self, _: &str) -> Result<Snapshot, StorageError> {
            Err(StorageError::NotFound)
        }
    }

    fn file(name: &str, body: &str) -> TreeEntry {
        TreeEntry::new(
            name,
            TreeTarget::Blob(BlobHash(sha256_hex(body.as_bytes()))),
        )
    }

    async fn dir(cas: &MemCas, name: &str, entries: Vec<TreeEntry>) -> TreeEntry {
        TreeEntry::new(name, TreeTarget::Tree(cas.put_tree(entries).await.unwrap()))
    }

    /// The publish rule the drain and its label plan share: `outputs:` wins
    /// over cache dirs; a cache dir, at any depth, leaves the published root
    /// with its siblings intact; a cache dir that is absent, or sits under a
    /// file, publishes the whole workspace (`None`); and a narrowed root
    /// carries its own content identity.
    ///
    /// Mutations killed: exclude at the wrong depth (the sibling goes too),
    /// return the unchanged root as narrowed, let cache dirs override
    /// `outputs:`, publish a narrowed root without an identity.
    #[tokio::test]
    async fn published_root_prefers_outputs_then_excludes_cache_dirs_at_any_depth() {
        let cas = MemCas::default();
        let web = dir(
            &cas,
            "web",
            vec![
                file("app.js", "app"),
                dir(&cas, "node_modules", vec![file("dep.js", "dep")]).await,
            ],
        )
        .await;
        let root = cas
            .put_tree(vec![file("README", "readme"), file("bin", "bin"), web])
            .await
            .unwrap();
        let snapshot = Snapshot::new(root.clone());
        let none: &[String] = &[];
        let strs = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

        let expected_web = cas.put_tree(vec![file("app.js", "app")]).await.unwrap();
        let expected = cas
            .put_tree(vec![
                file("README", "readme"),
                file("bin", "bin"),
                TreeEntry::new("web", TreeTarget::Tree(expected_web)),
            ])
            .await
            .unwrap();
        let excluded = published_root(&cas, &snapshot, none, &strs(&["web/node_modules/"]))
            .await
            .unwrap()
            .expect("a present cache dir narrows the publish");
        assert_eq!(excluded.root, expected);
        assert_eq!(
            excluded.identity,
            Some(content_identity(&cas, &expected).await.unwrap())
        );

        let outputs = published_root(
            &cas,
            &snapshot,
            &strs(&["bin"]),
            &strs(&["web/node_modules"]),
        )
        .await
        .unwrap()
        .expect("outputs narrow the publish");
        assert_eq!(
            outputs.root,
            cas.put_tree(vec![file("bin", "bin")]).await.unwrap(),
            "outputs win over cache dirs"
        );

        for absent in [
            &["web/vendor"][..],
            &["README/node_modules"][..],
            &["nope"][..],
        ] {
            assert_eq!(
                published_root(&cas, &snapshot, none, &strs(absent))
                    .await
                    .unwrap(),
                None,
                "{absent:?} excludes nothing"
            );
        }
        assert_eq!(
            published_root(&cas, &snapshot, none, none).await.unwrap(),
            None
        );
    }

    /// The inherited-path graft's tree surgery (ADR 0096 §4): inserting
    /// creates the missing parents with the given metadata, removing drops
    /// only the leaf, replacing swaps the entry in place, and each result is
    /// the tree a hand-built equivalent hashes to. Removal under a file or
    /// from an absent path is a no-op; inserting under a file is refused.
    ///
    /// Mutations killed: parents created without their upstream mode; a
    /// removal that takes the parent directory too; a replace that appends a
    /// second entry; a silent no-op where a parent was replaced by a file.
    #[tokio::test]
    async fn replace_at_inserts_removes_and_replaces_like_a_hand_built_tree() {
        let cas = MemCas::default();
        let web = dir(&cas, "web", vec![file("app.js", "app")]).await;
        let root = cas
            .put_tree(vec![file("README", "readme"), web.clone()])
            .await
            .unwrap();
        let leaf = TreeEntry {
            name: "ignored: replace_at names the leaf".into(),
            target: TreeTarget::Blob(BlobHash(sha256_hex(b"inherited"))),
            mode: Some(0o100_644),
            mtime_ms: Some(7),
        };
        let named = |name: &str| TreeEntry {
            name: name.into(),
            ..leaf.clone()
        };

        // Insert two levels down: both parents are created, with the metadata
        // of their upstream directories.
        let parents = [
            content::FlatDir {
                path: "notes".into(),
                mode: Some(0o040_750),
                mtime_ms: Some(5),
            },
            content::FlatDir {
                path: "notes/sub".into(),
                mode: Some(0o040_700),
                mtime_ms: None,
            },
        ];
        let inserted = replace_at(
            &cas,
            &root,
            "notes/sub/release.md",
            Some(leaf.clone()),
            &parents,
        )
        .await
        .unwrap();
        let sub = cas.put_tree(vec![named("release.md")]).await.unwrap();
        let notes = cas
            .put_tree(vec![TreeEntry {
                name: "sub".into(),
                target: TreeTarget::Tree(sub),
                mode: Some(0o040_700),
                mtime_ms: None,
            }])
            .await
            .unwrap();
        let expected = cas
            .put_tree(vec![
                file("README", "readme"),
                web.clone(),
                TreeEntry {
                    name: "notes".into(),
                    target: TreeTarget::Tree(notes),
                    mode: Some(0o040_750),
                    mtime_ms: Some(5),
                },
            ])
            .await
            .unwrap();
        assert_eq!(inserted, expected, "insert with created parents");

        // Remove a leaf: its directory stays, empty.
        let removed = replace_at(&cas, &root, "web/app.js", None, &[])
            .await
            .unwrap();
        let expected = cas
            .put_tree(vec![
                file("README", "readme"),
                dir(&cas, "web", vec![]).await,
            ])
            .await
            .unwrap();
        assert_eq!(removed, expected, "remove the leaf only");

        // Replace in place, through a `./` spelling of the path.
        let replaced = replace_at(&cas, &root, "./README", Some(leaf.clone()), &[])
            .await
            .unwrap();
        let expected = cas
            .put_tree(vec![named("README"), web.clone()])
            .await
            .unwrap();
        assert_eq!(replaced, expected, "replace in place, no second entry");

        // Removal from an absent path or under a file changes nothing.
        for absent in ["nope", "web/nope.js", "README/x", "nope/deeper/x"] {
            assert_eq!(
                replace_at(&cas, &root, absent, None, &[]).await.unwrap(),
                root,
                "{absent} removes nothing"
            );
        }
        // Inserting under a file the step put where a parent directory was is
        // refused, naming the parent.
        match replace_at(&cas, &root, "README/x", Some(leaf.clone()), &[]).await {
            Err(PruneError::InheritedPath(detail)) => {
                assert!(detail.contains("`README`"), "{detail}")
            }
            other => panic!("expected InheritedPath, got {other:?}"),
        }
        for unsafe_path in ["", "/abs", "a/../b"] {
            assert!(
                matches!(
                    replace_at(&cas, &root, unsafe_path, None, &[]).await,
                    Err(PruneError::UnsafePath(_))
                ),
                "{unsafe_path:?} must be refused"
            );
        }
    }
}
