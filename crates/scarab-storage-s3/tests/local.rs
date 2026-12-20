//! Round-trip the ObjectStore port against the local-filesystem backend — the
//! dev/CI object store that needs no MinIO (ADR-0016 wiring). No Docker required.

use std::sync::atomic::{AtomicU32, Ordering};

use scarab_storage::{ObjectStore, StorageError};
use scarab_storage_s3::S3Storage;

static N: AtomicU32 = AtomicU32::new(0);

fn temp_dir() -> std::path::PathBuf {
    let n = N.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!("scarab-oss-{}-{}", std::process::id(), n))
}

#[tokio::test]
async fn put_get_delete_round_trip() {
    let dir = temp_dir();
    let store = S3Storage::local(&dir).expect("build local object store");

    let key = "logs/run-1/build/a1/00000000.gz";
    let data = b"compressed-log-bytes".to_vec();

    store.put(key, data.clone()).await.expect("put");
    let got = store.get(key).await.expect("get");
    assert_eq!(got, data);

    store.delete(key).await.expect("delete");
    assert!(matches!(store.get(key).await, Err(StorageError::NotFound)));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_key_is_not_found() {
    let dir = temp_dir();
    let store = S3Storage::local(&dir).expect("build local object store");
    assert!(matches!(
        store.get("nope").await,
        Err(StorageError::NotFound)
    ));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A chunked read of a 100 KiB object: the length is known before the
/// first chunk, the bytes come in several chunks, and together they are the
/// object. A missing key is `NotFound` from `open`, before any chunk. A blob
/// whose file was changed on disk ends with `HashMismatch` before all of its
/// bytes are handed out.
/// Kills: an `open` that reads the whole object first (one chunk); a length
/// that is not the object's; a blob read that hands out every byte before
/// checking the hash.
#[tokio::test]
async fn a_chunked_read_streams_the_object_and_checks_a_blob() {
    use scarab_storage::Cas;

    let dir = temp_dir();
    let store = S3Storage::local(&dir).expect("build local object store");
    let data: Vec<u8> = (0..100 * 1024).map(|i| (i % 251) as u8).collect();
    store.put("artifacts/big.bin", data.clone()).await.unwrap();

    let mut read = store.open("artifacts/big.bin").await.expect("open");
    assert_eq!(read.size(), Some(data.len() as u64));
    let mut got = Vec::new();
    let mut chunks = 0;
    while let Some(chunk) = read.next_chunk().await.unwrap() {
        got.extend_from_slice(&chunk);
        chunks += 1;
    }
    assert_eq!(got, data);
    assert!(chunks > 1, "read in {chunks} chunk(s)");
    assert!(matches!(
        store.open("nope").await,
        Err(StorageError::NotFound)
    ));

    let blob = store.put_blob(&data).await.unwrap();
    assert_eq!(
        store
            .open_blob(&blob)
            .await
            .unwrap()
            .read_to_end()
            .await
            .unwrap(),
        data
    );
    let mut changed = data.clone();
    changed[data.len() - 1] ^= 1;
    std::fs::write(dir.join("blobs").join(&blob.0), &changed).unwrap();
    let mut read = store.open_blob(&blob).await.expect("open_blob");
    let mut handed_out = 0;
    let end = loop {
        match read.next_chunk().await {
            Ok(Some(chunk)) => handed_out += chunk.len(),
            other => break other,
        }
    };
    assert!(matches!(end, Err(StorageError::HashMismatch)), "{end:?}");
    assert!(handed_out < data.len(), "every byte was handed out");

    let _ = std::fs::remove_dir_all(&dir);
}
