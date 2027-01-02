//! Cold residue: what a reachable snapshot needs and the cold tier no longer
//! holds (ticket d4d3b95), against real Postgres and two real CAS tiers.
//!
//! The mark walk reads through the tiered handle, so an object only the warm
//! tier still holds marks clean, and cold can lack reachable data unnoticed
//! until the warm volume dies. The sweep compares what it marked with the cold
//! listing, less what the Depot's packs hold durably (ADR-0067).
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::collections::HashSet;
use std::sync::Arc;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{AttemptId, Clock, Db, RunId, RunStatus, StepId, Timestamp};
use scarab_server::retention::{sweep_cas, DepotDurableIndex, GcConfig};
use scarab_storage::tiered::{TieredCas, WarmReadErrors};
use scarab_storage::{Cas, ObjectStore, StorageError, TreeHash, TreeTarget};
use scarab_testkit::FakeClock;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Seed a SUSPENDED (never-collectable, so always-marked) run whose workspace
/// is the directory at `dir`, present in BOTH tiers. `TieredCas::ingest` is a
/// deliberate loud refusal since ADR-0064 (drains write warm then flush), so
/// the both-tiers state is built the content-addressed way: one ingest per
/// tier of the same directory yields byte-identical objects and one root.
async fn seed_live_run_with_dir(
    db: &PostgresDb,
    warm: &Arc<scarab_storage_s3::S3Storage>,
    cold: &Arc<scarab_storage_s3::S3Storage>,
    id: &str,
    dir: &std::path::Path,
) -> String {
    let run = RunId(id.into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    for (from, to) in [
        (RunStatus::Pending, RunStatus::Running),
        (RunStatus::Running, RunStatus::Suspended),
    ] {
        db.record_transition(&run, from, to).await.unwrap();
    }
    db.create_step_run(&run, &StepId("s1".into()), None, &[], Timestamp(0))
        .await
        .unwrap();
    let root = warm.ingest(dir.to_str().unwrap()).await.unwrap().root.0;
    let cold_root = cold.ingest(dir.to_str().unwrap()).await.unwrap().root.0;
    assert_eq!(root, cold_root, "content addressing: same dir, same root");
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

/// The ticket's required test: a REAL torn state — one blob and one inner tree
/// of a reachable snapshot deleted from COLD ONLY, warm intact — must be
/// detected by the sweep, naming both the address and the first root that
/// reaches it; the objects stay marked (never swept) and the root is never
/// forgotten. Mutations killed: remove the residue diff → `report.residue`
/// is empty and nothing detects the tear; break the first-root provenance →
/// the alarm names run A's root (or none) instead of run B's, the only walk
/// that reaches the torn objects.
#[tokio::test]
async fn cas_gc_detects_reachable_objects_missing_from_cold_only() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    // The control plane's exact topology: a tiered pair whose warm and cold
    // tiers are separate real stores, reads falling through warm-first.
    let warm_dir = tempfile::tempdir().unwrap();
    let cold_dir = tempfile::tempdir().unwrap();
    let warm =
        Arc::new(scarab_storage_s3::S3Storage::local(warm_dir.path().to_str().unwrap()).unwrap());
    let cold =
        Arc::new(scarab_storage_s3::S3Storage::local(cold_dir.path().to_str().unwrap()).unwrap());
    let tiered: Arc<dyn Cas> = Arc::new(TieredCas::new(
        warm.clone(),
        cold.clone(),
        WarmReadErrors::FallThrough,
    ));
    let cold_store: Arc<dyn ObjectStore> = cold.clone();

    // Run A: untorn — so provenance has a WRONG root available to name.
    let a_dir = tempfile::tempdir().unwrap();
    std::fs::write(a_dir.path().join("a.txt"), "alpha").unwrap();
    let root_a = seed_live_run_with_dir(&pg, &warm, &cold, "torn-a", a_dir.path()).await;

    // Run B: a top-level blob AND a subdirectory (an inner tree) to tear.
    let b_dir = tempfile::tempdir().unwrap();
    std::fs::write(b_dir.path().join("b.txt"), "beta").unwrap();
    std::fs::create_dir(b_dir.path().join("sub")).unwrap();
    std::fs::write(b_dir.path().join("sub").join("inner.txt"), "inner-beta").unwrap();
    let root_b = seed_live_run_with_dir(&pg, &warm, &cold, "torn-b", b_dir.path()).await;

    // Both roots were recorded LONGER ago than the grace window, so the
    // suppression below must NOT swallow the alarm (`set_step_output` stamps
    // `step_runs.updated_at`, the recording clock `gc_workspace_roots` reports).
    for id in ["torn-a", "torn-b"] {
        sqlx::query("UPDATE step_runs SET updated_at = 0 WHERE run_id = $1")
            .bind(id)
            .execute(&tdb.pool)
            .await
            .unwrap();
    }

    // The torn state: run B's top-level blob and its inner tree vanish from
    // COLD ONLY. Warm keeps them, so the mark walk (and every read) stays
    // green — before the residue diff, this pass reported nothing at all.
    let entries = tiered
        .tree_entries(&TreeHash(root_b.clone()))
        .await
        .unwrap();
    let torn_blob = entries
        .iter()
        .find_map(|e| match &e.target {
            TreeTarget::Blob(b) => Some(b.0.clone()),
            _ => None,
        })
        .expect("root B has a top-level blob");
    let torn_tree = entries
        .iter()
        .find_map(|e| match &e.target {
            TreeTarget::Tree(t) => Some(t.0.clone()),
            _ => None,
        })
        .expect("root B has an inner tree");
    cold_store
        .delete(&format!("blobs/{torn_blob}"))
        .await
        .unwrap();
    cold_store
        .delete(&format!("trees/{torn_tree}"))
        .await
        .unwrap();

    let db: Arc<dyn Db> = Arc::new(pg);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now_ms));
    let report = sweep_cas(
        db.as_ref(),
        &tiered,
        &cold_store,
        &clock,
        "gc-torn",
        GcConfig {
            workspace_ttl_ms: 30 * DAY_MS,
            grace_ms: DAY_MS,
            depot_wait_ms: 0,
        },
        None,
    )
    .await
    .unwrap();

    // Detection fires, as data: exactly the two torn addresses, each carrying
    // the root whose walk reached it.
    let mut expected = vec![format!("blobs/{torn_blob}"), format!("trees/{torn_tree}")];
    expected.sort();
    let keys: Vec<String> = report.residue.iter().map(|r| r.key.clone()).collect();
    assert_eq!(keys, expected, "exactly the two torn objects are residue");
    for r in &report.residue {
        assert_eq!(
            r.root, root_b,
            "provenance names the root whose walk reaches the object — run B's, never run A's"
        );
        assert_ne!(r.root, root_a);
        assert_eq!(
            r.root_recorded_at,
            Timestamp(0),
            "the entry carries the recording clock the suppression compared against"
        );
    }
    assert!(
        report.suppressed_residue.is_empty(),
        "a root older than grace is alarmed, not suppressed"
    );
    assert_eq!(
        report.swept, 0,
        "everything is reachable — detection deletes nothing"
    );
    // The operator-visible counter: gauge-like, SET by this pass.
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue(), 2);
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue_suppressed(), 0);

    // The residue objects are MARKED, so the sweep cannot have deleted
    // anything of run B's; warm still holds the torn bytes; and the
    // dangling-root self-heal did NOT fire — the root read fine (through
    // warm), so it was never proven dead.
    assert!(
        warm.get(&format!("blobs/{torn_blob}")).await.is_ok(),
        "warm still holds the torn blob (the recovery source the follow-up will use)"
    );
    assert!(
        warm.get(&format!("trees/{torn_tree}")).await.is_ok(),
        "warm still holds the torn tree"
    );
    assert!(
        cold_store.get(&format!("trees/{root_b}")).await.is_ok(),
        "the marked root object survives in cold"
    );
    assert_eq!(
        db.step_output(&RunId("torn-b".into()), &StepId("s1".into()))
            .await
            .unwrap(),
        Some(root_b.clone()),
        "the root is NOT forgotten — forget is only for roots absent from BOTH tiers"
    );
    assert!(
        db.gc_workspace_roots(Timestamp(0))
            .await
            .unwrap()
            .iter()
            .any(|(root, _)| root == &root_b),
        "the root stays in the mark set, so the next pass re-detects until repaired"
    );

    tdb.cleanup().await;
}

/// Suppression: the SAME torn state under a root recorded moments ago must not
/// alarm — under ADR-0064 its cold flush may still be in flight — but the hole
/// is still counted (report + gauge), just at debug level. Mutation killed:
/// drop the age check → the fresh root's residue lands in `residue` and the
/// alarmed gauge goes non-zero, a false alarm on every settle.
#[tokio::test]
async fn residue_under_a_fresh_root_is_suppressed_not_alarmed() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    let warm_dir = tempfile::tempdir().unwrap();
    let cold_dir = tempfile::tempdir().unwrap();
    let warm =
        Arc::new(scarab_storage_s3::S3Storage::local(warm_dir.path().to_str().unwrap()).unwrap());
    let cold =
        Arc::new(scarab_storage_s3::S3Storage::local(cold_dir.path().to_str().unwrap()).unwrap());
    let tiered: Arc<dyn Cas> = Arc::new(TieredCas::new(
        warm.clone(),
        cold.clone(),
        WarmReadErrors::FallThrough,
    ));
    let cold_store: Arc<dyn ObjectStore> = cold.clone();

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("fresh.txt"), "just-settled").unwrap();
    let root = seed_live_run_with_dir(&pg, &warm, &cold, "torn-fresh", dir.path()).await;
    // Deliberately NOT aged: `set_step_output` stamped `step_runs.updated_at`
    // with wall-clock now, so the root's recording sits INSIDE the grace
    // window the sweeper already has (no new knob).

    let entries = tiered.tree_entries(&TreeHash(root.clone())).await.unwrap();
    let torn_blob = entries
        .iter()
        .find_map(|e| match &e.target {
            TreeTarget::Blob(b) => Some(b.0.clone()),
            _ => None,
        })
        .unwrap();
    cold_store
        .delete(&format!("blobs/{torn_blob}"))
        .await
        .unwrap();

    let db: Arc<dyn Db> = Arc::new(pg);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now_ms));
    let report = sweep_cas(
        db.as_ref(),
        &tiered,
        &cold_store,
        &clock,
        "gc-torn-fresh",
        GcConfig {
            workspace_ttl_ms: 30 * DAY_MS,
            grace_ms: DAY_MS,
            depot_wait_ms: 0,
        },
        None,
    )
    .await
    .unwrap();

    assert!(
        report.residue.is_empty(),
        "no error-level alarm while the flush may still be in flight"
    );
    let keys: Vec<String> = report
        .suppressed_residue
        .iter()
        .map(|r| r.key.clone())
        .collect();
    assert_eq!(
        keys,
        vec![format!("blobs/{torn_blob}")],
        "the hole is still COUNTED — suppressed, not invisible"
    );
    assert_eq!(report.suppressed_residue[0].root, root);
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue(), 0);
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue_suppressed(), 1);

    tdb.cleanup().await;
}

/// Ticket 231040a: the residue gauges are leader-reported, so a replica whose
/// pass does NOT hold the lease must ZERO them — otherwise a replica that
/// LOST the lease exports its last leader-era residue forever, a phantom tear
/// to whoever scrapes it. `scarab_cas_gc_leader` (1/0 per pass) tells a scrape
/// whose numbers are live. Mutations killed: remove the non-leader zeroing →
/// the stale non-zero residue survives the second sweep; remove either leader
/// gauge write → the 1-after-leader / 0-after-non-leader assertions fail.
/// (Relies on nextest process-per-test isolation, like every gauge test here.)
#[tokio::test]
async fn residue_gauges_are_zeroed_on_a_non_leader_pass() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    let warm_dir = tempfile::tempdir().unwrap();
    let cold_dir = tempfile::tempdir().unwrap();
    let warm =
        Arc::new(scarab_storage_s3::S3Storage::local(warm_dir.path().to_str().unwrap()).unwrap());
    let cold =
        Arc::new(scarab_storage_s3::S3Storage::local(cold_dir.path().to_str().unwrap()).unwrap());
    let tiered: Arc<dyn Cas> = Arc::new(TieredCas::new(
        warm.clone(),
        cold.clone(),
        WarmReadErrors::FallThrough,
    ));
    let cold_store: Arc<dyn ObjectStore> = cold.clone();

    // A real torn state under an aged root, so the LEADER pass reports
    // genuinely non-zero residue for the non-leader pass to phantom-export.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("t.txt"), "torn-for-gauges").unwrap();
    let root = seed_live_run_with_dir(&pg, &warm, &cold, "torn-gauge", dir.path()).await;
    sqlx::query("UPDATE step_runs SET updated_at = 0 WHERE run_id = $1")
        .bind("torn-gauge")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let entries = tiered.tree_entries(&TreeHash(root.clone())).await.unwrap();
    let torn_blob = entries
        .iter()
        .find_map(|e| match &e.target {
            TreeTarget::Blob(b) => Some(b.0.clone()),
            _ => None,
        })
        .unwrap();
    cold_store
        .delete(&format!("blobs/{torn_blob}"))
        .await
        .unwrap();

    let db: Arc<dyn Db> = Arc::new(pg);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now_ms));
    let cfg = GcConfig {
        workspace_ttl_ms: 30 * DAY_MS,
        grace_ms: DAY_MS,
        depot_wait_ms: 0,
    };

    // Leader pass: real residue, and the leader gauge says these numbers live.
    let report = sweep_cas(
        db.as_ref(),
        &tiered,
        &cold_store,
        &clock,
        "gc-gauge-leader",
        cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(report.residue.len(), 1, "the leader pass detects the tear");
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue(), 1);
    assert_eq!(scarab_server::metrics::cas_gc_leader(), 1);

    // A second sweeper id while the lease is held (the ADR-0050 trick): its
    // pass is NOT the leader, asserts nothing, and must zero the gauges.
    let report = sweep_cas(
        db.as_ref(),
        &tiered,
        &cold_store,
        &clock,
        "gc-gauge-follower",
        cfg,
        None,
    )
    .await
    .unwrap();
    assert!(report.residue.is_empty(), "a non-leader reports nothing");
    assert_eq!(
        scarab_server::metrics::cas_gc_cold_residue(),
        0,
        "a non-leader pass zeroes the alarmed gauge — no phantom tear"
    );
    assert_eq!(
        scarab_server::metrics::cas_gc_cold_residue_suppressed(),
        0,
        "…and the suppressed gauge"
    );
    assert_eq!(
        scarab_server::metrics::cas_gc_leader(),
        0,
        "the leader gauge says this replica's numbers are not live"
    );

    tdb.cleanup().await;
}

/// A real-shaped durable-index probe: answers that EVERYTHING asked about is
/// durable in packs (nothing missing) — the post-ADR-0067 steady state, where
/// durable drains write packs and the loose listing vouches for nothing.
struct AllDurable;

#[async_trait::async_trait]
impl DepotDurableIndex for AllDurable {
    async fn durable_missing(
        &self,
        _blobs: Vec<String>,
        _trees: Vec<String>,
    ) -> Result<(HashSet<String>, HashSet<String>), StorageError> {
        Ok((HashSet::new(), HashSet::new()))
    }
}

/// A probe that says NOTHING is durable in packs — legacy loose-only content.
struct NoneDurable;

#[async_trait::async_trait]
impl DepotDurableIndex for NoneDurable {
    async fn durable_missing(
        &self,
        blobs: Vec<String>,
        trees: Vec<String>,
    ) -> Result<(HashSet<String>, HashSet<String>), StorageError> {
        Ok((blobs.into_iter().collect(), trees.into_iter().collect()))
    }
}

/// The probe when the Depot is unreachable or broken.
struct BrokenIndex;

#[async_trait::async_trait]
impl DepotDurableIndex for BrokenIndex {
    async fn durable_missing(
        &self,
        _blobs: Vec<String>,
        _trees: Vec<String>,
    ) -> Result<(HashSet<String>, HashSet<String>), StorageError> {
        Err(StorageError::Backend(
            "workspace service unreachable: connection refused".into(),
        ))
    }
}

/// Build the standard torn fixture (one blob of a reachable, aged root deleted
/// from COLD only) and return everything a sweep needs. Factored so the probe
/// tests below drive the IDENTICAL tear and differ only in the probe's answer.
async fn torn_fixture(
    tdb: &crate::common::TestDb,
    run_id: &str,
) -> (
    Arc<dyn Db>,
    Arc<dyn Cas>,
    Arc<dyn ObjectStore>,
    Arc<dyn Clock>,
    tempfile::TempDir,
    tempfile::TempDir,
) {
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();

    let warm_dir = tempfile::tempdir().unwrap();
    let cold_dir = tempfile::tempdir().unwrap();
    let warm =
        Arc::new(scarab_storage_s3::S3Storage::local(warm_dir.path().to_str().unwrap()).unwrap());
    let cold =
        Arc::new(scarab_storage_s3::S3Storage::local(cold_dir.path().to_str().unwrap()).unwrap());
    let tiered: Arc<dyn Cas> = Arc::new(TieredCas::new(
        warm.clone(),
        cold.clone(),
        WarmReadErrors::FallThrough,
    ));
    let cold_store: Arc<dyn ObjectStore> = cold.clone();

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("t.txt"), "torn-under-a-tier-probe").unwrap();
    let root = seed_live_run_with_dir(&pg, &warm, &cold, run_id, dir.path()).await;
    // Aged past the grace window, so nothing suppresses on freshness grounds.
    sqlx::query("UPDATE step_runs SET updated_at = 0 WHERE run_id = $1")
        .bind(run_id)
        .execute(&tdb.pool)
        .await
        .unwrap();
    let entries = tiered.tree_entries(&TreeHash(root.clone())).await.unwrap();
    let torn_blob = entries
        .iter()
        .find_map(|e| match &e.target {
            TreeTarget::Blob(b) => Some(b.0.clone()),
            _ => None,
        })
        .unwrap();
    cold_store
        .delete(&format!("blobs/{torn_blob}"))
        .await
        .unwrap();

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 60_000;
    let clock: Arc<dyn Clock> = Arc::new(FakeClock::new(now_ms));
    (Arc::new(pg), tiered, cold_store, clock, warm_dir, cold_dir)
}

/// A marked object the pack index holds durable is NOT torn-cold residue:
/// durable drains write packs, not loose objects, so the loose cold listing
/// alone would flag every packed object on every pass — a permanent false
/// alarm. And the subtraction is the INDEX's answer, not a blanket suppression:
/// the same tear under a nothing-is-packed answer still alarms.
///
/// Mutations killed: dropping the durable-index subtraction (the AllDurable
/// pass alarms — the control pass proves the fixture is genuinely torn);
/// inverting the missing-set test (the NoneDurable pass goes quiet);
/// suppressing wholesale on a configured probe (the NoneDurable pass again).
#[tokio::test]
async fn a_pack_durable_object_is_not_torn_cold_residue() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let (db, tiered, cold_store, clock, _warm, _cold) = torn_fixture(&tdb, "torn-pack").await;
    let cfg = GcConfig {
        workspace_ttl_ms: 30 * DAY_MS,
        grace_ms: DAY_MS,
        depot_wait_ms: 0,
    };

    // Control pass, no probe (the no-Depot sweeper shape): the fixture IS
    // torn and the detector, on the loose listing alone, says so.
    let report = sweep_cas(
        db.as_ref(),
        &tiered,
        &cold_store,
        &clock,
        "gc-pack",
        cfg,
        None,
    )
    .await
    .unwrap();
    assert_eq!(report.residue.len(), 1, "the fixture is genuinely torn");
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue(), 1);

    // The pack-durable pass: same tear, but the index vouches for the hole.
    // Seed the probe-failed gauge to 1 first, so its 0 below proves the pass
    // SET it per-pass rather than never touching it.
    scarab_server::metrics::set_cas_gc_depot_probe_failed(true);
    let probe = AllDurable;
    let report = sweep_cas(
        db.as_ref(),
        &tiered,
        &cold_store,
        &clock,
        "gc-pack",
        cfg,
        Some(&probe as &dyn DepotDurableIndex),
    )
    .await
    .unwrap();
    assert!(
        report.residue.is_empty(),
        "a pack-durable object is durable — absence from the LOOSE listing proves nothing"
    );
    assert!(
        report.suppressed_residue.is_empty(),
        "subtracted means SUBTRACTED — not rerouted into the freshness-suppressed bucket"
    );
    assert_eq!(
        scarab_server::metrics::cas_gc_cold_residue(),
        0,
        "the residue gauge is zeroed for the pass, clearing the control pass's 1"
    );
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue_suppressed(), 0);
    assert_eq!(
        scarab_server::metrics::cas_gc_leader(),
        1,
        "this was the LEADER's pass — subtraction must not masquerade as lease loss"
    );
    assert_eq!(
        scarab_server::metrics::cas_gc_depot_probe_failed(),
        0,
        "the probe SUCCEEDED — a subtracted alarm must not read as a broken probe"
    );

    // A nothing-is-packed answer keeps the alarm: the subtraction is per
    // address, never a blanket suppression for having a Depot at all.
    scarab_server::metrics::set_cas_gc_depot_probe_failed(true);
    let probe = NoneDurable;
    let report = sweep_cas(
        db.as_ref(),
        &tiered,
        &cold_store,
        &clock,
        "gc-pack",
        cfg,
        Some(&probe as &dyn DepotDurableIndex),
    )
    .await
    .unwrap();
    assert_eq!(
        report.residue.len(),
        1,
        "content in no pack and no loose object is REALLY missing — the tear is reported"
    );
    assert_eq!(
        scarab_server::metrics::cas_gc_depot_probe_failed(),
        0,
        "a successful probe reads 0 — this residue is trustworthy"
    );

    tdb.cleanup().await;
}

/// RULING (preserved from the tier-probe era): a durable-index probe ERROR
/// does not suppress — the detector stays on and the failure is only logged.
/// Otherwise a torn cold would be maskable by breaking the Depot, and the one
/// detector that matters would fail exactly when the Depot is failing.
/// Mutation killed: treating `Err` like "everything is packed" → the torn
/// fixture stops alarming here. And the pass must SAY the probe failed:
/// `scarab_cas_gc_depot_probe_failed` reads 1, so a scrape can tell "probe
/// down, residue may be pack-durable false positives" from real torn cold.
#[tokio::test]
async fn a_durable_index_probe_error_does_not_suppress_the_detector() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let (db, tiered, cold_store, clock, _warm, _cold) = torn_fixture(&tdb, "torn-err").await;
    let cfg = GcConfig {
        workspace_ttl_ms: 30 * DAY_MS,
        grace_ms: DAY_MS,
        depot_wait_ms: 0,
    };

    let report = sweep_cas(
        db.as_ref(),
        &tiered,
        &cold_store,
        &clock,
        "gc-err",
        cfg,
        Some(&BrokenIndex as &dyn DepotDurableIndex),
    )
    .await
    .unwrap();
    assert_eq!(
        report.residue.len(),
        1,
        "an unreachable Depot is not evidence the content is durable — the tear alarms"
    );
    assert_eq!(scarab_server::metrics::cas_gc_cold_residue(), 1);
    assert_eq!(scarab_server::metrics::cas_gc_leader(), 1);
    assert_eq!(
        scarab_server::metrics::cas_gc_depot_probe_failed(),
        1,
        "the probe-failed gauge distinguishes 'index probe failed' from real torn cold: \
         when 1, the residue above may be pack-durable false positives — fix the probe first"
    );

    tdb.cleanup().await;
}
