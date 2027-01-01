//! Migrations 0153 (`depot_packs.dedup_scope`) and 0154 (its values for the
//! packs committed before it), and their reverts, against real Postgres
//! (git-bug 0543d7c). Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::collections::BTreeMap;

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use sqlx::PgPool;

const COLUMN: i64 = 153;
const BACKFILL: i64 = 154;

/// In the order they are run, 0155's first: it was added after these two.
const REVERTS: [&str; 40] = [
    include_str!("../../../../rollback/0192_revert.sql"),
    include_str!("../../../../rollback/0191_revert.sql"),
    include_str!("../../../../rollback/0190_revert.sql"),
    include_str!("../../../../rollback/0189_revert.sql"),
    include_str!("../../../../rollback/0188_revert.sql"),
    include_str!("../../../../rollback/0187_revert.sql"),
    include_str!("../../../../rollback/0186_revert.sql"),
    include_str!("../../../../rollback/0185_revert.sql"),
    include_str!("../../../../rollback/0184_revert.sql"),
    include_str!("../../../../rollback/0183_revert.sql"),
    include_str!("../../../../rollback/0182_revert.sql"),
    include_str!("../../../../rollback/0181_revert.sql"),
    include_str!("../../../../rollback/0180_revert.sql"),
    include_str!("../../../../rollback/0179_revert.sql"),
    include_str!("../../../../rollback/0178_revert.sql"),
    include_str!("../../../../rollback/0177_revert.sql"),
    include_str!("../../../../rollback/0176_revert.sql"),
    include_str!("../../../../rollback/0175_revert.sql"),
    include_str!("../../../../rollback/0174_revert.sql"),
    include_str!("../../../../rollback/0173_revert.sql"),
    include_str!("../../../../rollback/0172_revert.sql"),
    include_str!("../../../../rollback/0171_revert.sql"),
    include_str!("../../../../rollback/0170_revert.sql"),
    include_str!("../../../../rollback/0169_revert.sql"),
    include_str!("../../../../rollback/0168_revert.sql"),
    include_str!("../../../../rollback/0167_revert.sql"),
    include_str!("../../../../rollback/0166_revert.sql"),
    include_str!("../../../../rollback/0165_revert.sql"),
    include_str!("../../../../rollback/0164_revert.sql"),
    include_str!("../../../../rollback/0163_revert.sql"),
    include_str!("../../../../rollback/0162_revert.sql"),
    include_str!("../../../../rollback/0161_revert.sql"),
    include_str!("../../../../rollback/0160_revert.sql"),
    include_str!("../../../../rollback/0159_revert.sql"),
    include_str!("../../../../rollback/0158_revert.sql"),
    include_str!("../../../../rollback/0157_revert.sql"),
    include_str!("../../../../rollback/0156_revert.sql"),
    include_str!("../../../../rollback/0155_revert.sql"),
    include_str!("../../../../rollback/0154_revert.sql"),
    include_str!("../../../../rollback/0153_revert.sql"),
];

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

/// A Run, of `org` or of none.
async fn seed_run(pool: &PgPool, run: &str, org: Option<&str>) {
    sqlx::query(
        "INSERT INTO runs
             (id, status, ir_version, event_schema_version, created_at, updated_at, tenant_org)
         VALUES ($1, 'succeeded', 2, 1, 1, 1, $2)",
    )
    .bind(run)
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

/// The pack `name` of a fence of the same name, and the drain record of `run`
/// for that fence unless it is gone.
async fn seed_pack(pool: &PgPool, name: &str, run: Option<&str>, committed: bool) {
    sqlx::query(
        "INSERT INTO depot_packs (pack_key, fence_key, kind, created_at, bytes, committed)
         VALUES ($1, $1, 'body', 1, 1, $2)",
    )
    .bind(name)
    .bind(committed)
    .execute(pool)
    .await
    .unwrap();
    let Some(run) = run else { return };
    sqlx::query(
        "INSERT INTO depot_drain_records
             (fence_key, run, step, attempt, version, posted_at, record)
         VALUES ($1, $2, 'build', 'a1', 1, 1, '{}')",
    )
    .bind(name)
    .bind(run)
    .execute(pool)
    .await
    .unwrap();
}

async fn scopes(pool: &PgPool) -> BTreeMap<String, Option<String>> {
    sqlx::query_as("SELECT pack_key, dedup_scope FROM depot_packs")
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

/// 0153 adds the column and no value; 0154 gives each committed pack without
/// one its Run's Org, or the Run itself when it has none or its row is gone.
/// A pack whose record is gone and a pack that is not committed stay NULL,
/// which counts for no other fence, and a value that is there is kept.
///
/// Kills: an inner join with `runs`, which leaves out a Run whose row is gone;
/// a Run without an Org left NULL; a scope on a staged pack; a backfill over
/// what a Depot already stamped between the two migrations.
#[tokio::test]
async fn packs_committed_before_0153_get_the_scope_of_their_run() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < COLUMN).await;
    seed_run(&pool, "r-org", Some("acme")).await;
    seed_run(&pool, "r-none", None).await;
    for (pack, run, committed) in [
        ("of an org", Some("r-org"), true),
        ("of no org", Some("r-none"), true),
        ("run gone", Some("r-gone"), true),
        ("record gone", None, true),
        ("staged", Some("r-org"), false),
        ("stamped", Some("r-org"), true),
    ] {
        seed_pack(&pool, pack, run, committed).await;
    }

    apply(&pool, |v| v == COLUMN).await;
    let after_column = scopes(&pool).await;
    assert_eq!(after_column.len(), 6);
    assert!(
        after_column.values().all(Option::is_none),
        "0153 writes no rows: {after_column:?}"
    );
    sqlx::query("UPDATE depot_packs SET dedup_scope = 'org:kept' WHERE pack_key = 'stamped'")
        .execute(&pool)
        .await
        .unwrap();

    apply(&pool, |v| v == BACKFILL).await;
    let expected = [
        ("of an org", Some("org:acme")),
        ("of no org", Some("run:r-none")),
        ("run gone", Some("run:r-gone")),
        ("record gone", None),
        ("staged", None),
        ("stamped", Some("org:kept")),
    ];
    assert_eq!(
        scopes(&pool).await,
        expected
            .into_iter()
            .map(|(pack, scope)| (pack.to_string(), scope.map(String::from)))
            .collect()
    );
    tdb.cleanup().await;
}

/// The reverts run twice, drop the column and forget the migrations, so a
/// server from before them starts again; one from after them then migrates
/// again, and a pack committed meanwhile gets its scope.
///
/// Kills: a revert that fails on its second run, or that leaves its row in
/// `_sqlx_migrations` (the older server refuses to start, and the next
/// upgrade never adds the column).
#[tokio::test]
async fn the_reverts_run_twice_and_the_next_upgrade_fills_the_scopes() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    for _ in 0..2 {
        for revert in REVERTS {
            sqlx::raw_sql(revert).execute(&pool).await.unwrap();
        }
    }
    let recorded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM _sqlx_migrations WHERE version IN (153, 154, 155)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(recorded, 0);
    let columns: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns
          WHERE table_schema = current_schema()
            AND table_name = 'depot_packs' AND column_name = 'dedup_scope'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(columns, 0);

    seed_run(&pool, "r-org", Some("acme")).await;
    seed_pack(&pool, "meanwhile", Some("r-org"), true).await;
    db.migrate().await.unwrap();
    assert_eq!(
        scopes(&pool).await,
        BTreeMap::from([("meanwhile".to_string(), Some("org:acme".to_string()))])
    );
    tdb.cleanup().await;
}
