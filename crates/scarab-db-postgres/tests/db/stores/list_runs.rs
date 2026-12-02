//! `list_runs` adapter query against *real* Postgres (ADR-0017): the runs-list
//! view returns the most recent runs newest-first, honoring the `limit`. Skips
//! cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus, Timestamp};

#[tokio::test]
async fn list_runs_orders_newest_first_and_honors_limit() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    // Three runs created at increasing times.
    for (id, at) in [("a", 1_000), ("b", 2_000), ("c", 3_000)] {
        db.create_run(&RunId(id.into()), 1, 1, Timestamp(at))
            .await
            .unwrap();
    }

    let all = db.list_runs(50).await.unwrap();
    let ids: Vec<&str> = all.iter().map(|s| s.run.0.as_str()).collect();
    assert_eq!(ids, vec!["c", "b", "a"], "newest first");
    assert_eq!(all[0].created_at, Timestamp(3_000));
    assert_eq!(all[0].status, RunStatus::Pending);

    // `limit` caps the page to the most recent runs.
    let top2 = db.list_runs(2).await.unwrap();
    let ids: Vec<&str> = top2.iter().map(|s| s.run.0.as_str()).collect();
    assert_eq!(ids, vec!["c", "b"]);

    tdb.cleanup().await;
}

/// The per-repo run number (ADR-0057 amendment) over *real* Postgres: the
/// `ON CONFLICT … RETURNING` counter hands out monotonic `#N` per repo, a fresh
/// repo restarts at `#1`, and the number rides the summary row.
#[tokio::test]
async fn run_number_is_allocated_per_repo_over_real_postgres() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    for id in ["r1", "r2", "r3"] {
        db.create_run(&RunId(id.into()), 1, 1, Timestamp(1_000))
            .await
            .unwrap();
    }
    db.set_run_tenant(&RunId("r1".into()), "acme", "app")
        .await
        .unwrap();
    let n1 = db
        .allocate_run_number(&RunId("r1".into()), "acme", "app")
        .await
        .unwrap();
    db.set_run_tenant(&RunId("r2".into()), "acme", "app")
        .await
        .unwrap();
    let n2 = db
        .allocate_run_number(&RunId("r2".into()), "acme", "app")
        .await
        .unwrap();
    db.set_run_tenant(&RunId("r3".into()), "acme", "other")
        .await
        .unwrap();
    let n3 = db
        .allocate_run_number(&RunId("r3".into()), "acme", "other")
        .await
        .unwrap();
    assert_eq!(
        (n1, n2, n3),
        (1, 2, 1),
        "per-repo monotonic; a different repo restarts at #1"
    );

    assert_eq!(db.run_number(&RunId("r2".into())).await.unwrap(), Some(2));
    let summ = db
        .list_runs_for_tenant("acme", "app", &Default::default(), 10)
        .await
        .unwrap();
    assert_eq!(
        summ.iter().find(|s| s.run.0 == "r2").unwrap().run_number,
        Some(2),
        "run_number surfaces on the summary row"
    );

    tdb.cleanup().await;
}

/// A repeat allocation leaves `repo_run_counters` where it was (git-bug
/// 7225678): the Run's row is read under lock first, and a Run with a number
/// returns it before the counter upsert runs.
#[tokio::test]
async fn a_repeat_allocation_does_not_bump_the_repo_counter() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let run = RunId("r1".into());
    db.create_run(&run, 1, 1, Timestamp(1_000)).await.unwrap();
    db.set_run_tenant(&run, "acme", "app").await.unwrap();

    let pool = tdb.pool.clone();
    let counter = || {
        sqlx::query_scalar::<_, i64>(
            "SELECT last_number FROM repo_run_counters WHERE org = 'acme' AND project = 'app'",
        )
        .fetch_one(&pool)
    };
    assert_eq!(
        db.allocate_run_number(&run, "acme", "app").await.unwrap(),
        1
    );
    assert_eq!(counter().await.unwrap(), 1);
    assert_eq!(
        db.allocate_run_number(&run, "acme", "app").await.unwrap(),
        1
    );
    assert_eq!(
        counter().await.unwrap(),
        1,
        "the repeat did not bump the counter"
    );

    tdb.cleanup().await;
}

/// The counter and the Run's number are written together or not at all
/// (git-bug 7225678). The counter is wound back so the next number collides
/// with a Run that has it; the Run's UPDATE then fails on
/// `runs_repo_number_idx`, and the counter bump rolls back with it.
#[tokio::test]
async fn a_failed_number_write_leaves_the_counter_unmoved() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let (first, second) = (RunId("r1".into()), RunId("r2".into()));
    for run in [&first, &second] {
        db.create_run(run, 1, 1, Timestamp(1_000)).await.unwrap();
        db.set_run_tenant(run, "acme", "app").await.unwrap();
    }
    assert_eq!(
        db.allocate_run_number(&first, "acme", "app").await.unwrap(),
        1
    );
    sqlx::query(
        "UPDATE repo_run_counters SET last_number = 0 WHERE org = 'acme' AND project = 'app'",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();

    let failed = db.allocate_run_number(&second, "acme", "app").await;
    assert!(failed.is_err(), "#1 is taken: {failed:?}");
    let counter: i64 = sqlx::query_scalar(
        "SELECT last_number FROM repo_run_counters WHERE org = 'acme' AND project = 'app'",
    )
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(counter, 0, "the failed write took the counter bump with it");
    assert_eq!(db.run_number(&second).await.unwrap(), None);

    tdb.cleanup().await;
}

/// `run_tenants` answers many runs in one query: stamped runs map to their
/// `(org, project)`, and an unstamped or unknown run is simply absent.
#[tokio::test]
async fn run_tenants_maps_only_stamped_runs() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    for id in ["r1", "r2", "unstamped"] {
        db.create_run(&RunId(id.into()), 1, 1, Timestamp(1_000))
            .await
            .unwrap();
    }
    db.set_run_tenant(&RunId("r1".into()), "acme", "app")
        .await
        .unwrap();
    db.set_run_tenant(&RunId("r2".into()), "globex", "web")
        .await
        .unwrap();

    let ids = ["r1", "r2", "unstamped", "unknown"].map(|r| RunId(r.into()));
    let tenants = db.run_tenants(&ids).await.unwrap();
    assert_eq!(tenants.len(), 2);
    assert_eq!(
        tenants[&RunId("r1".into())],
        ("acme".to_string(), "app".to_string())
    );
    assert_eq!(
        tenants[&RunId("r2".into())],
        ("globex".to_string(), "web".to_string())
    );
    assert!(db.run_tenants(&[]).await.unwrap().is_empty());

    tdb.cleanup().await;
}
