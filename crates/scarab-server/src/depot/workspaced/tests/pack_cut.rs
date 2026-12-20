//! A durable PUT whose handler future is dropped while its pack part uploads
//! (flow audit H1, 0.25.0). hyper drops a handler when its connection
//! closes; the client times out and retries the PUT under the same fence.

use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream::BoxStream;
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore as OsObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult,
    UploadPart,
};
use tokio::sync::Notify;

use scarab_executor_k8s::workspace_token::Fence;
use scarab_storage_s3::pack::{PackMemberKind, PACK_PART_BYTES};
use scarab_storage_s3::S3Storage;

use super::TestPg;
use crate::depot::workspaced::pack::{pack_append, pack_session};
use crate::depot::workspaced::{fence_key, hash_hex, open_state};

/// The local backend, except that once armed, the next part handed to a
/// multipart upload takes its slot (S3 numbers parts as they are handed
/// over) and its upload never finishes: the object store is slow and the
/// client gives up first.
#[derive(Debug)]
struct StallingStore {
    inner: Arc<dyn OsObjectStore>,
    stall_next_part: Arc<AtomicBool>,
    stalled: Arc<Notify>,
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
            stalled: self.stalled.clone(),
        }))
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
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
        part
    }

    async fn complete(&mut self) -> object_store::Result<PutResult> {
        self.inner.complete().await
    }

    async fn abort(&mut self) -> object_store::Result<()> {
        self.inner.abort().await
    }
}

/// The first try of a blob larger than a part is dropped while its first
/// part uploads; the client retries it, then sends the next blob. The
/// sealed pack must range back to exactly those bytes at the offsets its
/// footer records.
///
/// Mutation killed: keep the writer in the session while its append awaits
/// (the 0.24.0 shape). The retry is filed into the writer that lost a
/// part: every offset after the lost part is wrong, so the readback below
/// fails (or, with the size check in `PackWriter::finish`, the seal does).
#[tokio::test]
async fn a_put_dropped_mid_part_upload_leaves_no_corrupt_pack() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let tmp = tempfile::tempdir().expect("tempdir");
    let warm_dir = tmp.path().join("warm");
    let cold_dir = tmp.path().join("cold");
    std::fs::create_dir_all(&warm_dir).expect("mkdir warm");
    std::fs::create_dir_all(&cold_dir).expect("mkdir cold");

    let stall_next_part = Arc::new(AtomicBool::new(false));
    let stalled = Arc::new(Notify::new());
    let store = StallingStore {
        inner: Arc::new(
            object_store::local::LocalFileSystem::new_with_prefix(&cold_dir)
                .expect("local backend"),
        ),
        stall_next_part: stall_next_part.clone(),
        stalled: stalled.clone(),
    };
    let cold = Arc::new(S3Storage::with_backend("stalling", Arc::new(store)));
    let state = open_state(
        &warm_dir,
        cold.clone(),
        b"export-secret".to_vec(),
        pg.pool.clone(),
    )
    .expect("open the workspace state");

    let fence = Fence {
        run: "r-cut".into(),
        step: "build".into(),
        attempt: "a1".into(),
    };
    let big: Vec<u8> = (0..PACK_PART_BYTES + PACK_PART_BYTES / 2)
        .map(|i| (i % 251) as u8)
        .collect();
    let small = b"the next blob".to_vec();
    let (big_hex, small_hex) = (hash_hex(&big), hash_hex(&small));

    // The first try: its part upload never finishes, and the handler's
    // future is dropped as the connection closes.
    stall_next_part.store(true, Ordering::SeqCst);
    {
        let put = pack_append(&state, &fence, PackMemberKind::Blob, &big_hex, &big);
        tokio::pin!(put);
        tokio::select! {
            result = &mut put => panic!(
                "the stalled append must not return (ok: {})",
                result.is_ok()
            ),
            () = stalled.notified() => {}
        }
    }

    // The client's retry, then the drain's next blob.
    pack_append(&state, &fence, PackMemberKind::Blob, &big_hex, &big)
        .await
        .expect("the retried PUT is filed");
    pack_append(&state, &fence, PackMemberKind::Blob, &small_hex, &small)
        .await
        .expect("the next PUT is filed");

    let session = pack_session(&state, &fence_key(&fence));
    let mut session = session.lock().await;
    session.seal_open().await.expect("seal the pack");
    let sealed = session.sealed.last().cloned().expect("a sealed pack");
    drop(session);

    let addresses: Vec<&str> = sealed.members.iter().map(|m| m.address.as_str()).collect();
    assert_eq!(
        addresses,
        [format!("sha256:{big_hex}"), format!("sha256:{small_hex}")],
        "the sealed pack holds the retried blob and the next one, once each"
    );
    for (member, data) in sealed.members.iter().zip([&big, &small]) {
        let got = cold
            .get_range(&sealed.key, member.offset, member.len)
            .await
            .expect("ranged read");
        assert!(
            got == **data,
            "member {} must range back to its own bytes",
            member.address
        );
    }
}
