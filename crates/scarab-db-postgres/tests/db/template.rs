//! A database copied from the template (`scarab_testkit::postgres`) is the one
//! the migrations make.

use std::collections::BTreeSet;

use scarab_db_postgres::PostgresDb;
use scarab_testkit::postgres::MIGRATED_AT;
use sqlx::PgPool;

use crate::common::{fresh_db, migrated_db};

/// Every object in the schema as Postgres writes it out, one a line.
const CATALOG: &str = "
    SELECT format('relation %s %s %s %s', c.relkind, c.relname, c.relpersistence, c.reloptions)
      FROM pg_class c WHERE c.relnamespace = 'public'::regnamespace
    UNION ALL
    SELECT format('column %s %s %s %s not null %s default %s generated %s identity %s collation %s',
                  a.attrelid::regclass, a.attnum, a.attname, format_type(a.atttypid, a.atttypmod),
                  a.attnotnull, pg_get_expr(d.adbin, d.adrelid), a.attgenerated, a.attidentity,
                  a.attcollation::regcollation)
      FROM pg_attribute a
      JOIN pg_class c ON c.oid = a.attrelid AND c.relkind IN ('r', 'p', 'v', 'm')
      LEFT JOIN pg_attrdef d ON (d.adrelid, d.adnum) = (a.attrelid, a.attnum)
     WHERE c.relnamespace = 'public'::regnamespace AND a.attnum > 0 AND NOT a.attisdropped
    UNION ALL
    SELECT format('index %s valid %s ready %s', pg_get_indexdef(i.indexrelid), i.indisvalid,
                  i.indisready)
      FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
     WHERE c.relnamespace = 'public'::regnamespace
    UNION ALL
    SELECT format('constraint %s %s %s validated %s', conrelid::regclass, conname,
                  pg_get_constraintdef(oid), convalidated)
      FROM pg_constraint WHERE connamespace = 'public'::regnamespace
    UNION ALL
    SELECT format('trigger %s enabled %s', pg_get_triggerdef(oid), tgenabled)
      FROM pg_trigger WHERE NOT tgisinternal
    UNION ALL
    SELECT 'function ' || pg_get_functiondef(oid)
      FROM pg_proc WHERE pronamespace = 'public'::regnamespace AND prokind IN ('f', 'p')
    UNION ALL
    SELECT format('type %s %s', t.typname,
                  (SELECT string_agg(enumlabel, ',' ORDER BY enumsortorder)
                     FROM pg_enum WHERE enumtypid = t.oid))
      FROM pg_type t WHERE t.typnamespace = 'public'::regnamespace
    UNION ALL
    SELECT format('extension %s %s', extname, extversion) FROM pg_extension
    UNION ALL
    SELECT format('setting of the database %s', setconfig) FROM pg_db_role_setting
     WHERE setdatabase = (SELECT oid FROM pg_database WHERE datname = current_database())";

/// The schema and every row, but for how long each migration took and the
/// times a copy gets anew.
async fn fingerprint(pool: &PgPool) -> BTreeSet<String> {
    let mut lines: BTreeSet<String> = sqlx::query_scalar(CATALOG)
        .fetch_all(pool)
        .await
        .expect("read the catalog")
        .into_iter()
        .collect();
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT tablename::text FROM pg_tables WHERE schemaname = 'public'")
            .fetch_all(pool)
            .await
            .unwrap();
    assert!(tables.len() > 50, "the tables: {tables:?}");
    for table in tables {
        let times: Vec<&str> = MIGRATED_AT
            .iter()
            .filter(|(t, ..)| *t == table)
            .map(|(_, column, _)| *column)
            .chain((table == "_sqlx_migrations").then_some("execution_time"))
            .collect();
        let rows: Vec<String> =
            sqlx::query_scalar(&format!("SELECT (to_jsonb(t) - $1)::text FROM {table} t"))
                .bind(times)
                .fetch_all(pool)
                .await
                .unwrap();
        lines.insert(format!("{} rows in {table}", rows.len()));
        lines.extend(rows.into_iter().map(|r| format!("row of {table}: {r}")));
    }
    lines
}

/// Every test that starts from `migrated_db` stands on this one. Kills: a
/// template that is not the whole of `migrate()`, one from other migrations,
/// and a migration that writes the time it ran and is not in `MIGRATED_AT`.
#[tokio::test]
async fn a_copy_of_the_template_is_what_the_migrations_make() {
    let Some(empty) = fresh_db().await else {
        return;
    };
    PostgresDb::with_pool(empty.pool.clone())
        .migrate()
        .await
        .unwrap();
    let copy = migrated_db().await.unwrap();
    let (made, copied) = (
        fingerprint(&empty.pool).await,
        fingerprint(&copy.pool).await,
    );
    let missing: Vec<_> = made.difference(&copied).collect();
    let extra: Vec<_> = copied.difference(&made).collect();
    assert!(
        missing.is_empty() && extra.is_empty(),
        "the copy is without {missing:#?}\nand has {extra:#?}\n\
         (`just test` drops the templates of earlier runs, if this one is old)"
    );
    empty.cleanup().await;
    copy.cleanup().await;
}

/// Kills: the times of the template left in its copies.
#[tokio::test]
async fn a_copy_is_as_if_migrated_just_now() {
    let Some(first) = migrated_db().await else {
        return;
    };
    let before: i64 =
        sqlx::query_scalar("SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint")
            .fetch_one(&first.pool)
            .await
            .unwrap();
    let copy = migrated_db().await.unwrap();
    let (log, depot, migration): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT at FROM log_store_epoch), (SELECT epoch FROM depot_borrow_tracking_epoch),
                (SELECT (extract(epoch FROM max(installed_on)) * 1000)::bigint
                   FROM _sqlx_migrations)",
    )
    .fetch_one(&copy.pool)
    .await
    .unwrap();
    assert!(
        log >= before,
        "the log store began {} ms early",
        before - log
    );
    assert!(
        depot >= before / 1000,
        "the Depot's epoch {depot}, {before}"
    );
    assert!(
        migration >= before,
        "a migration ran {} ms early",
        before - migration
    );
    first.cleanup().await;
    copy.cleanup().await;
}
