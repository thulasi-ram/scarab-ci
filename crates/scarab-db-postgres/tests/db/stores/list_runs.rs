//! `list_runs` adapter query against *real* Postgres (ADR-0017): the runs-list
//! view returns the most recent runs newest-first, honoring the `limit`. Skips
//! cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus, Timestamp};

#[tokio::test]
async fn list_runs_orders_newest_first_and_honors_limit() {
    let Some(tdb) = migrated_db().await else {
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
    let Some(tdb) = migrated_db().await else {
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
    let Some(tdb) = migrated_db().await else {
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
    let Some(tdb) = migrated_db().await else {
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
    let Some(tdb) = migrated_db().await else {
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

/// `list_runs_in` for exactly one whole org takes the plain `tenant_org =`
/// query (index-friendly); any other scope takes the general one. Both
/// return the same rows in the same order: the org's Runs, newest first
/// (ties broken by id), none of another org's or untenanted ones, capped by
/// the limit.
#[tokio::test]
async fn one_whole_org_lists_the_same_rows_on_either_query() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for (id, at, tenant) in [
        ("a1", 1_000, Some(("acme", "web"))),
        ("b1", 2_000, Some(("beta", "web"))),
        ("a2", 3_000, Some(("acme", "api"))),
        ("a3", 3_000, Some(("acme", "web"))),
        ("u1", 4_000, None),
        ("a4", 5_000, Some(("acme", "web"))),
    ] {
        let run = RunId(id.into());
        db.create_run(&run, 1, 1, Timestamp(at)).await.unwrap();
        if let Some((org, project)) = tenant {
            db.set_run_tenant(&run, org, project).await.unwrap();
        }
    }
    let ids = |rows: Vec<scarab_engine::RunSummary>| {
        rows.into_iter().map(|r| r.run.0).collect::<Vec<_>>()
    };
    let fast = scarab_engine::TenantScope::org("acme");
    // The same tenants through the general query: a repository of an org
    // with no Runs adds none.
    let mut general = scarab_engine::TenantScope::org("acme");
    general.add_project("nobody", "none");
    for limit in [50, 2] {
        let a = ids(db.list_runs_in(&fast, limit).await.unwrap());
        let b = ids(db.list_runs_in(&general, limit).await.unwrap());
        assert_eq!(a, b, "limit {limit}");
    }
    assert_eq!(
        ids(db.list_runs_in(&fast, 50).await.unwrap()),
        ["a4", "a3", "a2", "a1"]
    );
    tdb.cleanup().await;
}

/// A Project's Runs are listed under any spelling of its name, as a role on
/// it is (pre-release review 0.14.0 A2, B-5): a binding kept as `web-api`
/// lists the Runs of `Web-API`. The org is compared as written.
#[tokio::test]
async fn a_project_s_runs_are_listed_under_any_spelling_of_its_name() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for (id, at, org, project) in [
        ("w1", 1_000, "acme", "Web-API"),
        ("o1", 2_000, "acme", "other"),
    ] {
        let run = RunId(id.into());
        db.create_run(&run, 1, 1, Timestamp(at)).await.unwrap();
        db.set_run_tenant(&run, org, project).await.unwrap();
    }
    let ids = |rows: Vec<scarab_engine::RunSummary>| {
        rows.into_iter().map(|r| r.run.0).collect::<Vec<_>>()
    };
    let spelled = scarab_engine::TenantScope::project("acme", "web-api");
    assert_eq!(ids(db.list_runs_in(&spelled, 50).await.unwrap()), ["w1"]);
    let other_org = scarab_engine::TenantScope::project("ACME", "web-api");
    assert!(db.list_runs_in(&other_org, 50).await.unwrap().is_empty());
    tdb.cleanup().await;
}

/// What the Run pipeline page reads of a Project: the newest Runs of each
/// pipeline, and the Runs one person started by hand. Kills: reading the
/// newest Runs of the Project and sorting them by pipeline, which loses one
/// that last ran before many others; another Project's Runs, or a push by
/// the same person, in the answer; and a limit applied to the wrong list.
#[tokio::test]
async fn recent_runs_by_pipeline_and_the_runs_a_person_started() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let mut runs: Vec<(String, i64, &str, &str, &str, &str)> = vec![
        // The oldest Run of all, and the only one of its pipeline.
        ("restore".into(), 1, "web", "restore", "manual", "ana"),
        ("other".into(), 2, "api", "deploy", "manual", "ana"),
        ("deploy-1".into(), 3, "Web", "deploy", "manual", "ana"),
        ("deploy-2".into(), 4, "web", "deploy", "manual", "ben"),
        ("deploy-3".into(), 5, "web", "deploy", "push", "ana"),
    ];
    for i in 0..20 {
        runs.push((format!("ci-{i:02}"), 10 + i, "web", "ci", "push", "ana"));
    }
    for (id, at, project, pipeline, kind, actor) in &runs {
        let run = RunId(id.clone());
        db.create_run(&run, 1, 1, Timestamp(*at)).await.unwrap();
        db.set_run_tenant(&run, "acme", project).await.unwrap();
        db.set_run_pipeline(&run, pipeline).await.unwrap();
        db.set_run_origin(
            &run,
            kind,
            Some(actor),
            Some("refs/heads/main"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    }

    let read =
        |after, pipelines, each| db.recent_runs_by_pipeline("acme", "web", after, pipelines, each);
    let shown = |got: Vec<scarab_engine::PipelineRecentRuns>| -> Vec<(String, Vec<String>)> {
        got.into_iter()
            .map(|p| (p.pipeline, p.runs.into_iter().map(|r| r.run.0).collect()))
            .collect()
    };
    let ids = |ids: &[&str]| ids.iter().map(|i| i.to_string()).collect::<Vec<_>>();
    assert_eq!(
        shown(read("", 10, 2).await.unwrap()),
        vec![
            ("ci".to_string(), ids(&["ci-19", "ci-18"])),
            ("deploy".to_string(), ids(&["deploy-3", "deploy-2"])),
            ("restore".to_string(), ids(&["restore"])),
        ]
    );
    assert_eq!(
        read("", 2, 2).await.unwrap().len(),
        2,
        "two pipelines at most"
    );
    assert_eq!(
        shown(read("deploy", 10, 2).await.unwrap()),
        vec![("restore".to_string(), ids(&["restore"]))]
    );

    let by_ana = db
        .runs_started_by_hand("acme", "web", "ana", 10)
        .await
        .unwrap();
    assert_eq!(
        by_ana.iter().map(|r| r.run.0.as_str()).collect::<Vec<_>>(),
        vec!["deploy-1", "restore"]
    );
    assert_eq!(by_ana[0].git_ref.as_deref(), Some("refs/heads/main"));

    tdb.cleanup().await;
}
