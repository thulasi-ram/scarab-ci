//! The Upload sweep under the retention leader lease, on the in-memory
//! store with an injected clock.

use std::sync::Arc;

use scarab_engine::ports::{SignedInVia, Upload, UploadStore, UPLOAD_SWEEP_GRACE_MS};
use scarab_engine::{Clock, RunId, Timestamp};
use scarab_server::retention::sweep_uploads;
use scarab_storage::ObjectStore;
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

const NOW: i64 = 10_000_000_000;

fn upload(id: &str, expires_at: i64, claimed: Option<&str>) -> Upload {
    Upload {
        id: id.into(),
        org: "acme".into(),
        project: "Web".into(),
        object_key: format!("uploads/{id}"),
        sha256: "0".repeat(64),
        size: 1,
        filename: "f".into(),
        uploader: "wes".into(),
        signed_in_via: SignedInVia::Session,
        api_token_id: None,
        created_at: Timestamp(expires_at - 1),
        expires_at: Timestamp(expires_at),
        claimed_by_run: claimed.map(|r| RunId(r.into())),
    }
}

/// An unclaimed Upload past its expiry and the grace goes with its object;
/// one inside the grace stays, and so does a claimed one, however old.
/// Kills: a sweep without the grace (a claim on a replica whose clock is
/// behind finds its Upload gone), one that deletes claimed Uploads or
/// their objects, or one that leaves the object of a deleted row.
#[tokio::test]
async fn the_sweep_deletes_expired_unclaimed_uploads_after_the_grace() {
    let clock = Arc::new(FakeClock::new(NOW));
    let db = InMemoryDb::new();
    db.use_clock(clock.clone());
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    for u in [
        upload("gone", NOW - UPLOAD_SWEEP_GRACE_MS - 1, None),
        upload("in-grace", NOW - 1, None),
        upload("claimed", NOW - 10 * UPLOAD_SWEEP_GRACE_MS, Some("r1")),
    ] {
        store.put(&u.object_key, b"x".to_vec()).await.unwrap();
        db.insert_upload(&u).await.unwrap();
    }
    let clock: Arc<dyn Clock> = clock;

    let n = sweep_uploads(&db, &store, &clock, "replica-a")
        .await
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(db.upload("gone").await.unwrap(), None);
    assert!(store.get("uploads/gone").await.is_err(), "the object stays");
    for kept in ["in-grace", "claimed"] {
        assert!(db.upload(kept).await.unwrap().is_some(), "{kept}");
        assert!(
            store.get(&format!("uploads/{kept}")).await.is_ok(),
            "{kept}"
        );
    }

    // Another replica, not the leader, deletes nothing.
    db.insert_upload(&upload("later", NOW - UPLOAD_SWEEP_GRACE_MS - 1, None))
        .await
        .unwrap();
    let n = sweep_uploads(&db, &store, &clock, "replica-b")
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert!(db.upload("later").await.unwrap().is_some());
}
