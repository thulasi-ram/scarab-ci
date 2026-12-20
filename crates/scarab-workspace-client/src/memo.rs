//! [`MemoCas`]: a [`Cas`] over a [`WorkspaceClient`] that serves trees the
//! scan just wrote from memory.

use async_trait::async_trait;
use scarab_storage::{BlobHash, Cas, ChunkedRead, Snapshot, StorageError, TreeEntry, TreeHash};

use crate::canonical::canonical_tree;
use crate::client::WorkspaceClient;

/// A [`Cas`] over a [`WorkspaceClient`] that serves `tree_entries` from an
/// in-memory canonical-bytes memo, falling through to HTTP only on a miss.
///
/// The drain helper's prune+identity walk (`scarab_storage::prune_tree`,
/// `scarab_storage::content_identity`) reads trees the scan canonicalised
/// **moments ago in this very process** — paying an HTTP round-trip per
/// directory to read our own bytes back would re-grow, one grain coarser, the
/// sequential walk ADR-0061 s2 deleted. So the memo is seeded from
/// [`IngestReport::trees`], and every tree this wrapper *writes* (the
/// prune-minted rebuilds) is inserted too, because `content_identity` reads
/// them right back.
///
/// Writes are never elided: `put_tree` always goes through to the client, so
/// the Depot's warm tier and the fence's write ledger see every pruned tree —
/// the ledger is what lets the posted `pruned_root` validate, and it also
/// covers auth for any residual fall-through read.
pub struct MemoCas<'a> {
    client: &'a WorkspaceClient,
    /// tree hash → canonical bytes. `std::sync::Mutex`, never held across an
    /// `.await` — lock, clone, drop.
    memo: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
}

impl<'a> MemoCas<'a> {
    /// Wrap `client`, pre-seeding the memo — normally with
    /// [`IngestReport::trees`].
    pub fn new(client: &'a WorkspaceClient, trees: Vec<(String, Vec<u8>)>) -> Self {
        Self {
            client,
            memo: std::sync::Mutex::new(trees.into_iter().collect()),
        }
    }
}

#[async_trait]
impl Cas for MemoCas<'_> {
    async fn put_blob(&self, data: &[u8]) -> Result<BlobHash, StorageError> {
        self.client.put_blob(data).await
    }

    async fn get_blob(&self, hash: &BlobHash) -> Result<Vec<u8>, StorageError> {
        self.client.get_blob(hash).await
    }

    async fn open_blob(&self, hash: &BlobHash) -> Result<ChunkedRead, StorageError> {
        self.client.open_blob(hash).await
    }

    async fn put_tree(&self, entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError> {
        // Canonicalise HERE with the same one definition the client uses, so
        // the memo's bytes are the bytes the hash addresses — then write
        // through. The client re-canonicalises to the identical bytes
        // (`scarab_storage::canonical_tree` both times); one redundant sort is
        // nothing next to the round-trip it rides on.
        let (hash, bytes) = canonical_tree(entries.clone())?;
        self.client.put_tree(entries).await?;
        self.memo
            .lock()
            .expect("memo mutex poisoned")
            .insert(hash.0.clone(), bytes);
        Ok(hash)
    }

    async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError> {
        let cached = self
            .memo
            .lock()
            .expect("memo mutex poisoned")
            .get(&hash.0)
            .cloned();
        if let Some(bytes) = cached {
            return serde_json::from_slice(&bytes)
                .map_err(|e| StorageError::Backend(format!("memoised tree unparseable: {e}")));
        }
        // A residual read (a sub-tree kept whole by an earlier snapshot, say):
        // fall through to HTTP — the fence's ledger covers the auth — and
        // memoise so the walk pays for it once.
        let entries = self.client.tree_entries(hash).await?;
        let (rehash, bytes) = canonical_tree(entries.clone())?;
        self.memo
            .lock()
            .expect("memo mutex poisoned")
            .insert(rehash.0, bytes);
        Ok(entries)
    }

    async fn materialize(&self, tree: &TreeHash, path: &str) -> Result<(), StorageError> {
        self.client.materialize(tree, path).await
    }

    async fn ingest(&self, path: &str) -> Result<Snapshot, StorageError> {
        self.client.ingest(path).await
    }
}
