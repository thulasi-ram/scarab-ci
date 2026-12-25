//! A durable PUT whose handler future is dropped while its pack part uploads
//! (flow audit H1, 0.25.0). hyper drops a handler when its connection
//! closes; the client times out and retries the PUT under the same fence.

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetRange, GetResult, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore as OsObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult,
    UploadPart,
};
use tokio::sync::Notify;

use scarab_executor_k8s::workspace_token::Fence;
use scarab_storage_s3::pack::{FinishedPack, PackMemberKind, PACK_PART_BYTES};
use scarab_storage_s3::S3Storage;

use super::TestPg;
use crate::depot::workspaced::pack::{pack_append, pack_session};
use crate::depot::workspaced::{fence_key, hash_hex, open_state, WorkspaceState, WsError};

/// The local backend, slow where a test arms it.
///
/// - `stall_next_part`: the next part handed to a multipart upload takes its
///   slot (S3 numbers parts as they are handed over) and its upload never
///   finishes: the object store is slow and the client gives up first.
/// - `fail_next_part`: the upload of the next part returns an error, as when
///   the store closes the connection.
/// - `before_commit`: the next commit pack is stored only after this work is
///   done.
/// - `before_read`: the next read is answered only after this work is done.
/// - `largest_read`: the most bytes one ranged read asked for.
/// - `down_for`: every read of this key fails as if the store did not answer.
#[derive(Debug)]
pub(super) struct StallingStore {
    inner: Arc<dyn OsObjectStore>,
    stall_next_part: Arc<AtomicBool>,
    fail_next_part: Arc<AtomicBool>,
    stalled: Arc<Notify>,
    pub(super) before_commit: Arc<OnceBefore>,
    pub(super) before_read: Arc<OnceBefore>,
    pub(super) largest_read: Arc<AtomicU64>,
    /// How often it was asked for the size of an object.
    pub(super) heads: Arc<AtomicU64>,
    pub(super) down_for: Arc<Mutex<Option<String>>>,
}

impl StallingStore {
    pub(super) fn over(dir: &std::path::Path) -> Self {
        Self {
            inner: Arc::new(
                object_store::local::LocalFileSystem::new_with_prefix(dir).expect("local backend"),
            ),
            stall_next_part: Arc::default(),
            fail_next_part: Arc::default(),
            stalled: Arc::default(),
            before_commit: Arc::default(),
            before_read: Arc::default(),
            largest_read: Arc::default(),
            heads: Arc::default(),
            down_for: Arc::default(),
        }
    }
}

/// One-shot work for [`StallingStore::before_commit`] and
/// [`StallingStore::before_read`].
#[derive(Default)]
pub(super) struct OnceBefore(Mutex<Option<BoxFuture<'static, ()>>>);

impl OnceBefore {
    pub(super) fn run(&self, work: impl Future<Output = ()> + Send + 'static) {
        *self.0.lock().expect("work") = Some(Box::pin(work));
    }

    fn take(&self) -> Option<BoxFuture<'static, ()>> {
        self.0.lock().expect("work").take()
    }
}

impl fmt::Debug for OnceBefore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OnceBefore")
    }
}

impl fmt::Display for StallingStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StallingStore({})", self.inner)
    }
}

#[async_trait]
impl OsObjectStore for StallingStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        if location.as_ref().contains("/commit") {
            if let Some(work) = self.before_commit.take() {
                work.await;
            }
        }
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        Ok(Box::new(StallingUpload {
            inner: self.inner.put_multipart_opts(location, opts).await?,
            stall_next_part: self.stall_next_part.clone(),
            fail_next_part: self.fail_next_part.clone(),
            stalled: self.stalled.clone(),
        }))
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        if let Some(work) = self.before_read.take() {
            work.await;
        }
        self.heads
            .fetch_add(u64::from(options.head), Ordering::SeqCst);
        if let Some(GetRange::Bounded(range)) = &options.range {
            let len = range.end - range.start;
            self.largest_read.fetch_max(len, Ordering::SeqCst);
        }
        let down = self.down_for.lock().expect("down_for").clone();
        if down.as_deref() == Some(location.as_ref()) {
            return Err(object_store::Error::Generic {
                store: "test",
                source: "the store does not answer".into(),
            });
        }
        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<Path>>,
    ) -> BoxStream<'static, object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[derive(Debug)]
struct StallingUpload {
    inner: Box<dyn MultipartUpload>,
    stall_next_part: Arc<AtomicBool>,
    fail_next_part: Arc<AtomicBool>,
    stalled: Arc<Notify>,
}

#[async_trait]
impl MultipartUpload for StallingUpload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        let part = self.inner.put_part(data);
        if self.stall_next_part.swap(false, Ordering::SeqCst) {
            drop(part);
            self.stalled.notify_one();
            return Box::pin(futures::future::pending());
        }
        if self.fail_next_part.swap(false, Ordering::SeqCst) {
            drop(part);
            return Box::pin(futures::future::ready(Err(object_store::Error::Generic {
                store: "test",
                source: "the store closed the connection".into(),
            })));
        }
        part
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        self.inner.complete().await
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        self.inner.abort().await
    }
}

/// A Depot over a [`StallingStore`] and a throwaway database.
struct Cut {
    state: WorkspaceState,
    cold: Arc<S3Storage>,
    stall_next_part: Arc<AtomicBool>,
    fail_next_part: Arc<AtomicBool>,
    stalled: Arc<Notify>,
    fence: Fence,
    _tmp: tempfile::TempDir,
    _pg: TestPg,
}

impl Cut {
    async fn start() -> Option<Self> {
        let pg = TestPg::provision().await?;
        let tmp = tempfile::tempdir().expect("tempdir");
        let warm_dir = tmp.path().join("warm");
        let cold_dir = tmp.path().join("cold");
        std::fs::create_dir_all(&warm_dir).expect("mkdir warm");
        std::fs::create_dir_all(&cold_dir).expect("mkdir cold");
        let store = StallingStore::over(&cold_dir);
        let stall_next_part = store.stall_next_part.clone();
        let fail_next_part = store.fail_next_part.clone();
        let stalled = store.stalled.clone();
        let cold = Arc::new(S3Storage::with_backend("stalling", Arc::new(store)));
        let state = open_state(
            &warm_dir,
            cold.clone(),
            b"export-secret".to_vec(),
            pg.pool.clone(),
        )
        .expect("open the workspace state");
        Some(Self {
            state,
            cold,
            stall_next_part,
            fail_next_part,
            stalled,
            fence: Fence {
                run: "r-cut".into(),
                step: "build".into(),
                attempt: "a1".into(),
            },
            _tmp: tmp,
            _pg: pg,
        })
    }

    /// A durable PUT of `data` reaching the pack, as the blob route sends it.
    async fn put(&self, data: &[u8]) {
        self.try_put(data).await.expect("the PUT is filed");
    }

    async fn try_put(&self, data: &[u8]) -> Result<(), WsError> {
        pack_append(
            &self.state,
            &self.fence,
            PackMemberKind::Blob,
            &hash_hex(data),
            data,
        )
        .await
    }

    /// Run `work` until the next part handed to the store stalls, then drop
    /// it, as hyper drops a handler whose connection closed.
    async fn cut_off<F: Future>(&self, work: F) {
        self.stall_next_part.store(true, Ordering::SeqCst);
        tokio::pin!(work);
        tokio::select! {
            _ = &mut work => panic!("the stalled work must not finish"),
            () = self.stalled.notified() => {}
        }
    }

    async fn seal(&self) -> FinishedPack {
        let session = pack_session(&self.state, &fence_key(&self.fence));
        let mut session = session.lock().await;
        session.seal_open().await.expect("seal the pack");
        session.sealed.last().cloned().expect("a sealed pack")
    }

    /// The sealed pack holds exactly `want`, in order, and each member
    /// ranges back to its own bytes.
    async fn assert_holds(&self, sealed: &FinishedPack, want: &[&[u8]]) {
        let got: Vec<&str> = sealed.members.iter().map(|m| m.address.as_str()).collect();
        let want_addresses: Vec<String> = want
            .iter()
            .map(|d| format!("sha256:{}", hash_hex(d)))
            .collect();
        assert_eq!(got, want_addresses, "the sealed pack's members");
        for (member, data) in sealed.members.iter().zip(want) {
            let bytes = self
                .cold
                .get_range(&sealed.key, member.offset, member.len)
                .await
                .expect("ranged read");
            assert!(
                bytes == *data,
                "member {} must range back to its own bytes",
                member.address
            );
        }
    }
}

fn big_blob() -> Vec<u8> {
    (0..PACK_PART_BYTES + PACK_PART_BYTES / 2)
        .map(|i| (i % 251) as u8)
        .collect()
}

/// A blob is filed; the first try of the next, larger than a part, is
/// dropped while its first part uploads. The drain then sends the earlier
/// blob again (its record is refused while the blob is in no sealed pack),
/// retries the cut one and sends one more. The sealed pack must hold all
/// three and range back to exactly their bytes.
///
/// Mutations killed: keep the writer in the session while its append
/// awaits (the 0.24.0 shape): the retry is filed into the writer that lost
/// a part, so the readback fails, or the size check in `PackWriter::finish`
/// fails the seal. Keep the cut writer's earlier members in `packed`: the
/// earlier blob's second PUT is skipped as already packed, and the pack
/// lacks it.
#[tokio::test]
async fn a_put_dropped_mid_part_upload_leaves_no_corrupt_pack() {
    let Some(cut) = Cut::start().await else {
        return;
    };
    let (first, big, last) = (
        b"filed before the cut".to_vec(),
        big_blob(),
        b"after".to_vec(),
    );

    cut.put(&first).await;
    let fence = cut.fence.clone();
    let big_hex = hash_hex(&big);
    cut.cut_off(pack_append(
        &cut.state,
        &fence,
        PackMemberKind::Blob,
        &big_hex,
        &big,
    ))
    .await;
    cut.put(&first).await;
    cut.put(&big).await;
    cut.put(&last).await;

    let sealed = cut.seal().await;
    cut.assert_holds(&sealed, &[&first, &big, &last]).await;
}

/// A seal dropped while the pack's last part uploads forgets the pack's
/// members, so the drain's next PUTs of them are filed into a new pack and
/// the next seal holds them.
///
/// Mutation killed: keep the members in `packed` when a seal is cut off.
/// The next PUTs are skipped as already packed, nothing is open, and the
/// next seal has no pack to seal.
#[tokio::test]
async fn a_seal_dropped_mid_upload_forgets_its_members() {
    let Some(cut) = Cut::start().await else {
        return;
    };
    let (a, b) = (b"first".to_vec(), b"second".to_vec());
    cut.put(&a).await;
    cut.put(&b).await;

    let session = pack_session(&cut.state, &fence_key(&cut.fence));
    {
        let mut guard = session.lock().await;
        cut.cut_off(guard.seal_open()).await;
    }
    assert!(
        session.lock().await.sealed.is_empty(),
        "the cut-off seal left nothing sealed"
    );

    cut.put(&a).await;
    cut.put(&b).await;
    let sealed = cut.seal().await;
    cut.assert_holds(&sealed, &[&a, &b]).await;
}

/// The object store refuses one part, once while a blob is filed and once
/// while the pack is sealed. The caller sees the error, no pack is sealed
/// from what was left, and the client's next PUTs file every member again.
///
/// Mutation killed: keep the writer whose part failed. The retried blob is
/// filed behind a missing part, so the readback or the size check in
/// `PackWriter::finish` fails.
#[tokio::test]
async fn a_part_the_store_refuses_leaves_no_corrupt_pack() {
    let Some(cut) = Cut::start().await else {
        return;
    };
    let (first, big) = (b"filed before the error".to_vec(), big_blob());
    let session = pack_session(&cut.state, &fence_key(&cut.fence));

    cut.put(&first).await;
    cut.fail_next_part.store(true, Ordering::SeqCst);
    let refused = cut
        .try_put(&big)
        .await
        .expect_err("the PUT must report the refused part");
    let refused = format!("{refused:?}");
    assert!(refused.contains("closed the connection"), "{refused}");
    cut.put(&first).await;
    cut.put(&big).await;

    cut.fail_next_part.store(true, Ordering::SeqCst);
    session
        .lock()
        .await
        .seal_open()
        .await
        .expect_err("the last part was refused");
    assert!(
        session.lock().await.sealed.is_empty(),
        "nothing sealed from a refused upload"
    );

    cut.put(&first).await;
    cut.put(&big).await;
    let sealed = cut.seal().await;
    cut.assert_holds(&sealed, &[&first, &big]).await;
}
