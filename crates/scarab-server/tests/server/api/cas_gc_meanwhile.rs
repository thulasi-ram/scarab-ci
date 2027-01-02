//! What a CAS GC pass makes of a world that changes while it walks: a snapshot
//! that Depot expiry deletes, a root that is recorded again, a Depot that does
//! not answer. Real Postgres and a real local store; skips when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use crate::common::{migrated_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_engine::{AttemptId, Clock, Db, RunId, RunStatus, StepId, Timestamp};
use scarab_server::retention::{sweep_cas, CasSweepReport, DepotDurableIndex, GcConfig};
use scarab_storage::{
    BlobHash, Cas, ObjectStore, Snapshot, StorageError, TreeEntry, TreeHash, TreeTarget,
};
use scarab_storage_s3::S3Storage;
use scarab_testkit::FakeClock;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

fn unreachable() -> StorageError {
    StorageError::Backend("workspace service unreachable: connection refused".into())
}

/// The store, whose tree reads first give the scripted errors, and which
/// remembers the trees it was asked for.
struct Scripted {
    inner: Arc<S3Storage>,
    errors: Mutex<VecDeque<StorageError>>,
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl Cas for Scripted {
    async fn put_blob(&self, data: &[u8]) -> Result<BlobHash, StorageError> {
        self.inner.put_blob(data).await
    }
    async fn get_blob(&self, hash: &BlobHash) -> Result<Vec<u8>, StorageError> {
        self.inner.get_blob(hash).await
    }
    async fn put_tree(&self, entries: Vec<TreeEntry>) -> Result<TreeHash, StorageError> {
        self.inner.put_tree(entries).await
    }
    async fn tree_entries(&self, hash: &TreeHash) -> Result<Vec<TreeEntry>, StorageError> {
        self.asked.lock().unwrap().push(hash.0.clone());
        if let Some(error) = self.errors.lock().unwrap().pop_front() {
            return Err(error);
        }
        self.inner.tree_entries(hash).await
    }
    async fn materialize(&self, tree: &TreeHash, path: &str) -> Result<(), StorageError> {
        self.inner.materialize(tree, path).await
    }
    async fn ingest(&self, path: &str) -> Result<Snapshot, StorageError> {
        self.inner.ingest(path).await
    }
}

/// The Depot's index: it holds nothing in packs, or everything.
#[derive(Default)]
struct Index {
    holds_everything: bool,
    errors: Mutex<VecDeque<StorageError>>,
    /// Expire the first root the pass walked, before the answer.
    expires: Option<(sqlx::PgPool, Arc<Scripted>)>,
}

#[async_trait::async_trait]
impl DepotDurableIndex for Index {
    async fn durable_missing(
        &self,
        blobs: Vec<String>,
        trees: Vec<String>,
    ) -> Result<(HashSet<String>, HashSet<String>), StorageError> {
        if let Some(error) = self.errors.lock().unwrap().pop_front() {
            return Err(error);
        }
        if let Some((pool, cas)) = &self.expires {
            let root = cas.asked.lock().unwrap()[0].clone();
            // What expiry's transaction does to the root.
            sqlx::query("UPDATE step_runs SET output_snapshot = NULL WHERE output_snapshot = $1")
                .bind(&root)
                .execute(pool)
                .await
                .unwrap();
        }
        if self.holds_everything {
            return Ok(Default::default());
        }
        Ok((blobs.into_iter().collect(), trees.into_iter().collect()))
    }
}

struct Pass {
    db: Arc<dyn Db>,
    storage: Arc<S3Storage>,
    cas: Arc<Scripted>,
    _dir: tempfile::TempDir,
}

impl Pass {
    async fn new(tdb: &TestDb) -> Self {
        let pg = PostgresDb::with_pool(tdb.pool.clone());
        pg.migrate().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(S3Storage::local(dir.path().to_str().unwrap()).unwrap());
        let cas = Arc::new(Scripted {
            inner: storage.clone(),
            errors: Mutex::default(),
            asked: Mutex::default(),
        });
        Self {
            db: Arc::new(pg),
            storage,
            cas,
            _dir: dir,
        }
    }

    /// A suspended Run, so always reachable, whose Step left `entries`,
    /// recorded longer ago than the grace window. Returns the root.
    async fn run(&self, tdb: &TestDb, id: &str, entries: Vec<TreeEntry>) -> String {
        let root = self.storage.put_tree(entries).await.unwrap().0;
        let (run, step) = (RunId(id.into()), StepId("s1".into()));
        self.db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
        for (from, to) in [
            (RunStatus::Pending, RunStatus::Running),
            (RunStatus::Running, RunStatus::Suspended),
        ] {
            self.db.record_transition(&run, from, to).await.unwrap();
        }
        self.db
            .create_step_run(&run, &step, None, &[], Timestamp(0))
            .await
            .unwrap();
        self.db
            .set_step_output(&run, &step, &AttemptId("a1".into()), &root, None)
            .await
            .unwrap();
        sqlx::query("UPDATE step_runs SET updated_at = 0 WHERE run_id = $1")
            .bind(id)
            .execute(&tdb.pool)
            .await
            .unwrap();
        root
    }

    async fn sweep(&self, depot_wait_ms: u64, index: &Index) -> Result<CasSweepReport, String> {
        self.cas.asked.lock().unwrap().clear();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
            + 2 * DAY_MS;
        let cas: Arc<dyn Cas> = self.cas.clone();
        let store: Arc<dyn ObjectStore> = self.storage.clone();
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now));
        sweep_cas(
            self.db.as_ref(),
            &cas,
            &store,
            &clock,
            "gc-meanwhile",
            GcConfig {
                workspace_ttl_ms: 30 * DAY_MS,
                grace_ms: DAY_MS,
                depot_wait_ms,
            },
            Some(index),
        )
        .await
    }
}

fn file(name: &str, blob: &BlobHash) -> TreeEntry {
    TreeEntry::new(name, TreeTarget::Blob(blob.clone()))
}

fn keys(found: &[scarab_server::retention::ColdResidue]) -> Vec<String> {
    let mut keys: Vec<String> = found.iter().map(|r| r.key.clone()).collect();
    keys.sort();
    keys
}

/// git-bug 59b1ec1. Two snapshots, each with a file of its own and one
/// directory in common, all of it gone from the store. One snapshot expires
/// during the pass. Its file and the directory (recorded under the root walked
/// first, the one that expires) are no alarm; the live snapshot's file is one in
/// the same pass, and the common directory in the next.
/// Mutations killed: no second read of the roots (the expired file alarms); the
/// second read for residue only (the directory alarms); an entry of an expired
/// root dropped for good (the next pass is quiet).
#[tokio::test]
async fn what_expired_during_the_pass_is_no_alarm_and_what_a_live_root_shares_is_one_later() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pass = Pass::new(&tdb).await;
    let store = &pass.storage;
    let inner = store.put_blob(b"inner").await.unwrap();
    let common = store.put_tree(vec![file("inner", &inner)]).await.unwrap();
    let mut own = std::collections::HashMap::new();
    for id in ["one", "two"] {
        let blob = store.put_blob(id.as_bytes()).await.unwrap();
        let dir = TreeEntry::new("common", TreeTarget::Tree(common.clone()));
        let root = pass.run(&tdb, id, vec![dir, file("own", &blob)]).await;
        store.delete(&format!("blobs/{}", blob.0)).await.unwrap();
        own.insert(root, format!("blobs/{}", blob.0));
    }
    let common = format!("trees/{}", common.0);
    store.delete(&common).await.unwrap();

    let expiring = Index {
        expires: Some((tdb.pool.clone(), pass.cas.clone())),
        ..Index::default()
    };
    let report = pass.sweep(0, &expiring).await.unwrap();
    let expired = own
        .remove(&pass.cas.asked.lock().unwrap()[0])
        .expect("the first tree walked is a root");
    let live = own.into_values().next().unwrap();
    let mut not_alarmed = vec![expired, common.clone()];
    not_alarmed.sort();
    assert_eq!(keys(&report.expired_residue), not_alarmed);
    assert_eq!(keys(&report.residue), std::slice::from_ref(&live));
    assert_eq!(keys(&report.torn_trees), [""; 0]);
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue(), 1);

    let report = pass.sweep(0, &Index::default()).await.unwrap();
    assert_eq!(keys(&report.torn_trees), [common]);
    assert_eq!(keys(&report.residue), [live]);
    assert_eq!(keys(&report.expired_residue), [""; 0]);

    tdb.cleanup().await;
}

/// git-bug 557dbbc: a Depot that answers within the limit fails neither the
/// walk nor the question about its packs. One that stays away ends the pass
/// with nothing deleted.
/// Mutations killed: no second try (the pass fails); no limit (the last pass
/// never ends); the error taken for a missing tree (the garbage is deleted).
#[tokio::test]
async fn a_pass_waits_for_a_depot_that_does_not_answer_and_then_gives_up() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pass = Pass::new(&tdb).await;
    let blob = pass.storage.put_blob(b"packed").await.unwrap();
    pass.run(&tdb, "live", vec![file("packed", &blob)]).await;
    pass.storage
        .delete(&format!("blobs/{}", blob.0))
        .await
        .unwrap();
    let garbage = pass.storage.put_blob(b"garbage").await.unwrap();
    let index = Index {
        holds_everything: true,
        ..Index::default()
    };

    pass.cas.errors.lock().unwrap().push_back(unreachable());
    let error = pass.sweep(0, &index).await.unwrap_err();
    assert!(error.contains("aborting pass"), "{error}");
    pass.storage
        .get_blob(&garbage)
        .await
        .expect("a pass that ends early deletes nothing");

    pass.cas.errors.lock().unwrap().push_back(unreachable());
    index.errors.lock().unwrap().push_back(unreachable());
    let report = pass.sweep(60_000, &index).await.unwrap();
    assert_eq!(report.swept, 1, "the garbage");
    assert_eq!(keys(&report.residue), [""; 0]);
    assert_eq!(scarab_server::metrics::cas_gc_depot_probe_failed(), 0);

    tdb.cleanup().await;
}

/// A root missing when the walk came to it and there at the end (a Run made the
/// same content meanwhile) keeps its reference.
/// Mutation killed: forgetting on the walk's word alone.
#[tokio::test]
async fn a_root_that_came_back_during_the_pass_is_not_forgotten() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pass = Pass::new(&tdb).await;
    let blob = pass.storage.put_blob(b"again").await.unwrap();
    let root = pass.run(&tdb, "again", vec![file("again", &blob)]).await;

    pass.cas
        .errors
        .lock()
        .unwrap()
        .push_back(StorageError::NotFound);
    pass.sweep(0, &Index::default()).await.unwrap();
    let recorded = pass
        .db
        .step_output(&RunId("again".into()), &StepId("s1".into()))
        .await
        .unwrap();
    assert_eq!(recorded, Some(root));

    tdb.cleanup().await;
}
