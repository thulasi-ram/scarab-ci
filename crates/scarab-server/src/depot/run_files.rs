//! [`RunFileDepot`]: this process's client that stores a Run's file inputs
//! in the Data Depot (ADR 0096 §3) before the Run starts.
//!
//! A file input's bytes are stored as a normal drain under the Run's own
//! fence `(run, "param:<name>@<path>", "")`
//! ([`run_file_fence_step`], [`RUN_FILE_FENCE_ATTEMPT`]): the blob, one tree
//! per path segment, then the drain record, which seals the fence's packs.
//! From then on the Depot's retention treats it as any other drain of the
//! Run: it expires with the Run's other fences.

use std::time::Duration;

use scarab_executor_k8s::workspace_token::{self, Fence};
use scarab_storage::{
    content_identity_of, BlobHash, Cas, ChunkedRead, StorageError, TreeEntry, TreeHash, TreeTarget,
};
use scarab_workspace_client::{
    run_file_fence_step, DrainPostOutcome, DrainRecord, HttpTuning, WorkspaceClient,
    RUN_FILE_FENCE_ATTEMPT,
};

/// Lifetime of the fence token [`RunFileDepot::store`] mints for one file:
/// longer than the store may take ([`STORE_BUDGET`]) plus clock skew.
const RUN_FILE_TOKEN_TTL_SECS: i64 = 900;

/// How long storing one file may take, retries included. A Depot that does
/// not answer fails the Run's creation within it, so a dispatch never hangs.
const STORE_BUDGET: Duration = Duration::from_secs(30);

/// The mode a file input's file is stored with: an ordinary file, read and
/// written by its owner, read by everyone else.
const FILE_MODE: u32 = 0o644;

/// Fail FAST (ticket e140121): this process's Depot calls sit in front of a
/// cold-tier fallback (Browse) or a caller waiting on an HTTP answer (a
/// dispatch). The in-Pod helpers keep the patient lib defaults.
pub(super) fn fail_fast() -> HttpTuning {
    HttpTuning {
        connect: Duration::from_secs(2),
        read_idle: Duration::from_secs(10),
    }
}

/// Unix seconds now, as a token's `exp` counts.
pub(super) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Stores a Run's file inputs in the Data Depot (ADR 0096 §3). It holds the
/// Depot's URL and the workspace token secret, and mints one fence token per
/// file, in-process: the token never leaves this process.
pub struct RunFileDepot {
    url: String,
    token_secret: Vec<u8>,
}

impl std::fmt::Debug for RunFileDepot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunFileDepot")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl RunFileDepot {
    /// A store for the Depot at `url`, minting tokens with `token_secret`.
    pub fn new(url: impl Into<String>, token_secret: Vec<u8>) -> Self {
        Self {
            url: url.into(),
            token_secret,
        }
    }

    /// Store `bytes` as the file at `path` for file input `param` of `run`,
    /// and answer the tree root that holds it. The root is a function of
    /// `(path, bytes)` only (no mtime is recorded), so the same file at the
    /// same path dedups across Runs.
    ///
    /// Drained under the fence `(run, "param:<param>@<path>", "")` with a
    /// `read`-scope token minted for that fence alone, which may write
    /// content and post the fence's record, and names no root to read. A
    /// record already standing under the fence (a retried store) counts as
    /// stored. The whole store is bounded by 30 seconds: a Depot that does
    /// not answer is an error, and the Run's creation fails.
    pub async fn store(
        &self,
        run: &str,
        param: &str,
        path: &str,
        bytes: &[u8],
    ) -> Result<TreeHash, StorageError> {
        match tokio::time::timeout(STORE_BUDGET, self.store_unbounded(run, param, path, bytes))
            .await
        {
            Ok(stored) => stored,
            Err(_) => Err(StorageError::Backend(format!(
                "the Data Depot did not store the file within {} seconds",
                STORE_BUDGET.as_secs()
            ))),
        }
    }

    async fn store_unbounded(
        &self,
        run: &str,
        param: &str,
        path: &str,
        bytes: &[u8],
    ) -> Result<TreeHash, StorageError> {
        let fence = Fence {
            run: run.to_string(),
            step: run_file_fence_step(param, path),
            attempt: RUN_FILE_FENCE_ATTEMPT.to_string(),
        };
        let secret = self.token_secret.clone();
        let client = WorkspaceClient::with_minted_token_tuned(
            self.url.clone(),
            move || {
                workspace_token::mint(
                    &secret,
                    &workspace_token::step_claims(
                        fence.clone(),
                        unix_now() + RUN_FILE_TOKEN_TTL_SECS,
                        Vec::new(),
                    ),
                )
            },
            fail_fast(),
        );

        let (root, identity) = put_file_tree(&client, path, bytes).await?;
        let record = DrainRecord {
            root: root.0.clone(),
            pruned_root: None,
            identity: Some(identity.0),
            files: 1,
            tree_bytes: 0,
            blobs_uploaded: 1,
            bytes_uploaded: bytes.len() as u64,
            have_hits: 0,
            ingest_ms: 0,
            prune_ms: 0,
            cache_roots: Default::default(),
            error: None,
        };
        post_record(&client, &record).await?;
        Ok(root)
    }
}

/// Put `bytes` and the trees that place it at `path`, bottom-up, each
/// through the fenced client so the fence's ledger holds them (the Depot
/// checks the record's closure against it). Answers the root and its
/// content identity, computed beside it.
async fn put_file_tree(
    client: &WorkspaceClient,
    path: &str,
    bytes: &[u8],
) -> Result<(TreeHash, TreeHash), StorageError> {
    let mut segments: Vec<&str> = path.split('/').collect();
    let leaf = segments
        .pop()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| StorageError::Backend(format!("`{path}` names no file")))?;
    let blob = put_blob_when_room(client, bytes).await?;
    let mut entry = TreeEntry {
        mode: Some(FILE_MODE),
        ..TreeEntry::new(leaf, TreeTarget::Blob(blob))
    };
    // The same entry naming each sub-tree by its identity, for the root's.
    let mut identity_entry = entry.clone();
    loop {
        let tree = client.put_tree(vec![entry]).await?;
        let identity = content_identity_of(&[identity_entry])?;
        match segments.pop() {
            Some(segment) => {
                entry = TreeEntry::new(segment, TreeTarget::Tree(tree));
                identity_entry = TreeEntry::new(segment, TreeTarget::Tree(identity));
            }
            None => return Ok((tree, identity)),
        }
    }
}

/// Put the file's blob, retrying while the Depot answers 503 or 429: a
/// replica whose blob PUT budget is full answers 503 after a few seconds'
/// wait, and that is load, not a failure of this Run. The caller's time bound
/// ([`STORE_BUDGET`]) ends the retries. Tree PUTs are not budgeted and go
/// once.
async fn put_blob_when_room(
    client: &WorkspaceClient,
    bytes: &[u8],
) -> Result<BlobHash, StorageError> {
    let mut pause = Duration::from_millis(500);
    loop {
        match client.put_blob(bytes).await {
            Err(StorageError::Status { status, body }) if status == 503 || status == 429 => {
                tracing::debug!(status, %body, "run file: the Data Depot is busy, retrying");
                tokio::time::sleep(pause).await;
                pause = std::cmp::min(pause * 2, Duration::from_secs(4));
            }
            other => return other,
        }
    }
}

/// Post the fence's drain record, as `scarab-wsfetch` does: a record
/// already standing under the fence is stored, and the Depot's retryable
/// `drain_state_incomplete` 422 (a blob may still sit in another replica's
/// tail pack for its idle linger) is retried with backoff until the caller's
/// time bound.
async fn post_record(client: &WorkspaceClient, record: &DrainRecord) -> Result<(), StorageError> {
    let mut pause = Duration::from_millis(500);
    loop {
        match client.post_drain_record_classified(record).await? {
            DrainPostOutcome::Posted | DrainPostOutcome::AlreadyPosted => return Ok(()),
            DrainPostOutcome::StateIncomplete(detail) => {
                tracing::debug!(%detail, "run file: drain state incomplete, retrying");
                tokio::time::sleep(pause).await;
                pause = std::cmp::min(pause * 2, Duration::from_millis(2_500));
            }
        }
    }
}

/// Why [`read_run_file`] read no file.
#[derive(Debug)]
pub(crate) enum ReadFailed {
    /// No entry at the path.
    NoEntry,
    /// The tree or the blob is gone: the store answered NotFound (the
    /// Run's fences expired).
    Expired,
    /// The store did not answer. Its text may name the Data Depot's
    /// address, so it is logged, never sent.
    Store(StorageError),
}

/// The blob at `path` under `root`, read through `cas`. Read a Run's file
/// through a store that reports a Data Depot outage as an error, not as
/// NotFound (the server's widening store, else its workspace store), so an
/// outage is never taken for an expired file.
pub(crate) async fn read_run_file(
    cas: &dyn Cas,
    root: TreeHash,
    path: &str,
) -> Result<Vec<u8>, ReadFailed> {
    let blob = run_file_blob(cas, root, path).await?;
    cas.get_blob(&blob).await.map_err(read_failed)
}

/// [`read_run_file`] for a caller that passes the bytes on: the blob's
/// address, and the blob read in chunks. A blob that is gone is
/// [`ReadFailed::Expired`] here, before any chunk; an error from a later
/// chunk is the caller's to handle.
pub(crate) async fn open_run_file(
    cas: &dyn Cas,
    root: TreeHash,
    path: &str,
) -> Result<(BlobHash, ChunkedRead), ReadFailed> {
    let blob = run_file_blob(cas, root, path).await?;
    let read = cas.open_blob(&blob).await.map_err(read_failed)?;
    Ok((blob, read))
}

/// A store error as a [`ReadFailed`]: NotFound is an expired file.
fn read_failed(e: StorageError) -> ReadFailed {
    match e {
        StorageError::NotFound => ReadFailed::Expired,
        other => ReadFailed::Store(other),
    }
}

/// The address of the blob at `path` under `root`.
async fn run_file_blob(cas: &dyn Cas, root: TreeHash, path: &str) -> Result<BlobHash, ReadFailed> {
    let mut cursor = TreeTarget::Tree(root);
    for seg in path.split('/').filter(|s| !s.is_empty()) {
        let TreeTarget::Tree(tree) = cursor else {
            return Err(ReadFailed::NoEntry);
        };
        cursor = cas
            .tree_entries(&tree)
            .await
            .map_err(read_failed)?
            .into_iter()
            .find(|e| e.name == seg)
            .ok_or(ReadFailed::NoEntry)?
            .target;
    }
    match cursor {
        TreeTarget::Blob(blob) => Ok(blob),
        TreeTarget::Tree(_) => Err(ReadFailed::NoEntry),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    use axum::http::{Method, StatusCode, Uri};

    use super::*;

    /// A Depot whose blob PUT budget is full answers 503; the Run file store
    /// waits and puts again instead of failing the Run's creation. The stand-in
    /// Depot answers 503 to the first blob PUT and 201 to the next. It is one
    /// fallback handler rather than a routed table, so it never counts as a
    /// route the step-up guard must classify.
    #[tokio::test]
    async fn a_busy_depot_is_retried_until_it_takes_the_blob() {
        let puts = Arc::new(AtomicU32::new(0));
        let counter = puts.clone();
        let app = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let counter = counter.clone();
            async move {
                if method != Method::PUT || !uri.path().starts_with("/v1/cas/blobs/") {
                    return StatusCode::NOT_FOUND;
                }
                if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::CREATED
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move { axum::serve(listener, app).await });

        let client = WorkspaceClient::new(format!("http://{addr}"), "token");
        let blob = put_blob_when_room(&client, b"file bytes")
            .await
            .expect("stored after the 503");
        assert_eq!(blob.0, scarab_storage::sha256_hex(b"file bytes"));
        assert_eq!(
            puts.load(Ordering::SeqCst),
            2,
            "one 503, then the PUT that landed"
        );
    }
}
