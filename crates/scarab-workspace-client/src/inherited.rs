//! The drain's inherited-path rule (ADR 0096 §4): at a file input's path, a
//! Step publishes what it inherited from its upstream snapshots, never what it
//! left on the volume.
//!
//! A file input lands in the Step's workspace through a Run-level root. The
//! Step may read it, edit it or delete it; whatever the volume holds at the
//! path, the drain publishes there the entry the last upstream root carried
//! (a tracked repository file, say), or nothing when no upstream root had the
//! path. So the uploaded file never enters a Step snapshot, and a tracked file
//! it shadowed is not wiped for later Steps.
//!
//! The upstream roots are read here, through the Pod's workspace token, with
//! one `/flat` per root (the token admits `/flat` of exactly its claimed
//! roots, not their sub-trees). Each listing is dropped once looked up, so the
//! helper holds one root's listing at a time. The graft only names an upstream
//! **blob**; every tree on the new path is minted through the drain's
//! [`MemoCas`](crate::MemoCas), so it sits in this fence's write ledger, which
//! is what the Depot's drain-record closure rule asks of trees. The Depot also
//! commits a record only when every published blob is durable in the pack
//! index, and an upstream root need not be (one the control plane fed in is
//! cache-only), so a grafted blob the index lacks is read back and PUT into
//! this drain's packs.

use std::collections::{BTreeMap, BTreeSet};

use scarab_storage::content::{FlatDir, FlatManifest};
use scarab_storage::{
    content_identity, replace_at, BlobHash, Cas, PruneError, Snapshot, StorageError, TreeEntry,
    TreeHash, TreeTarget,
};

use crate::client::WorkspaceClient;
use crate::wsfetch_contract::normalise_input_path;

/// What the upstream roots hold at one file input path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inherited {
    /// No upstream root has the path: the drain publishes nothing there.
    Nothing,
    /// The last upstream root with the path has this file or symlink.
    Entry(InheritedEntry),
    /// Upstream root `root` (an index into the upstream list, Run-level roots
    /// left out) has a directory at the path. The fetch refuses a
    /// directory against the Run-level root's file before the Step runs, so
    /// this is skew; the graft refuses it rather than remove the directory.
    Directory { root: usize },
}

/// A file or symlink inherited at a file input path, with the metadata to
/// publish it as the upstream root recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InheritedEntry {
    pub blob: BlobHash,
    /// Byte length, as the upstream listing reports it.
    pub size: u64,
    pub mode: Option<u32>,
    pub mtime_ms: Option<i64>,
    /// The path's parent directories in the same root, outermost first, so a
    /// parent the Step deleted is recreated with its upstream mode and mtime.
    pub parents: Vec<FlatDir>,
}

/// Look up `paths` in each `upstream` root, in order; the last root that has a
/// path wins. One `/flat` per root, each listing dropped after the lookup.
/// Then every found blob the pack index lacks is copied into this client's
/// fence, so the graft publishes only durable blobs.
/// Paths are normalised ([`normalise_input_path`]); an unsafe one is a
/// [`StorageError::Unsupported`], which the drain does not retry.
pub async fn inherited_entries(
    client: &WorkspaceClient,
    upstream: &[TreeHash],
    paths: &[String],
) -> Result<BTreeMap<String, Inherited>, StorageError> {
    let mut found: BTreeMap<String, Inherited> = BTreeMap::new();
    for raw in paths {
        let path = normalise_input_path(raw).map_err(StorageError::Unsupported)?;
        found.insert(path, Inherited::Nothing);
    }
    if found.is_empty() {
        return Ok(found);
    }
    for (i, root) in upstream.iter().enumerate() {
        let manifest = client.flat(root).await?;
        absorb(&mut found, i, &manifest);
    }
    // The graft publishes these blobs, and the Depot commits the record only
    // when every published blob is durable: copy the ones that are not.
    let blobs: BTreeMap<String, u64> = found
        .values()
        .filter_map(|f| match f {
            Inherited::Entry(e) => Some((e.blob.0.clone(), e.size)),
            _ => None,
        })
        .collect();
    client
        .make_durable(&blobs.into_iter().collect::<Vec<_>>())
        .await?;
    Ok(found)
}

/// Fold one upstream root's listing into `found`.
fn absorb(found: &mut BTreeMap<String, Inherited>, root: usize, manifest: &FlatManifest) {
    let ancestors: BTreeSet<String> = found.keys().flat_map(|p| parent_paths(p)).collect();
    let mut dirs: BTreeMap<&str, &FlatDir> = BTreeMap::new();
    for dir in &manifest.dirs {
        if let Some(slot) = found.get_mut(&dir.path) {
            *slot = Inherited::Directory { root };
        } else if ancestors.contains(&dir.path) {
            dirs.insert(dir.path.as_str(), dir);
        }
    }
    // A `Directory` is sticky: a later root's file never replaces it. The
    // order cannot reach a drain anyway: the fetch's `fold_manifests`
    // refuses a directory in one root against a file or symlink at the same
    // path in another (exit 5), and the Run-level root holds a file here, so
    // a Step whose roots mix the two never ran.
    for entry in &manifest.entries {
        let Some(slot) = found.get_mut(&entry.path) else {
            continue;
        };
        if matches!(slot, Inherited::Directory { .. }) {
            continue;
        }
        let parents = parent_paths(&entry.path)
            .map(|p| match dirs.get(p.as_str()) {
                Some(dir) => (*dir).clone(),
                None => FlatDir {
                    path: p,
                    mode: None,
                    mtime_ms: None,
                },
            })
            .collect();
        *slot = Inherited::Entry(InheritedEntry {
            blob: entry.blob.clone(),
            size: entry.size,
            mode: entry.mode,
            mtime_ms: entry.mtime_ms,
            parents,
        });
    }
}

/// `a/b/c` → `a`, `a/b`.
fn parent_paths(path: &str) -> impl Iterator<Item = String> + '_ {
    path.match_indices('/')
        .map(move |(i, _)| path[..i].to_string())
}

/// Apply `inherited` over `base` (the root the drain would publish): each path
/// gets its inherited entry, or loses whatever the Step left there. Returns
/// the new snapshot with its content identity walked, or `None` when nothing
/// changed. Run it over the drain's [`MemoCas`](crate::MemoCas), so minted
/// trees are ledgered and the walk stays in memory.
///
/// Errors: [`PruneError::InheritedPath`] when an upstream root has a directory
/// at a path or the Step replaced a parent directory with a file;
/// [`PruneError::Storage`] / [`PruneError::Identity`] when a tree could not be
/// read or written.
pub async fn publish_inherited(
    cas: &dyn Cas,
    base: &Snapshot,
    inherited: &BTreeMap<String, Inherited>,
) -> Result<Option<Snapshot>, PruneError> {
    let mut root = base.root.clone();
    for (path, found) in inherited {
        root = match found {
            Inherited::Nothing => replace_at(cas, &root, path, None, &[]).await?,
            Inherited::Entry(e) => {
                let entry = TreeEntry {
                    name: String::new(),
                    target: TreeTarget::Blob(e.blob.clone()),
                    mode: e.mode,
                    mtime_ms: e.mtime_ms,
                };
                replace_at(cas, &root, path, Some(entry), &e.parents).await?
            }
            Inherited::Directory { root: i } => {
                return Err(PruneError::InheritedPath(format!(
                    "upstream root {i} (Run-level roots left out) has a directory at file \
                     input path `{path}`; a file input cannot replace a directory"
                )))
            }
        };
    }
    if root == base.root {
        return Ok(None);
    }
    let identity = content_identity(cas, &root)
        .await
        .map_err(PruneError::Identity)?;
    Ok(Some(Snapshot {
        root,
        identity: Some(identity),
    }))
}
