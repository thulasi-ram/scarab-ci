//! Scanning a local directory into canonical trees and blobs, the label plans
//! over a scan, and excluding paths from a snapshot.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;

use async_trait::async_trait;
use scarab_storage::{BlobHash, Cas, Snapshot, StorageError, TreeEntry, TreeHash, TreeTarget};

use crate::canonical::{canonical_tree, hash_hex};
use crate::labels::LabelPlan;
use crate::local_fs::{io_err, mtime_ms, BlobSource};

/// A local directory, hashed but not yet uploaded.
pub(crate) struct Scan {
    pub(crate) root: String,
    /// The root's **content identity** (ADR-0061 s8) — the same merkle fold with
    /// mtimes dropped. Folded here rather than asked of the service: it is never
    /// stored, so there is nothing to ask for.
    pub(crate) identity: String,
    /// blob hash → where to read it from. A map, so identical content anywhere
    /// in the tree is uploaded once.
    pub(crate) blobs: std::collections::HashMap<String, BlobSource>,
    /// Canonical tree bytes, children before parents.
    pub(crate) trees: Vec<(String, Vec<u8>)>,
    /// Non-directory entries seen (files and symlinks) — NOT `blobs.len()`,
    /// which dedups identical content and would under-report.
    pub(crate) files: u64,
}

/// Decide a trimmed drain's durable set (ADR-0067 part 6): prune the scan's
/// root to `outputs` **locally** — the scan holds every canonical tree, so
/// the walk costs zero HTTP — then collect the pruned closure's tree and blob
/// hashes. Deterministic over the same trees as the caller's later real prune
/// (one `prune_tree`, one input), so the labels and the published closure
/// cannot disagree.
///
/// A prune that finds the declaration unsatisfiable (`MissingPath` /
/// `UnsafePath`) labels **everything cache-only**: nothing will publish — the
/// caller's own prune fails identically and posts the `OutputContract` error
/// record — and packing scratch for a drain that publishes nothing is pure
/// waste. The workspace still reaches warm, preserving the post-hoc view.
pub(crate) async fn durable_label_plan(
    scan: &Scan,
    outputs: &[String],
) -> Result<LabelPlan, StorageError> {
    let memo = ScanTreeCas::new(scan);
    let root = TreeHash(scan.root.clone());
    let pruned = match scarab_storage::prune_tree(&memo, &root, outputs).await {
        Ok(pruned) => pruned,
        Err(scarab_storage::PruneError::Storage(e)) => return Err(e),
        Err(_) => return Ok(LabelPlan::Pruned(std::collections::HashSet::new())),
    };
    // The pruned closure, over the memo — which now also holds the
    // prune-minted parents its `put_tree` recorded.
    Ok(LabelPlan::Pruned(closure_of(&memo, pruned.0)?))
}

/// The drain's durable set when `outputs:` is empty but the step declared
/// cache dirs (ADR-0065 s1): the closure of the root with the cache dirs
/// **excluded** — everything publishes except the caches, which are
/// cache-only scratch riding the cache mapping instead of the workspace.
/// Deterministic over the same trees as the caller's later real exclusion
/// (one [`exclude_paths`], one input), so the labels and the published
/// closure cannot disagree.
pub(crate) async fn cache_excluded_label_plan(
    scan: &Scan,
    cache_dirs: &[String],
) -> Result<LabelPlan, StorageError> {
    let memo = ScanTreeCas::new(scan);
    let root = TreeHash(scan.root.clone());
    let excluded = exclude_paths(&memo, &root, cache_dirs).await?;
    Ok(LabelPlan::Pruned(closure_of(&memo, excluded.0)?))
}

/// Every tree and blob hash reachable from `root`, over the scan memo (which
/// also holds any prune/exclusion-minted parents its `put_tree` recorded).
pub(crate) fn closure_of(
    memo: &ScanTreeCas,
    root: String,
) -> Result<std::collections::HashSet<String>, StorageError> {
    let mut closure = std::collections::HashSet::new();
    let mut queue = vec![root];
    while let Some(tree) = queue.pop() {
        if !closure.insert(tree.clone()) {
            continue;
        }
        for entry in memo.entries_of(&tree)? {
            match entry.target {
                TreeTarget::Blob(blob) => {
                    closure.insert(blob.0);
                }
                TreeTarget::Tree(sub) => queue.push(sub.0),
            }
        }
    }
    Ok(closure)
}

/// The subtree root at workspace-relative `dir` inside the scanned snapshot,
/// if the step produced it as a directory (ADR-0065 s1). `Ok(None)` when the
/// path is absent or names a file — such a dir simply saves nothing.
pub(crate) fn subtree_root_of(
    memo: &ScanTreeCas,
    root: &str,
    dir: &str,
) -> Result<Option<String>, StorageError> {
    let mut tree = root.to_string();
    for comp in dir
        .trim_end_matches('/')
        .split('/')
        .filter(|c| !c.is_empty())
    {
        let entries = memo.entries_of(&tree)?;
        match entries.into_iter().find(|e| e.name == comp) {
            Some(TreeEntry {
                target: TreeTarget::Tree(sub),
                ..
            }) => tree = sub.0,
            _ => return Ok(None),
        }
    }
    Ok(Some(tree))
}

/// Rebuild `root` with the entries at `paths` **removed**, minting the
/// narrower parent chain through `cas.put_tree` (ADR-0065 s1: a cache dir is
/// pruned from the published root even when `outputs:` is empty). A path that
/// is absent — or whose intermediate components are not directories — excludes
/// nothing. Returns the (possibly unchanged) root.
///
/// Like the prune, run this over [`MemoCas`] when the minted parents must
/// really exist: its `put_tree` writes through to the Depot, so the excluded
/// root and its new interior trees land in warm AND in the fence's write
/// ledger — which is what lets the posted `pruned_root` validate.
pub async fn exclude_paths(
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

/// A [`Cas`] over the scan's own canonical tree bytes, entirely in memory —
/// what [`durable_label_plan`]'s prune walks instead of HTTP. Reads serve the
/// scan; `put_tree` (the prune minting a narrower parent) canonicalises and
/// remembers, exactly like [`MemoCas`] minus the wire. Content operations are
/// deliberately unreachable: the label prune reads trees and writes trees,
/// nothing else, and a path that asked for bytes here would be a bug worth a
/// loud error rather than a silent download.
pub(crate) struct ScanTreeCas {
    trees: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
}

impl ScanTreeCas {
    pub(crate) fn new(scan: &Scan) -> Self {
        Self {
            trees: std::sync::Mutex::new(scan.trees.iter().cloned().collect()),
        }
    }

    fn entries_of(&self, hash: &str) -> Result<Vec<TreeEntry>, StorageError> {
        let bytes = self
            .trees
            .lock()
            .expect("scan-tree memo mutex poisoned")
            .get(hash)
            .cloned()
            .ok_or(StorageError::NotFound)?;
        serde_json::from_slice(&bytes)
            .map_err(|e| StorageError::Backend(format!("scanned tree {hash} unparseable: {e}")))
    }

    fn unreachable(op: &str) -> StorageError {
        StorageError::Backend(format!(
            "the label prune only reads and mints trees; {op} must never be asked of it"
        ))
    }
}

#[async_trait]
impl Cas for ScanTreeCas {
    async fn put_blob(&self, _data: &[u8]) -> Result<BlobHash, StorageError> {
        Err(Self::unreachable("put_blob"))
    }

    async fn get_blob(&self, _hash: &BlobHash) -> Result<Vec<u8>, StorageError> {
        Err(Self::unreachable("get_blob"))
    }

    async fn put_tree(&self, entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError> {
        let (hash, bytes) = canonical_tree(entries)?;
        self.trees
            .lock()
            .expect("scan-tree memo mutex poisoned")
            .insert(hash.0.clone(), bytes);
        Ok(hash)
    }

    async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError> {
        self.entries_of(&hash.0)
    }

    async fn materialize(&self, _tree: &TreeHash, _path: &str) -> Result<(), StorageError> {
        Err(Self::unreachable("materialize"))
    }

    async fn ingest(&self, _path: &str) -> Result<Snapshot, StorageError> {
        Err(Self::unreachable("ingest"))
    }
}

/// Hash a whole directory locally: every blob, every tree, bottom-up.
///
/// Doing this **before** talking to the service is what makes the batched
/// `have` possible, and it is why dedup can save time here and cannot in the
/// current implementation.
///
/// Symlinks are recorded, never followed — both because following them loses the
/// distinction and because a link cycle would otherwise hang the walk.
pub(crate) fn scan_dir(dir: &std::path::Path) -> Result<Scan, StorageError> {
    let mut scan = Scan {
        root: String::new(),
        identity: String::new(),
        blobs: std::collections::HashMap::new(),
        trees: Vec::new(),
        files: 0,
    };
    let (root, identity) = scan_one(dir, &mut scan.blobs, &mut scan.trees, &mut scan.files)?;
    scan.root = root;
    scan.identity = identity;
    Ok(scan)
}

/// One directory: returns `(tree hash, content identity)`. The identity names
/// each sub-directory by *its* identity, so a nested mtime cannot reach the root.
fn scan_one(
    dir: &std::path::Path,
    blobs: &mut std::collections::HashMap<String, BlobSource>,
    trees: &mut Vec<(String, Vec<u8>)>,
    files: &mut u64,
) -> Result<(String, String), StorageError> {
    let mut items: Vec<std::fs::DirEntry> = std::fs::read_dir(dir)
        .map_err(io_err)?
        .collect::<Result<_, _>>()
        .map_err(io_err)?;
    items.sort_by_key(|e| e.file_name());

    let mut entries = Vec::with_capacity(items.len());
    // The same entries with sub-trees named by identity; `content_identity_of`
    // drops the mtimes.
    let mut id_entries = Vec::with_capacity(items.len());
    for item in items {
        let name = item.file_name().to_string_lossy().into_owned();
        // `DirEntry::metadata` is an `lstat`: it does not follow links, which is
        // what lets a symlink be seen as a symlink.
        let meta = item.metadata().map_err(io_err)?;
        let file_type = meta.file_type();

        if file_type.is_symlink() {
            let dest = std::fs::read_link(item.path()).map_err(io_err)?;
            let bytes = dest.as_os_str().as_bytes().to_vec();
            let hash = hash_hex(&bytes);
            blobs.entry(hash.clone()).or_insert(BlobSource::Link(bytes));
            let entry = TreeEntry::symlink(name, BlobHash(hash));
            id_entries.push(entry.clone());
            entries.push(entry);
            *files += 1;
            continue;
        }

        let (target, id_target) = if file_type.is_dir() {
            let (sub, sub_identity) = scan_one(&item.path(), blobs, trees, files)?;
            (
                TreeTarget::Tree(TreeHash(sub)),
                TreeTarget::Tree(TreeHash(sub_identity)),
            )
        } else if !file_type.is_file() {
            // A FIFO/device/socket left in the workspace (ticket 16a7768 item
            // 2): `read` on a FIFO with no writer blocks FOREVER, nothing in
            // the drive path times the drain exec out, and the control plane's
            // escalation clock anchors on the first *returned* failure — so a
            // hang here would present as a step-budget timeout with no cause
            // named. Refuse loudly instead, naming the path: a workspace
            // snapshot can only hold regular files, directories and symlinks
            // anyway (there is no tree-entry encoding for anything else), so
            // this is the honest answer, not a limitation of the walk.
            // `Unsupported`, not `Backend` (e140121 review fix): the drain's
            // whole-leg retry treats `Backend` as weather, and a FIFO in the
            // workspace re-refuses identically on every re-scan — retrying it
            // would grind the whole window before the same honest refusal.
            return Err(StorageError::Unsupported(format!(
                "refusing to snapshot {} at {:?}: a Workspace Snapshot holds only \
                 regular files, directories and symlinks — reading a FIFO/device/\
                 socket can block the drain forever (remove it or create it \
                 somewhere outside /workspace)",
                non_regular_kind(&file_type),
                item.path(),
            )));
        } else {
            // Stream-hash, never `fs::read` (ticket 16a7768 item 1): the scan
            // used to hold each whole file while hashing it, sizing the
            // helper's peak by the largest file in the workspace for no
            // reason — the address needs one pass over the bytes, not the
            // bytes in memory.
            //
            // The lstat guard above does NOT make this open safe — the path
            // can be swapped between the lstat and the open (TOCTOU; e140121
            // review fix). What the flags guarantee: `O_NOFOLLOW` refuses a
            // symlink swapped in (ELOOP, an error, never a read outside the
            // workspace), and `O_NONBLOCK` makes opening a writer-less FIFO
            // return instead of blocking forever (on a regular file it is a
            // no-op for reads). The fstat below then re-checks the object we
            // actually OPENED, so a FIFO/device swapped in surfaces as the
            // same loud refusal, not a hang or a mis-snapshot. Remaining
            // race, disclosed: the workspace is a live mutable directory, so
            // content can still change between this hash and the later
            // upload read — the drain has always accepted that (the PUT is
            // re-hashed server-side against its address).
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(item.path())
                .map_err(io_err)?;
            let opened = file.metadata().map_err(io_err)?;
            if !opened.file_type().is_file() {
                return Err(StorageError::Unsupported(format!(
                    "refusing to snapshot {:?}: the path changed type mid-scan and is no \
                     longer a regular file — a Workspace Snapshot holds only regular \
                     files, directories and symlinks",
                    item.path(),
                )));
            }
            let hash = scarab_storage::sha256_hex_reader(&mut file).map_err(io_err)?;
            blobs.entry(hash.clone()).or_insert(BlobSource::File {
                path: item.path(),
                // The OPENED file's size, not the earlier lstat's: this is
                // what the byte budget charges for the bytes just hashed.
                len: opened.len(),
            });
            *files += 1;
            (
                TreeTarget::Blob(BlobHash(hash.clone())),
                TreeTarget::Blob(BlobHash(hash)),
            )
        };
        let mode = Some(meta.permissions().mode() & 0o7777);
        id_entries.push(TreeEntry {
            name: name.clone(),
            target: id_target,
            mode,
            mtime_ms: None,
        });
        entries.push(TreeEntry {
            name,
            target,
            mode,
            mtime_ms: mtime_ms(&meta),
        });
    }

    let identity = scarab_storage::content_identity_of(&id_entries)?;
    let (hash, bytes) = canonical_tree(entries)?;
    trees.push((hash.0.clone(), bytes));
    Ok((hash.0, identity.0))
}

/// Name a non-regular file type for the scan's refusal message. `lstat` already
/// separated symlinks and directories out, so what reaches this is the zoo
/// `read` can hang on or misrepresent.
fn non_regular_kind(t: &std::fs::FileType) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    if t.is_fifo() {
        "a FIFO"
    } else if t.is_socket() {
        "a socket"
    } else if t.is_block_device() {
        "a block device"
    } else if t.is_char_device() {
        "a character device"
    } else {
        "a non-regular file"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A non-regular file in the workspace must FAIL the scan with an error
    /// naming the path — never hang (`read` on a writer-less FIFO blocks
    /// forever and nothing times the drain exec out) and never be silently
    /// skipped (a skipped file would publish a narrower snapshot as the
    /// Attempt's authoritative evidence). A unix socket is the stand-in here
    /// because `std` can create one without a libc dance; the branch under
    /// test is the same for FIFOs and device nodes.
    #[test]
    fn scan_refuses_a_non_regular_file_naming_the_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("ok.txt"), b"fine").expect("write");
        let sock_path = dir.path().join("weird.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("bind socket");

        let msg = match scan_dir(dir.path()) {
            Ok(_) => panic!("a socket must refuse the scan"),
            Err(e) => e.to_string(),
        };
        assert!(
            msg.contains("weird.sock"),
            "the error must name the offending path, got: {msg}"
        );
        assert!(
            msg.contains("socket"),
            "the error must name the file type, got: {msg}"
        );
    }

    /// Symlinks are recorded as symlinks (never followed, never refused) —
    /// pinned next to the non-regular refusal so the two branches cannot be
    /// conflated: a link to ANYWHERE is scannable, a FIFO is not.
    #[test]
    fn scan_records_a_symlink_without_following_or_refusing_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::os::unix::fs::symlink("/nowhere/in/particular", dir.path().join("link"))
            .expect("symlink");
        let scan = scan_dir(dir.path()).expect("a dangling symlink scans fine");
        assert_eq!(scan.files, 1);
    }
}
