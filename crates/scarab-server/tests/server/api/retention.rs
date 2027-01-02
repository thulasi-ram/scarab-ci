//! Retention sweep (ADR-0050) against *real* Postgres: only TERMINAL runs
//! past the TTL are prunable; a gate-suspended run is never eligible
//! regardless of age; blobs go first, index second, run metadata survives.
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.
//!
//! Also the home of the ADR-0061 s5 acceptance tests over the **cold tier's**
//! two escape hatches — the manual **pin** (a sweep must skip a pinned Run's
//! whole tree) and **graceful degradation** (an expired input widens a rerun
//! instead of failing a Step). Both are exercised against a real sweeper and a
//! real CAS rather than a stubbed presence check, because the whole question is
//! whether the bytes are actually gone.

use std::sync::Arc;

use crate::common::{fresh_pg, migrated_db};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::RetentionPeriods;
use scarab_engine::stores::*;
use scarab_engine::{
    AttemptId, Clock, Db, EventKind, RunId, RunStatus, StepId, StepStatus, Timestamp,
};
use scarab_server::depot_expiry::{ExpiryTtls, RetentionRegistry};
use scarab_server::retention::{sweep_retention, RetentionConfig};
use scarab_storage::ObjectStore;
use scarab_testkit::{FakeClock, InMemoryObjectStore};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

async fn seed_run_with_log(
    db: &PostgresDb,
    store: &InMemoryObjectStore,
    id: &str,
    status_path: &[(RunStatus, RunStatus)],
    at: Timestamp,
) {
    let run = RunId(id.into());
    db.create_run(&run, 1, 1, at).await.unwrap();
    db.append_event(&scarab_engine::EventKind {
        version: scarab_engine::EVENT_VERSION,
        run: run.clone(),
        kind: scarab_engine::EventPayload::RunCreated,
        at,
    })
    .await
    .unwrap();
    for (from, to) in status_path {
        db.record_transition(&run, *from, *to).await.unwrap();
    }
    let key = format!("logs/{id}/s1/a1/0");
    store.put(&key, b"log-bytes".to_vec()).await.unwrap();
    scarab_testkit::seed_log_row(
        db,
        &run,
        &StepId("s1".into()),
        &scarab_engine::AttemptId("a1".into()),
        &key,
        9,
    )
    .await;
}

#[tokio::test]
async fn sweeps_only_terminal_runs_past_ttl_and_keeps_metadata() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let store = Arc::new(InMemoryObjectStore::new());
    let old = Timestamp(0);

    // 1. An OLD TERMINAL run — prunable.
    seed_run_with_log(
        &db,
        &store,
        "r-old-done",
        &[
            (RunStatus::Pending, RunStatus::Running),
            (RunStatus::Running, RunStatus::Succeeded),
        ],
        old,
    )
    .await;
    // 2. An OLD run SUSPENDED on a gate — never prunable, regardless of age.
    seed_run_with_log(
        &db,
        &store,
        "r-old-suspended",
        &[
            (RunStatus::Pending, RunStatus::Running),
            (RunStatus::Running, RunStatus::Suspended),
        ],
        old,
    )
    .await;

    // updated_at is stamped by the transitions above (wall-clock "now"), so
    // age the terminal run's row explicitly to simulate 40 days of quiet.
    sqlx::query("UPDATE runs SET updated_at = 0 WHERE id = 'r-old-done'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE runs SET updated_at = 0 WHERE id = 'r-old-suspended'")
        .execute(&tdb.pool)
        .await
        .unwrap();

    // 3. A FRESH terminal run — within TTL, kept.
    seed_run_with_log(
        &db,
        &store,
        "r-fresh-done",
        &[
            (RunStatus::Pending, RunStatus::Running),
            (RunStatus::Running, RunStatus::Failed),
        ],
        old,
    )
    .await;

    // The old terminal run also holds an ARTIFACT (its own class, 20d TTL
    // here so it is also due); the suspended run's artifact must survive.
    for id in ["r-old-done", "r-old-suspended"] {
        store
            .put(&format!("artifacts/{id}/report.txt"), b"r".to_vec())
            .await
            .unwrap();
        db.put_artifacts(
            &RunId(id.into()),
            &StepId("s1".into()),
            &AttemptId("a1".into()),
            true,
            &[scarab_engine::ArtifactMeta {
                name: "report.txt".into(),
                size: 1,
                content_type: "text/plain".into(),
                object_key: format!("artifacts/{id}/report.txt"),
            }],
            old,
        )
        .await
        .unwrap();
    }

    // Sweep at day 40 with a 30-day TTL.
    let db: Arc<dyn Db> = Arc::new(db);
    let store_dyn: Arc<dyn ObjectStore> = store.clone();
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(40 * DAY_MS));
    let cfg = RetentionConfig {
        logs: RetentionPeriods::flat(30 * DAY_MS),
        artifacts: RetentionPeriods::flat(20 * DAY_MS),
        secret_inputs: RetentionPeriods::flat(20 * DAY_MS),
        webhook_delivery_ttl_ms: 30 * DAY_MS,
    };
    let pruned = sweep_retention(db.as_ref(), &store_dyn, &clock, "sweeper-1", &cfg)
        .await
        .unwrap();
    assert_eq!(
        pruned, 2,
        "the old terminal run's logs AND artifacts classes"
    );
    // The artifact class: old-done pruned (blob + rows), suspended kept.
    assert!(store.get("artifacts/r-old-done/report.txt").await.is_err());
    assert!(db
        .artifacts_of_run(&RunId("r-old-done".into()))
        .await
        .unwrap()
        .is_empty());
    assert!(store
        .get("artifacts/r-old-suspended/report.txt")
        .await
        .is_ok());

    // The pruned run: blobs gone, index gone — metadata retained.
    let gone = RunId("r-old-done".into());
    assert!(
        store.get("logs/r-old-done/s1/a1/0").await.is_err(),
        "blob deleted"
    );
    assert!(
        db.log_chunks(
            &gone,
            &StepId("s1".into()),
            &scarab_engine::AttemptId("a1".into())
        )
        .await
        .unwrap()
        .is_empty(),
        "index dropped"
    );
    assert_eq!(
        db.run_status(&gone).await.unwrap(),
        Some(RunStatus::Succeeded),
        "run metadata survives its blobs (ADR-0050)"
    );
    assert!(
        !db.events(&gone).await.unwrap().is_empty(),
        "event log retained"
    );

    // The suspended run — same age — is untouched (lifecycle-keyed).
    assert!(store.get("logs/r-old-suspended/s1/a1/0").await.is_ok());
    assert_eq!(
        db.log_chunks(
            &RunId("r-old-suspended".into()),
            &StepId("s1".into()),
            &scarab_engine::AttemptId("a1".into())
        )
        .await
        .unwrap()
        .len(),
        1
    );

    // The fresh terminal run is untouched (within TTL).
    assert_eq!(
        db.log_chunks(
            &RunId("r-fresh-done".into()),
            &StepId("s1".into()),
            &scarab_engine::AttemptId("a1".into())
        )
        .await
        .unwrap()
        .len(),
        1
    );

    // Idempotent: a second sweep finds nothing.
    let pruned = sweep_retention(db.as_ref(), &store_dyn, &clock, "sweeper-1", &cfg)
        .await
        .unwrap();
    assert_eq!(pruned, 0);

    // A NON-leader replica sweeps nothing while the lease is held.
    let pruned = sweep_retention(db.as_ref(), &store_dyn, &clock, "sweeper-2", &cfg)
        .await
        .unwrap();
    assert_eq!(pruned, 0, "leader-gated");

    tdb.cleanup().await;
}

/// A Run of two Steps, both with a log and one with an artifact. Its profile keeps
/// logs longer than the server does and artifacts less long. The artifact goes first,
/// and the daily report says that the Run waits for its logs. The logs of both
/// Steps go in one sweep.
/// Kills: the server's periods for a Run with a profile; the period of the logs used
/// for artifacts, or the other way round; a report that counts by the server's period
/// and calls a Run free that still has logs.
#[tokio::test]
async fn logs_and_artifacts_go_by_the_runs_profile() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let store = Arc::new(InMemoryObjectStore::new());
    let ended = [
        (RunStatus::Pending, RunStatus::Running),
        (RunStatus::Running, RunStatus::Succeeded),
    ];
    seed_run_with_log(&db, &store, "r", &ended, Timestamp(0)).await;
    let (run, attempt) = (RunId("r".into()), AttemptId("a1".into()));
    let (logs, artifact) = (["logs/r/s1/a1/0", "logs/r/s2/a1/0"], "artifacts/r/report");
    for key in [logs[1], artifact] {
        store.put(key, b"bytes".to_vec()).await.unwrap();
    }
    scarab_testkit::seed_log_row(&db, &run, &StepId("s2".into()), &attempt, logs[1], 5).await;
    let report = scarab_engine::ArtifactMeta {
        name: "report".into(),
        size: 5,
        content_type: "text/plain".into(),
        object_key: artifact.into(),
    };
    db.put_artifacts(
        &run,
        &StepId("s1".into()),
        &attempt,
        true,
        &[report],
        Timestamp(0),
    )
    .await
    .unwrap();
    db.store_run_ir(&run, &serde_json::json!({ "retention_profile": "audit" }))
        .await
        .unwrap();
    sqlx::query("UPDATE runs SET updated_at = 0")
        .execute(&tdb.pool)
        .await
        .unwrap();

    let audit = scarab_pipeline::RetentionProfile {
        name: "audit".into(),
        log_ttl_days: Some(60),
        artifact_ttl_days: Some(20),
        ..Default::default()
    };
    let server = ExpiryTtls {
        pack_ttl_secs: 1,
        workspace_ttl_secs: 1,
    };
    let profiles = RetentionRegistry::new(vec![audit], server).unwrap();
    let cfg = RetentionConfig {
        logs: profiles.log_periods(30),
        artifacts: profiles.artifact_periods(90),
        secret_inputs: profiles.artifact_periods(90),
        webhook_delivery_ttl_ms: DAY_MS,
    };
    let store_dyn: Arc<dyn ObjectStore> = store.clone();
    let sweep = async |day: i64| {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(day * DAY_MS));
        sweep_retention(&db, &store_dyn, &clock, "sweeper-1", &cfg)
            .await
            .unwrap()
    };

    assert_eq!(sweep(40).await, 1);
    assert!(store.get(artifact).await.is_err());
    for log in logs {
        assert!(store.get(log).await.is_ok(), "{log}");
    }
    let day_40 = Timestamp(40 * DAY_MS);
    let old = db.run_expiry_report(day_40, 35 * DAY_MS).await.unwrap().old;
    let old = old.unwrap();
    assert_eq!((old.past, old.logs, old.artifacts), (1, 1, 0));

    assert_eq!(sweep(61).await, 1);
    for log in logs {
        assert!(store.get(log).await.is_err(), "{log}");
    }
    tdb.cleanup().await;
}

/// A Rerun in the ten minutes between the two deletes of a Run's logs. The second
/// one takes what a late writer of the pruned Attempt left, its sidecar too, and
/// leaves the log of the Rerun, with a body that no index names yet.
/// Kills: a second delete of everything under `logs/<run>/`; one that spares a
/// body the pruned Attempt stored late.
#[tokio::test]
async fn the_second_delete_leaves_the_log_of_a_rerun() {
    let Some((tdb, db)) = fresh_pg().await else {
        return;
    };
    let store = Arc::new(InMemoryObjectStore::new());
    let ended = [
        (RunStatus::Pending, RunStatus::Running),
        (RunStatus::Running, RunStatus::Succeeded),
    ];
    seed_run_with_log(&db, &store, "r", &ended, Timestamp(0)).await;
    let store_dyn: Arc<dyn ObjectStore> = store.clone();
    let cfg = RetentionConfig {
        logs: RetentionPeriods::flat(DAY_MS),
        artifacts: RetentionPeriods::flat(DAY_MS),
        secret_inputs: RetentionPeriods::flat(DAY_MS),
        webhook_delivery_ttl_ms: DAY_MS,
    };
    let sweep = async |at: i64| {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(at));
        sweep_retention(db.as_ref(), &store_dyn, &clock, "sweeper-1", &cfg)
            .await
            .unwrap()
    };
    sqlx::query("UPDATE runs SET updated_at = 0")
        .execute(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(sweep(2 * DAY_MS).await, 1);

    sqlx::query("UPDATE runs SET status = 'running'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let (late, kept) = (
        ["logs/r/s1/a1/late", "logs/r/s1::service-0/a1/late"],
        ["logs/r/s1/a2/0", "logs/r/s1/a2/not-in-the-index"],
    );
    for key in late.into_iter().chain(kept) {
        store.put(key, b"line".to_vec()).await.unwrap();
    }
    let (run, step, rerun) = (
        RunId("r".into()),
        StepId("s1".into()),
        AttemptId("a2".into()),
    );
    scarab_testkit::seed_log_row(db.as_ref(), &run, &step, &rerun, kept[0], 4).await;

    sweep(2 * DAY_MS + 11 * 60 * 1000).await;
    let left = store.list_objects("logs/r/").await.unwrap();
    let mut left: Vec<String> = left.into_iter().map(|o| o.key).collect();
    left.sort();
    assert_eq!(left, kept);
    assert_eq!(db.log_chunks(&run, &step, &rerun).await.unwrap().len(), 1);
    tdb.cleanup().await;
}

/// Objects of two Runs, `r1` and `r2`. The first delete reopens the Run that the
/// sweep has not come to. That commits once another session waits for it, or after
/// 2 seconds when none does.
struct ReopensTheOtherRun {
    objects: InMemoryObjectStore,
    pool: sqlx::PgPool,
    reopened: std::sync::OnceLock<&'static str>,
}

#[async_trait::async_trait]
impl ObjectStore for ReopensTheOtherRun {
    async fn get(&self, key: &str) -> Result<Vec<u8>, scarab_storage::StorageError> {
        self.objects.get(key).await
    }
    async fn put(&self, key: &str, data: Vec<u8>) -> Result<(), scarab_storage::StorageError> {
        self.objects.put(key, data).await
    }
    async fn list_objects(
        &self,
        prefix: &str,
    ) -> Result<Vec<scarab_storage::StoredObject>, scarab_storage::StorageError> {
        self.objects.list_objects(prefix).await
    }
    async fn delete(&self, key: &str) -> Result<(), scarab_storage::StorageError> {
        let other = if key.contains("/r1/") { "r2" } else { "r1" };
        if self.reopened.set(other).is_ok() {
            let mut rerun = self.pool.begin().await.unwrap();
            sqlx::query("UPDATE runs SET status = 'running' WHERE id = $1")
                .bind(other)
                .execute(&mut *rerun)
                .await
                .unwrap();
            let pool = self.pool.clone();
            tokio::spawn(async move {
                for _ in 0..200 {
                    let waits: bool = sqlx::query_scalar(
                        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                          WHERE datname = current_database() AND wait_event_type = 'Lock')",
                    )
                    .fetch_one(&pool)
                    .await
                    .unwrap();
                    if waits {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                rerun.commit().await.unwrap();
            });
        }
        self.objects.delete(key).await
    }
}

/// One sweep over two Runs that are due, each with a log and an artifact, in which
/// the second is reopened after the first has gone. Returns how many log rows,
/// artifact rows and objects the reopened Run has left.
async fn left_of_a_reopened_run(log_days: i64, artifact_days: i64) -> Option<[usize; 3]> {
    let (tdb, db) = fresh_pg().await?;
    let store = Arc::new(ReopensTheOtherRun {
        objects: InMemoryObjectStore::new(),
        pool: tdb.pool.clone(),
        reopened: Default::default(),
    });
    let ended = [
        (RunStatus::Pending, RunStatus::Running),
        (RunStatus::Running, RunStatus::Succeeded),
    ];
    let (step, attempt) = (StepId("s1".into()), AttemptId("a1".into()));
    for id in ["r1", "r2"] {
        seed_run_with_log(&db, &store.objects, id, &ended, Timestamp(0)).await;
        let report = scarab_engine::ArtifactMeta {
            name: "report".into(),
            size: 1,
            content_type: "text/plain".into(),
            object_key: format!("artifacts/{id}/report"),
        };
        store.put(&report.object_key, b"r".to_vec()).await.unwrap();
        db.put_artifacts(
            &RunId(id.into()),
            &step,
            &attempt,
            true,
            &[report],
            Timestamp(0),
        )
        .await
        .unwrap();
    }
    sqlx::query("UPDATE runs SET updated_at = 0")
        .execute(&tdb.pool)
        .await
        .unwrap();

    let store_dyn: Arc<dyn ObjectStore> = store.clone();
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(40 * DAY_MS));
    let cfg = RetentionConfig {
        logs: RetentionPeriods::flat(log_days * DAY_MS),
        artifacts: RetentionPeriods::flat(artifact_days * DAY_MS),
        secret_inputs: RetentionPeriods::flat(artifact_days * DAY_MS),
        webhook_delivery_ttl_ms: DAY_MS,
    };
    let pruned = sweep_retention(db.as_ref(), &store_dyn, &clock, "sweeper-1", &cfg)
        .await
        .unwrap();
    assert_eq!(pruned, 1, "the Run that nobody reopened");

    let run = RunId((*store.reopened.get().expect("a delete")).into());
    let mut objects = 0;
    for files in ["logs", "artifacts"] {
        let prefix = format!("{files}/{}/", run.0);
        objects += store.list_objects(&prefix).await.unwrap().len();
    }
    let logs = db.log_chunks(&run, &step, &attempt).await.unwrap().len();
    let artifacts = db.artifacts_of_run(&run).await.unwrap().len();
    tdb.cleanup().await;
    Some([logs, artifacts, objects])
}

/// Kills: the logs deleted of each Run that was listed, without another look at it;
/// that look without a lock, which does not see a Rerun about to commit.
#[tokio::test]
async fn a_run_reopened_during_the_sweep_keeps_its_logs() {
    let Some(left) = left_of_a_reopened_run(30, 90).await else {
        return;
    };
    assert_eq!(left, [1, 1, 2]);
}

/// Kills: the same two for artifacts.
#[tokio::test]
async fn a_run_reopened_during_the_sweep_keeps_its_artifacts() {
    let Some(left) = left_of_a_reopened_run(90, 30).await else {
        return;
    };
    assert_eq!(left, [1, 1, 2]);
}

// ---------------------------------------------------------------------------
// Workspace-CAS mark-sweep GC (ADR-0050) — real Postgres + a real local CAS.
// ---------------------------------------------------------------------------

use scarab_server::retention::{sweep_cas, GcConfig};
use scarab_storage::Cas;

async fn seed_run_with_workspace(
    db: &PostgresDb,
    cas: &Arc<dyn Cas>,
    id: &str,
    terminal: bool,
    files: &[(&str, &str)],
) -> String {
    let run = RunId(id.into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    let path = &[
        (RunStatus::Pending, RunStatus::Running),
        if terminal {
            (RunStatus::Running, RunStatus::Succeeded)
        } else {
            (RunStatus::Running, RunStatus::Suspended)
        },
    ];
    for (from, to) in path {
        db.record_transition(&run, *from, *to).await.unwrap();
    }
    db.create_step_run(&run, &StepId("s1".into()), None, &[], Timestamp(0))
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in files {
        std::fs::write(dir.path().join(name), content).unwrap();
    }
    let root = cas
        .ingest(dir.path().to_str().unwrap())
        .await
        .unwrap()
        .root
        .0;
    db.set_step_output(
        &run,
        &StepId("s1".into()),
        &AttemptId("a1".into()),
        &root,
        None,
    )
    .await
    .unwrap();
    root
}

#[tokio::test]
async fn cas_gc_sweeps_only_unreachable_aged_objects() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    let cas_dir = tempfile::tempdir().unwrap();
    let storage =
        Arc::new(scarab_storage_s3::S3Storage::local(cas_dir.path().to_str().unwrap()).unwrap());
    let cas: Arc<dyn Cas> = storage.clone();
    let store: Arc<dyn ObjectStore> = storage.clone();

    // Old TERMINAL run: its workspace becomes unreachable. One file is SHARED
    // with the suspended run — the dedup case the mark walk must protect.
    let old_root = seed_run_with_workspace(
        &pg,
        &cas,
        "gc-old-done",
        true,
        &[("only-old.txt", "old"), ("shared.txt", "same-bytes")],
    )
    .await;
    // Old SUSPENDED run: reachable forever, regardless of age.
    let suspended_root = seed_run_with_workspace(
        &pg,
        &cas,
        "gc-old-suspended",
        false,
        &[("keep.txt", "keep"), ("shared.txt", "same-bytes")],
    )
    .await;
    // Age both runs' rows well past the TTL.
    for id in ["gc-old-done", "gc-old-suspended"] {
        sqlx::query("UPDATE runs SET updated_at = 0 WHERE id = $1")
            .bind(id)
            .execute(&tdb.pool)
            .await
            .unwrap();
    }
    // Fresh TERMINAL run: within TTL, reachable.
    let fresh_root =
        seed_run_with_workspace(&pg, &cas, "gc-fresh-done", true, &[("fresh.txt", "fresh")]).await;

    let db: Arc<dyn Db> = Arc::new(pg);
    // Real "now" (+1 min so freshly written CAS files are strictly older than
    // the clock): grace-window arithmetic compares against real file mtimes.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now_ms));

    // Pass 1 — a HUGE grace window: nothing is swept even though the old
    // terminal run is unreachable (in-flight-ingest protection).
    let report = sweep_cas(
        db.as_ref(),
        &cas,
        &store,
        &clock,
        "gc-1",
        GcConfig {
            workspace_ttl_ms: 30 * DAY_MS,
            grace_ms: i64::MAX,
            depot_wait_ms: 0,
        },
        None,
    )
    .await
    .unwrap();
    assert_eq!(report.swept, 0, "grace window protects young objects");
    // The CLEAN-pass guard for the torn-cold detector's diff DIRECTION
    // (ticket d4d3b95): cold is full of cold-EXTRA objects right now (the old
    // run's unreachable snapshot survives only because of grace), and none of
    // them are residue — residue is marked-minus-cold only. An inverted diff
    // would light up on exactly this fixture.
    assert!(
        report.residue.is_empty() && report.suppressed_residue.is_empty(),
        "nothing is torn: cold-extra objects are sweep candidates, never residue"
    );
    assert_eq!(
        scarab_server::metrics::cas_gc_depot_probe_failed(),
        0,
        "no probe was made (no Depot configured) — the probe-failed gauge holds 0"
    );

    // Pass 2 — no grace: exactly the old terminal run's UNSHARED objects go.
    let report = sweep_cas(
        db.as_ref(),
        &cas,
        &store,
        &clock,
        "gc-1",
        GcConfig {
            workspace_ttl_ms: 30 * DAY_MS,
            grace_ms: 0,
            depot_wait_ms: 0,
        },
        None,
    )
    .await
    .unwrap();
    assert!(report.swept > 0, "the unreachable workspace was collected");
    assert!(
        report.residue.is_empty() && report.suppressed_residue.is_empty(),
        "a pass that sweeps garbage is still not a torn one"
    );

    // The suspended (never-collectable) and fresh workspaces materialize fine.
    for (root, file) in [(&suspended_root, "keep.txt"), (&fresh_root, "fresh.txt")] {
        let out = tempfile::tempdir().unwrap();
        cas.materialize(
            &scarab_storage::TreeHash(root.clone()),
            out.path().to_str().unwrap(),
        )
        .await
        .expect("reachable workspace survives GC");
        assert!(out.path().join(file).exists());
    }
    // The SHARED blob survived (marked via the suspended run) even though the
    // old run that also referenced it was collected.
    let out = tempfile::tempdir().unwrap();
    cas.materialize(
        &scarab_storage::TreeHash(suspended_root.clone()),
        out.path().to_str().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(out.path().join("shared.txt")).unwrap(),
        "same-bytes"
    );

    // The old root's tree object is gone: materializing it now fails.
    let out = tempfile::tempdir().unwrap();
    assert!(
        cas.materialize(
            &scarab_storage::TreeHash(old_root),
            out.path().to_str().unwrap()
        )
        .await
        .is_err(),
        "the unreachable root was actually swept"
    );

    tdb.cleanup().await;
}

#[tokio::test]
async fn cas_gc_skips_a_dangling_root_instead_of_aborting() {
    // A run whose recorded workspace root is MISSING from the CAS (e.g. the
    // object store was switched and the old blobs were wiped) must not wedge GC
    // forever: the mark walk skips the dangling root and the pass still
    // completes, sweeping / keeping everything else correctly.
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    let cas_dir = tempfile::tempdir().unwrap();
    let storage =
        Arc::new(scarab_storage_s3::S3Storage::local(cas_dir.path().to_str().unwrap()).unwrap());
    let cas: Arc<dyn Cas> = storage.clone();
    let store: Arc<dyn ObjectStore> = storage.clone();

    // A reachable (suspended → never-collectable) run with a real workspace.
    let live_root =
        seed_run_with_workspace(&pg, &cas, "gc-live", false, &[("keep.txt", "keep")]).await;

    // A reachable run whose recorded root points at a tree that does NOT exist
    // in the CAS — the dangling reference. `gc_workspace_roots` will return it,
    // so the mark walk hits a missing tree.
    let dangling = RunId("gc-dangling".into());
    pg.create_run(&dangling, 1, 1, Timestamp(0)).await.unwrap();
    for (from, to) in [
        (RunStatus::Pending, RunStatus::Running),
        (RunStatus::Running, RunStatus::Suspended),
    ] {
        pg.record_transition(&dangling, from, to).await.unwrap();
    }
    pg.create_step_run(&dangling, &StepId("s1".into()), None, &[], Timestamp(0))
        .await
        .unwrap();
    // A well-formed hash the store was never asked to hold → NotFound on walk.
    let missing = "0".repeat(64);
    pg.set_step_output(
        &dangling,
        &StepId("s1".into()),
        &AttemptId("a1".into()),
        &missing,
        None,
    )
    .await
    .unwrap();

    let db: Arc<dyn Db> = Arc::new(pg);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now_ms));

    // The pass must SUCCEED despite the dangling root (before the fix it errored
    // "aborting pass"), and the live workspace must survive.
    sweep_cas(
        db.as_ref(),
        &cas,
        &store,
        &clock,
        "gc-dangle",
        GcConfig {
            workspace_ttl_ms: 30 * DAY_MS,
            grace_ms: 0,
            depot_wait_ms: 0,
        },
        None,
    )
    .await
    .expect("a dangling root is skipped, not fatal to the pass");

    let out = tempfile::tempdir().unwrap();
    cas.materialize(
        &scarab_storage::TreeHash(live_root),
        out.path().to_str().unwrap(),
    )
    .await
    .expect("the reachable workspace survives the pass");
    assert!(out.path().join("keep.txt").exists());

    // ...and the pass FORGETS the proven-dead reference, so the dangling root
    // leaves the mark set: the warning fires once for a lost root instead of on
    // every pass forever. Both arms of the mark set must be cleared (ADR-0056),
    // which `gc_workspace_roots` no longer reporting it is what actually proves.
    assert_eq!(
        db.step_output(&dangling, &StepId("s1".into()))
            .await
            .unwrap(),
        None,
        "the dangling snapshot reference is cleared"
    );
    assert!(
        !db.gc_workspace_roots(Timestamp(0))
            .await
            .unwrap()
            .iter()
            .any(|(root, _)| root == &missing),
        "a forgotten root is not walked again"
    );

    tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// ADR-0061 s5 — the cold tier's two escape hatches.
// ---------------------------------------------------------------------------

use scarab_server::retention::CasSnapshots;

/// The manual **pin**: "keep this Run's workspaces". A pinned Run's Workspace
/// Snapshots survive a sweep that would otherwise collect them, and the pin is
/// honoured by *marking*, not by filtering the delete list — so the whole
/// transitive tree under a pinned root survives, blobs included. Releasing the
/// pin returns the Run to the ordinary TTL and the very next sweep collects it,
/// which is what proves the pin (and not some other reachability accident) was
/// doing the work.
#[tokio::test]
async fn a_pinned_run_survives_a_sweep_that_would_otherwise_collect_it() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    let cas_dir = tempfile::tempdir().unwrap();
    let storage =
        Arc::new(scarab_storage_s3::S3Storage::local(cas_dir.path().to_str().unwrap()).unwrap());
    let cas: Arc<dyn Cas> = storage.clone();
    let store: Arc<dyn ObjectStore> = storage.clone();

    // Two OLD, TERMINAL, otherwise-identical runs — both well past the TTL, so
    // both are collectable. The only difference will be the pin. They share a
    // blob, so this also proves the pin marks a whole tree rather than one object.
    let pinned_root = seed_run_with_workspace(
        &pg,
        &cas,
        "pin-kept",
        true,
        &[
            ("evidence.txt", "the thing being investigated"),
            ("shared.txt", "same-bytes"),
        ],
    )
    .await;
    let unpinned_root = seed_run_with_workspace(
        &pg,
        &cas,
        "pin-none",
        true,
        &[("other.txt", "collectable"), ("shared.txt", "same-bytes")],
    )
    .await;
    for id in ["pin-kept", "pin-none"] {
        sqlx::query("UPDATE runs SET updated_at = 0 WHERE id = $1")
            .bind(id)
            .execute(&tdb.pool)
            .await
            .unwrap();
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now_ms));

    // Pin one of them — through the engine action, so the audit event is part of
    // what is under test, not just the column.
    let db: Arc<dyn Db> = Arc::new(pg);
    let pinned = RunId("pin-kept".into());
    assert!(
        scarab_engine::pin_run_snapshots(&*db, &*clock, &pinned, Some("alice".into()), None)
            .await
            .unwrap(),
        "an existing run can be pinned"
    );
    let r = db
        .run_snapshot_retention(&pinned)
        .await
        .unwrap()
        .expect("the run exists");
    assert!(r.terminal, "the pinned run is terminal (on the TTL clock)");
    assert_eq!(
        r.pinned_by.as_deref(),
        Some("alice"),
        "the pin records WHO — an exception that costs storage must be attributable"
    );
    assert!(
        db.events(&pinned).await.unwrap().iter().any(|e| matches!(
            e.kind,
            scarab_engine::EventPayload::RunSnapshotsPinned { .. }
        )),
        "the pin is in the audit log, not only in a column"
    );
    // Pinning is idempotent (re-stamping, never an error).
    assert!(
        scarab_engine::pin_run_snapshots(&*db, &*clock, &pinned, Some("alice".into()), None)
            .await
            .unwrap()
    );
    assert!(
        !scarab_engine::pin_run_snapshots(&*db, &*clock, &RunId("nope".into()), None, None)
            .await
            .unwrap(),
        "pinning a run that does not exist reports false, not a phantom pin"
    );

    // Sweep with no grace: the UNPINNED old run goes, the PINNED one stays.
    let report = sweep_cas(
        db.as_ref(),
        &cas,
        &store,
        &clock,
        "gc-pin",
        GcConfig {
            workspace_ttl_ms: 30 * DAY_MS,
            grace_ms: 0,
            depot_wait_ms: 0,
        },
        None,
    )
    .await
    .unwrap();
    assert!(
        report.swept > 0,
        "the unpinned expired workspace was collected"
    );

    let out = tempfile::tempdir().unwrap();
    cas.materialize(
        &scarab_storage::TreeHash(pinned_root.clone()),
        out.path().to_str().unwrap(),
    )
    .await
    .expect("a pinned workspace survives its TTL");
    assert_eq!(
        std::fs::read_to_string(out.path().join("evidence.txt")).unwrap(),
        "the thing being investigated",
        "the pinned tree's BLOBS survive too — the pin marks, it does not post-filter"
    );
    let out = tempfile::tempdir().unwrap();
    assert!(
        cas.materialize(
            &scarab_storage::TreeHash(unpinned_root),
            out.path().to_str().unwrap()
        )
        .await
        .is_err(),
        "the unpinned peer really was collected (so the pin, not luck, kept the other)"
    );

    // Release the pin: the next sweep collects it. This is the half that proves
    // the pin is a live predicate rather than a one-off reprieve.
    assert!(
        scarab_engine::unpin_run_snapshots(&*db, &*clock, &pinned, Some("alice".into()), None)
            .await
            .unwrap()
    );
    let r = db.run_snapshot_retention(&pinned).await.unwrap().unwrap();
    assert!(
        r.pinned_at.is_none() && r.pinned_by.is_none(),
        "the pin is released"
    );
    sweep_cas(
        db.as_ref(),
        &cas,
        &store,
        &clock,
        "gc-pin",
        GcConfig {
            workspace_ttl_ms: 30 * DAY_MS,
            grace_ms: 0,
            depot_wait_ms: 0,
        },
        None,
    )
    .await
    .unwrap();
    let out = tempfile::tempdir().unwrap();
    assert!(
        cas.materialize(
            &scarab_storage::TreeHash(pinned_root),
            out.path().to_str().unwrap()
        )
        .await
        .is_err(),
        "an UNpinned run returns to the ordinary TTL and is collected"
    );

    tdb.cleanup().await;
}

/// Seed a `clone → build → test` chain in which every step has a real CAS
/// snapshot, and return the three step ids. The shape that matters: `test`
/// inherits `build`'s workspace, `build` inherits `clone`'s, and `clone`
/// consumes nothing — so widening has somewhere to walk back to.
async fn seed_chain(db: &PostgresDb, cas: &Arc<dyn Cas>, run: &RunId) -> Vec<String> {
    db.create_run(run, 1, 1, Timestamp(0)).await.unwrap();
    for (from, to) in [
        (RunStatus::Pending, RunStatus::Running),
        (RunStatus::Running, RunStatus::Succeeded),
    ] {
        db.record_transition(run, from, to).await.unwrap();
    }
    let chain = ["clone", "build", "test"];
    let mut prev: Option<StepId> = None;
    for name in chain {
        let step = StepId(name.to_string());
        let needs: Vec<StepId> = prev.clone().into_iter().collect();
        db.create_step_run(run, &step, None, &needs, Timestamp(0))
            .await
            .unwrap();
        // A distinct snapshot per step, and the input signature admission would
        // have recorded when the step last ran — the state a rerun starts from.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(format!("{name}.txt")), name).unwrap();
        let snap = cas.ingest(dir.path().to_str().unwrap()).await.unwrap();
        db.set_step_output(
            run,
            &step,
            &AttemptId("a1".into()),
            &snap.root.0,
            snap.identity.as_ref().map(|i| i.0.as_str()),
        )
        .await
        .unwrap();
        db.record_step_transition(run, &step, StepStatus::Pending, StepStatus::Succeeded)
            .await
            .unwrap();
        prev = Some(step);
    }
    // The signatures admission stored. `clone` consumes nothing, so its signature
    // is the bare `v2:` prefix — the exact case that makes a naive widening useless,
    // because "unchanged" would then skip the step that has to regenerate.
    let mut output_of = std::collections::HashMap::new();
    for name in chain {
        let step = StepId(name.to_string());
        let needs: Vec<StepId> = db
            .steps_of_run(run)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step == step)
            .unwrap()
            .needs;
        let sig = scarab_engine::input_signature(&needs, None, &output_of, &Default::default());
        db.set_step_input(run, &step, Some(&sig)).await.unwrap();
        // `step_output_identity`, not `step_output` — admission signs each
        // upstream's content IDENTITY, not its snapshot root (ADR-0061 s8). A
        // fixture that signed roots would build a state admission never writes,
        // and the widening assertions below would be testing a fiction.
        if let Some(o) = db.step_output_identity(run, &step).await.unwrap() {
            output_of.insert(step, o);
        }
    }
    chain.iter().map(|s| s.to_string()).collect()
}

/// **Graceful degradation**: rerunning a step whose input Workspace Snapshot the
/// sweeper already collected must *widen* upstream until it reaches something that
/// can regenerate the data — in the limit, `clone` — rather than dispatching a Pod
/// that could never be provisioned. And it must say so: the plan names the widened
/// steps and where the run restarts from, resolved BEFORE anything is re-armed.
#[tokio::test]
async fn an_expired_input_widens_a_rerun_back_to_clone_instead_of_failing() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    let cas_dir = tempfile::tempdir().unwrap();
    let storage =
        Arc::new(scarab_storage_s3::S3Storage::local(cas_dir.path().to_str().unwrap()).unwrap());
    let cas: Arc<dyn Cas> = storage.clone();
    let store: Arc<dyn ObjectStore> = storage.clone();

    let run = RunId("widen-1".into());
    seed_chain(&pg, &cas, &run).await;
    // Age the run past its TTL, then let the REAL sweeper collect its snapshots —
    // no hand-deleted objects, so what the rerun sees is exactly what a Run
    // reopened after its retention window sees in production.
    sqlx::query("UPDATE runs SET updated_at = 0 WHERE id = $1")
        .bind(&run.0)
        .execute(&tdb.pool)
        .await
        .unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now_ms));
    let db: Arc<dyn Db> = Arc::new(pg);
    let report = sweep_cas(
        db.as_ref(),
        &cas,
        &store,
        &clock,
        "gc-widen",
        GcConfig {
            workspace_ttl_ms: 30 * DAY_MS,
            grace_ms: 0,
            depot_wait_ms: 0,
        },
        None,
    )
    .await
    .unwrap();
    assert!(
        report.swept > 0,
        "the expired run's snapshots were collected"
    );

    let oracle = CasSnapshots(cas.clone());
    let snapshots: &dyn scarab_engine::WorkspaceSnapshots = &oracle;
    let test = StepId("test".into());

    // The PREVIEW first: the affordance must be able to say what it is about to
    // do before the user confirms (ADR-0027 — smart never means mysterious).
    let plan = scarab_engine::plan_rerun(&*db, Some(snapshots), &run, &test)
        .await
        .unwrap();
    assert!(plan.is_widened(), "expired inputs widened the rerun");
    assert_eq!(
        plan.invalidated,
        vec![
            StepId("build".into()),
            StepId("clone".into()),
            StepId("test".into())
        ],
        "the whole chain re-runs: the target plus the ancestors that regenerate its inputs"
    );
    assert_eq!(
        plan.widened,
        vec![StepId("build".into()), StepId("clone".into())],
        "the widened subset is exactly the ancestors — reported separately so the copy \
         can distinguish 'rerun this step' from 'this re-runs from clone'"
    );
    assert_eq!(
        plan.starts_from,
        vec![StepId("clone".into())],
        "the run restarts from clone — the phrase the affordance says out loud"
    );
    assert!(
        plan.expired
            .iter()
            .any(|e| e.consumer == test && e.produced_by == StepId("build".into())),
        "the diagnostic names which step's snapshot went missing, not just that one did"
    );
    // The per-step WHY (git-bug 4afaa3e), on the REAL widened fixture: both
    // ancestors are Regenerate roots (each dragged in by its own consumer),
    // the target closes the list, and the order is executable.
    let reasons: Vec<(&str, scarab_engine::PlanReason, Option<&str>)> = plan
        .steps
        .iter()
        .map(|s| {
            (
                s.step.0.as_str(),
                s.reason,
                s.because_of.as_ref().map(|b| b.0.as_str()),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        vec![
            (
                "clone",
                scarab_engine::PlanReason::Regenerate,
                Some("build")
            ),
            ("build", scarab_engine::PlanReason::Regenerate, Some("test")),
            ("test", scarab_engine::PlanReason::Target, None),
        ],
        "execution-ordered, each regenerate root attributed to the consumer that needs it"
    );

    // Without the oracle the answer is the pre-0061 one: target + descendants
    // only. The contrast is the point — widening comes from proven absence, never
    // from a policy guess.
    let narrow = scarab_engine::plan_rerun(&*db, None, &run, &test)
        .await
        .unwrap();
    assert_eq!(narrow.invalidated, vec![test.clone()]);
    assert!(!narrow.is_widened());

    // Now DO it. Every widened step must be re-armed to Pending *and* have its
    // stored input signature cleared: `clone` re-runs to the same tree hash by
    // construction, so a surviving signature would make admission "skip — inputs
    // unchanged" and carry the dead snapshot forward, i.e. widen and achieve
    // nothing.
    let done = scarab_engine::rerun_step_widened(
        &*db,
        &*clock,
        Some(snapshots),
        &run,
        &test,
        Some("alice".into()),
        None,
    )
    .await
    .unwrap();
    // Field-for-field, INCLUDING the per-step reasons: the preview and the
    // execution are one function (`plan_rerun_over`), and this pins that no one
    // forks the path (design 4afaa3e §5 — there must never be a second
    // estimator to drift).
    assert_eq!(done, plan, "the executed plan IS the previewed plan");
    for name in ["clone", "build", "test"] {
        let step = StepId(name.into());
        let s = db
            .steps_of_run(&run)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step == step)
            .unwrap();
        assert_eq!(
            s.status,
            StepStatus::Pending,
            "{name} is re-armed to run again"
        );
        assert_eq!(
            db.step_input(&run, &step).await.unwrap(),
            None,
            "{name}'s input signature is cleared, so admission cannot skip it as unchanged"
        );
    }
    // The widening is recorded on the Take boundary itself, so an audit of "why
    // did rerunning one step re-run the whole pipeline?" is answerable.
    let widened_event = db
        .events(&run)
        .await
        .unwrap()
        .into_iter()
        .find_map(|e| match e.kind {
            scarab_engine::EventPayload::RunRerunRequested { widened, .. } => Some(widened),
            _ => None,
        })
        .expect("the rerun emitted its Take boundary");
    assert_eq!(
        widened_event,
        vec![StepId("build".into()), StepId("clone".into())],
        "the event records the widened set, not merely the final invalidation set"
    );

    tdb.cleanup().await;
}

/// The same rerun, on a run whose snapshots are still there: nothing widens.
/// Guards the obvious regression — an oracle that reports absence too eagerly
/// would turn every rerun into a full pipeline re-run, which is exactly the
/// waste ADR-0027's cascade rules exist to avoid.
#[tokio::test]
async fn a_rerun_with_live_inputs_stays_narrow() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();
    let cas_dir = tempfile::tempdir().unwrap();
    let storage =
        Arc::new(scarab_storage_s3::S3Storage::local(cas_dir.path().to_str().unwrap()).unwrap());
    let cas: Arc<dyn Cas> = storage.clone();

    let run = RunId("widen-none".into());
    seed_chain(&pg, &cas, &run).await;
    let db: Arc<dyn Db> = Arc::new(pg);
    let oracle = CasSnapshots(cas.clone());
    let snapshots: &dyn scarab_engine::WorkspaceSnapshots = &oracle;

    let plan = scarab_engine::plan_rerun(&*db, Some(snapshots), &run, &StepId("test".into()))
        .await
        .unwrap();
    assert!(!plan.is_widened(), "live inputs widen nothing");
    assert_eq!(plan.invalidated, vec![StepId("test".into())]);
    assert_eq!(plan.starts_from, vec![StepId("test".into())]);
    assert!(plan.expired.is_empty());

    tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// The retention PROMISE the run resource states (ADR-0061 s5) — real Postgres.
// ---------------------------------------------------------------------------

/// `expires_at` is `updated_at + window`, and `updated_at` is a column only the
/// real adapter has.
///
/// `workspace/snapshots_pin_api.rs` asserts the same arithmetic, but over `InMemoryDb`,
/// whose `run_snapshot_retention` reports **creation** time. There
/// `created_at == updated_at` by construction, so that assertion cannot tell
/// which column the promise is keyed on — and `updated_at` is the one the GC
/// sweeper's cutoff compares against. A run created on Monday and settled on
/// Friday has two very different answers, so this fixture forces the two columns
/// a hundred days apart and then asks the real HTTP surface.
///
/// Three shapes, because the promise is as much about when it is *withheld*:
/// terminal (on the clock), non-terminal at any age (never on it, ADR-0050), and
/// pinned (held open indefinitely).
#[tokio::test]
async fn the_retention_promise_is_keyed_on_updated_at_not_created_at() {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // oneshot

    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    const CREATED: i64 = 0;
    const SETTLED: i64 = 100 * DAY_MS;
    const WINDOW_DAYS: u32 = 7;

    for (id, terminal) in [
        ("promise-terminal", true),
        ("promise-open", false),
        ("promise-pinned", true),
    ] {
        let run = RunId(id.into());
        pg.create_run(&run, 1, 1, Timestamp(CREATED)).await.unwrap();
        pg.record_transition(&run, RunStatus::Pending, RunStatus::Running)
            .await
            .unwrap();
        pg.record_transition(
            &run,
            RunStatus::Running,
            if terminal {
                RunStatus::Succeeded
            } else {
                RunStatus::Suspended
            },
        )
        .await
        .unwrap();
        pg.create_step_run(&run, &StepId("s1".into()), None, &[], Timestamp(CREATED))
            .await
            .unwrap();
        // `record_transition` stamps `updated_at` with wall-clock now, which is
        // neither reproducible nor far enough from `created_at` to be a
        // discriminating fixture. Pin it to a known settle instant instead.
        sqlx::query("UPDATE runs SET updated_at = $2 WHERE id = $1")
            .bind(&run.0)
            .bind(SETTLED)
            .execute(&tdb.pool)
            .await
            .unwrap();
    }
    // Pinned AFTER the settle, and deliberately not at the settle instant: a pin
    // must not re-date the run.
    let pinned = RunId("promise-pinned".into());
    let at = Timestamp(SETTLED + DAY_MS);
    let event = EventKind {
        version: scarab_engine::EVENT_VERSION,
        run: pinned.clone(),
        kind: scarab_engine::EventPayload::RunSnapshotsPinned {
            by: Some("alice".into()),
            via: None,
        },
        at,
    };
    pg.pin_run_snapshots(&pinned, Some("alice"), at, &event)
        .await
        .unwrap();

    // The fixture's whole point, asserted rather than assumed: if these two ever
    // coincide, every assertion below stops distinguishing the two columns and
    // this test degenerates into the in-memory one.
    let (created, updated): (i64, i64) =
        sqlx::query_as("SELECT created_at, updated_at FROM runs WHERE id = 'promise-terminal'")
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(created, CREATED);
    assert_eq!(updated, SETTLED);
    assert_ne!(
        created, updated,
        "the fixture must keep the two columns apart"
    );

    // Two days after settling: inside a 7-day window.
    let now = SETTLED + 2 * DAY_MS;
    let db: Arc<dyn Db> = Arc::new(pg);
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now));
    let logs = Arc::new(scarab_server::LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = scarab_server::router(
        scarab_server::AppState::new(db, clock, logs).with_snapshot_retention_days(WINDOW_DAYS),
    );

    let retention_of = |id: &'static str| {
        let app = app.clone();
        async move {
            let resp = app
                .oneshot(
                    Request::builder()
                        .uri(format!("/v1/runs/{id}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{id}");
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["snapshot_retention"]
                .clone()
        }
    };

    // 1. Terminal, unpinned: on the clock, measured from `updated_at`.
    let wr = retention_of("promise-terminal").await;
    assert_eq!(wr["retention_days"], WINDOW_DAYS);
    assert_eq!(
        wr["expires_at"],
        SETTLED + (WINDOW_DAYS as i64) * DAY_MS,
        "the promise is settled_at + window, and settled_at is the `updated_at` \
         column the sweeper keys on — NOT `created_at`, which would answer {}",
        CREATED + (WINDOW_DAYS as i64) * DAY_MS
    );
    assert_eq!(wr["expired"], false);
    assert_eq!(wr["pinned"], false);

    // 2. Non-terminal, aged well past any window: no expiry is promised at all.
    sqlx::query("UPDATE runs SET updated_at = 0 WHERE id = 'promise-open'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let wr = retention_of("promise-open").await;
    assert!(
        wr.get("expires_at").is_none(),
        "a run that has not settled is never GC-eligible, at any age (ADR-0050), \
         so quoting a date for it would be a lie the sweeper does not tell: {wr}"
    );
    assert_eq!(wr["expired"], false);

    // 3. Pinned: the window is held open, so there is no date to quote.
    let wr = retention_of("promise-pinned").await;
    assert!(
        wr.get("expires_at").is_none(),
        "a pin holds the window open indefinitely: {wr}"
    );
    assert_eq!(wr["pinned"], true);
    assert_eq!(wr["pinned_by"], "alice");
    assert_eq!(wr["pinned_at"], SETTLED + DAY_MS);
    assert_eq!(wr["expired"], false);

    tdb.cleanup().await;
}

/// R1 (ADR-0083 §8, red team A12): a delivery past the period goes with
/// every outcome it recorded, whatever an outcome's own `at` (one written
/// yesterday by a redelivery); a delivery inside the period stays with its
/// outcome; `last_delivery_at` still answers. Kills: the two tables pruned
/// by their own `at` (a same-id try finds half the outcomes and creates the
/// rest again); a sweep pass that never prunes deliveries.
#[tokio::test]
async fn a_delivery_past_the_period_is_pruned_with_every_outcome() {
    use scarab_forge::{ForgeConnectionStore, ForgeKind};
    use scarab_server::retention::sweep_webhook_deliveries;
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    let now = 40 * DAY_MS;
    for (id, at) in [("d1", now - 31 * DAY_MS), ("d2", now - 29 * DAY_MS)] {
        sqlx::query("INSERT INTO webhook_deliveries (forge, id, at) VALUES ('github', $1, $2)")
            .bind(id)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
    }
    for (delivery, pipeline, at) in [
        ("d1", ".scarab/a.yaml", now - 31 * DAY_MS),
        ("d1", ".scarab/b.yaml", now - DAY_MS),
        ("d2", ".scarab/a.yaml", now - 29 * DAY_MS),
    ] {
        db.record_delivery_outcome(
            &scarab_engine::DeliveryPipeline {
                connection_id: "acme-conn".into(),
                delivery_id: delivery.into(),
                pipeline: pipeline.into(),
                forge: "github".into(),
            },
            scarab_engine::DeliveryOutcomeKind::NoMatch,
            Timestamp(at),
        )
        .await
        .unwrap();
    }

    let db: Arc<dyn Db> = Arc::new(db);
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now));
    let pruned = sweep_webhook_deliveries(db.as_ref(), &clock, "sweeper-1", 30 * DAY_MS)
        .await
        .unwrap();
    assert_eq!(pruned, 1);
    assert!(db
        .delivery_outcomes("acme-conn", "d1")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        db.delivery_outcomes("acme-conn", "d2").await.unwrap().len(),
        1
    );
    let kept: Vec<String> = sqlx::query_scalar("SELECT id FROM webhook_deliveries")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(kept, ["d2"]);
    let registry = PostgresDb::with_pool(pool.clone());
    assert_eq!(
        registry
            .last_delivery_at(
                ForgeKind::GitHub,
                &scarab_forge::DeliveryIds::new(vec![String::new()])
            )
            .await
            .unwrap(),
        Some(now - 29 * DAY_MS)
    );
    // A replica that does not hold the sweeper's lease prunes nothing.
    assert_eq!(
        sweep_webhook_deliveries(db.as_ref(), &clock, "sweeper-2", 0)
            .await
            .unwrap(),
        0
    );
    tdb.cleanup().await;
}
