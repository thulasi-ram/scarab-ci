//! Migration 0146 (`plugin_slot_connections`, ADR 0097 §1, §5, §8) and
//! `rollback/0146_revert.sql` against real Postgres.
//!
//! A database migrated up to just before 0146 holds bindings written as the
//! schema before 0146 has them; then 0146 runs and the store reads them back
//! through its own code. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is
//! unset.

use crate::common::{fresh_db, wait_until_blocked};
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_plugin::{
    ConnectionSuspension, PluginConnection, PluginConnectionAuthScheme, PluginStore,
    DEFAULT_CONNECTION,
};
use sqlx::PgPool;

const VERSION: i64 = 146;

const REVERT: &str = include_str!("../../../../rollback/0146_revert.sql");
const REVERT_JOURNAL_COLUMN: &str = include_str!("../../../../rollback/0147_revert.sql");
const REVERT_JOURNAL_INDEX: &str = include_str!("../../../../rollback/0148_revert.sql");
/// The migrations after 0146's own, newest first: their reverts run first.
const REVERT_LATER: [&str; 26] = [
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
    include_str!("../../../../rollback/0152_revert.sql"),
    include_str!("../../../../rollback/0151_revert.sql"),
    include_str!("../../../../rollback/0150_revert.sql"),
];

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

/// 0146 as the migrator runs it: inside a transaction of its own. The
/// transaction is spelled in the script, run on the pool, so the future can
/// be spawned (a `&mut *tx` executor inside `tokio::spawn` is not `Send`
/// for every lifetime).
async fn apply_0146_in_a_transaction(pool: PgPool) {
    let m = MIGRATOR
        .iter()
        .find(|m| m.version == VERSION)
        .expect("migration 0146 exists");
    let script = format!("BEGIN;\n{}\nCOMMIT;", m.sql);
    sqlx::raw_sql(&script)
        .execute(&pool)
        .await
        .unwrap_or_else(|e| panic!("apply migration 0146: {e}"));
}

fn manifest(slot: &str, scheme: &str, multiple: bool) -> String {
    let read_rules = if scheme == "bearer" {
        r#","read_rules":[{"method":"GET","path":"/api/version"}]"#
    } else {
        ""
    };
    let multiple = if multiple { r#","multiple":true"# } else { "" };
    format!(
        r#"{{"plugin":"argocd","capabilities":["use_connection"],
            "connections":[{{"name":"{slot}","auth_schemes":["{scheme}"]{read_rules}{multiple}}}]}}"#
    )
}

/// An installation written as every schema since 0091 has it.
async fn seed_installation(pool: &PgPool, id: &str, name: &str, manifest: &str) {
    sqlx::query(
        "INSERT INTO plugin_installation_names (org, name, installation_id, installed_at)
         VALUES ('acme', $2, $1, 1)",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await
    .expect("seed the name");
    sqlx::query(
        "INSERT INTO plugin_installations
             (org, name, id, plugin, image, manifest, manifest_sha256, config, state,
              approved_by, approved_at)
         VALUES ('acme', $2, $1, 'argocd', 'ghcr.io/acme/argocd@sha256:aaaa', $3::jsonb,
                 'sha', '{}', 'enabled', 'amy', 1)",
    )
    .bind(id)
    .bind(name)
    .bind(manifest)
    .execute(pool)
    .await
    .expect("seed the installation");
}

/// A binding as a server before 0146 wrote it.
const OLD_BIND: &str = "INSERT INTO plugin_connections
     (installation_id, slot, base_url, auth_scheme, credential_ref, updated_by, updated_at)
 VALUES ($1, $2, $3, $4, $5, 'amy', 7)";

/// The read a server before 0146 makes on every proxied request.
const OLD_READ: &str = "SELECT credential_ref FROM plugin_connections
  WHERE installation_id = $1 AND slot = $2";

fn connection(installation_id: &str, slot: &str, name: &str, scheme: &str) -> PluginConnection {
    PluginConnection {
        installation_id: installation_id.into(),
        slot: slot.into(),
        name: name.into(),
        base_url: format!("https://{slot}.test"),
        auth_scheme: PluginConnectionAuthScheme::parse(scheme).unwrap(),
        credential_ref: format!("pc-{installation_id}-{name}"),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 7,
        suspended: None,
    }
}

async fn has_table(pool: &PgPool, table: &str) -> bool {
    sqlx::query_scalar::<_, Option<String>>("SELECT to_regclass($1)::TEXT")
        .bind(table)
        .fetch_one(pool)
        .await
        .unwrap()
        .is_some()
}

/// Every binding before 0146, bearer and passthrough, is its slot's
/// `default` after it, with the credential key it had; the old table is
/// gone, so the read an older server still running makes fails instead of
/// taking one row of a slot that now holds several.
/// Kills: a copy that drops a scheme or renames a key (the credential is
/// orphaned and the broker answers 409), a kept old table (an older replica
/// reads the first row of a `multiple` slot).
#[tokio::test]
async fn bindings_from_before_0146_are_default_and_the_old_read_fails() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < VERSION).await;
    seed_installation(
        &pool,
        "0000000001",
        "argocd",
        &manifest("argocd", "bearer", false),
    )
    .await;
    seed_installation(&pool, "0000000002", "aws", &manifest("aws", "none", false)).await;
    for (id, slot, scheme) in [
        ("0000000001", "argocd", "bearer"),
        ("0000000002", "aws", "none"),
    ] {
        let c = connection(id, slot, DEFAULT_CONNECTION, scheme);
        sqlx::query(OLD_BIND)
            .bind(id)
            .bind(slot)
            .bind(&c.base_url)
            .bind(scheme)
            .bind(&c.credential_ref)
            .execute(&pool)
            .await
            .expect("bind as a server before 0146");
    }
    apply(&pool, |v| v >= VERSION).await;

    let db = PostgresDb::with_pool(pool.clone());
    for (id, slot, scheme) in [
        ("0000000001", "argocd", "bearer"),
        ("0000000002", "aws", "none"),
    ] {
        assert_eq!(
            db.connections(id).await.unwrap(),
            vec![connection(id, slot, DEFAULT_CONNECTION, scheme)],
            "{slot}"
        );
        assert_eq!(
            db.connection(id, slot, DEFAULT_CONNECTION).await.unwrap(),
            Some(connection(id, slot, DEFAULT_CONNECTION, scheme))
        );
    }
    assert!(!has_table(&pool, "plugin_connections").await);
    let old = sqlx::query(OLD_READ)
        .bind("0000000001")
        .bind("argocd")
        .execute(&pool)
        .await
        .expect_err("the old table is gone");
    let code = old
        .as_database_error()
        .and_then(|e| e.code())
        .map(|c| c.into_owned());
    assert_eq!(code.as_deref(), Some("42P01"), "{old}");
    tdb.cleanup().await;
}

/// A bind an older server has in flight while 0146 runs is not lost: 0146
/// waits for it (EXCLUSIVE on the old table) before it copies, so the row is
/// copied rather than committed into a table about to be dropped.
/// Kills: 0146 without its `LOCK TABLE`, which copies without the
/// uncommitted row and then drops it with the table.
#[tokio::test]
async fn a_bind_in_flight_while_0146_runs_is_copied_not_lost() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < VERSION).await;
    seed_installation(
        &pool,
        "0000000001",
        "argocd",
        &manifest("argocd", "bearer", false),
    )
    .await;

    // An older server's bind, not yet committed.
    let mut older = pool.begin().await.unwrap();
    sqlx::query(OLD_BIND)
        .bind("0000000001")
        .bind("argocd")
        .bind("https://argocd.test")
        .bind("bearer")
        .bind("pc-0000000001-default")
        .execute(&mut *older)
        .await
        .unwrap();

    let migrating = tokio::spawn(apply_0146_in_a_transaction(pool.clone()));
    wait_until_blocked(&pool, "%plugin_slot_connections%").await;
    older.commit().await.unwrap();
    migrating.await.unwrap();
    apply(&pool, |v| v > VERSION).await;

    let db = PostgresDb::with_pool(pool.clone());
    assert_eq!(
        db.connections("0000000001").await.unwrap(),
        vec![connection(
            "0000000001",
            "argocd",
            DEFAULT_CONNECTION,
            "bearer"
        )]
    );
    tdb.cleanup().await;
}

/// The name column takes only a DNS-1123 label, whatever writes the table.
/// The revert refuses while a live manifest, or a version an upgrade
/// replaced, declares `multiple` (the older server cannot read either);
/// with neither, it brings back each slot's `default` binding only, runs
/// twice, and 0146 runs again after it.
/// Kills: a CHECK that takes any name; a revert that carries a second name
/// into a table keyed by slot (or fails on it), that reads only the live
/// manifests, or that a second run breaks.
#[tokio::test]
async fn the_0146_revert_refuses_multiple_keeps_default_only_and_runs_twice() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    seed_installation(
        &pool,
        "0000000001",
        "argocd",
        &manifest("argocd", "bearer", true),
    )
    .await;
    for name in [DEFAULT_CONNECTION, "qa"] {
        db.put_connection(&connection("0000000001", "argocd", name, "bearer"))
            .await
            .unwrap();
    }
    for bad in ["Bad_Name", ""] {
        let refused = sqlx::query(
            "INSERT INTO plugin_slot_connections
                 (installation_id, slot, name, base_url, auth_scheme, credential_ref,
                  updated_by, updated_at)
             VALUES ('0000000001', 'argocd', $1, 'https://x.test', 'bearer', $2, 'amy', 1)",
        )
        .bind(bad)
        .bind(format!("pc-bad-{bad}"))
        .execute(&pool)
        .await;
        assert!(refused.is_err(), "name {bad:?} was stored");
    }

    for revert in REVERT_LATER {
        sqlx::raw_sql(revert).execute(&pool).await.unwrap();
    }
    sqlx::raw_sql(REVERT_JOURNAL_INDEX)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT_JOURNAL_COLUMN)
        .execute(&pool)
        .await
        .unwrap();

    // The refusal raises inside the script's transaction: run it on one
    // connection and roll that back, so the pool gets no aborted one.
    let refuses = |why: &'static str| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            let refused = sqlx::raw_sql(REVERT)
                .execute(&mut *conn)
                .await
                .expect_err(why);
            assert!(refused.to_string().contains("`multiple`"), "{refused}");
            sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
        }
    };
    refuses("refused while the live manifest declares multiple").await;
    assert!(
        has_table(&pool, "plugin_slot_connections").await,
        "nothing changed"
    );

    // Upgraded away from `multiple`, but a replaced version still declares it.
    sqlx::query("UPDATE plugin_installations SET manifest = $1::jsonb WHERE id = '0000000001'")
        .bind(manifest("argocd", "bearer", false))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO plugin_installation_versions
             (installation_id, image, manifest, manifest_sha256, approved_by, approved_at,
              replaced_by, replaced_at)
         VALUES ('0000000001', 'ghcr.io/acme/argocd@sha256:aaaa', $1::jsonb, 'sha-old', 'amy',
                 1, 'bob', 2)",
    )
    .bind(manifest("argocd", "bearer", true))
    .execute(&pool)
    .await
    .unwrap();
    refuses("refused while a replaced version declares multiple").await;
    assert!(
        has_table(&pool, "plugin_slot_connections").await,
        "nothing changed"
    );

    sqlx::query("DELETE FROM plugin_installation_versions")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_table(&pool, "plugin_slot_connections").await);
    let kept: Vec<(String, String)> =
        sqlx::query_as("SELECT slot, credential_ref FROM plugin_connections")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        kept,
        vec![("argocd".to_string(), "pc-0000000001-default".to_string())]
    );
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version >= 146")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);

    db.migrate().await.unwrap();
    assert_eq!(
        db.connections("0000000001").await.unwrap(),
        vec![connection(
            "0000000001",
            "argocd",
            DEFAULT_CONNECTION,
            "bearer"
        )]
    );
    tdb.cleanup().await;
}

async fn recorded(pool: &PgPool, version: i64) -> bool {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM _sqlx_migrations WHERE version = $1")
        .bind(version)
        .fetch_one(pool)
        .await
        .unwrap()
        == 1
}

/// Run before 0150's revert, the 0146 revert refuses and changes nothing:
/// the suspended connection, its table and both migration rows stay, so
/// 0150's revert still refuses on the suspension. In order, the chain
/// reverts.
/// Kills: a 0146 revert without its order check, which drops the table
/// with the suspension; 0150's revert then finds no column, skips its
/// refusal, and the older server calls the suspended connection.
#[tokio::test]
async fn the_0146_revert_refuses_before_the_0150_revert_and_changes_nothing() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    seed_installation(
        &pool,
        "0000000001",
        "argocd",
        &manifest("argocd", "bearer", false),
    )
    .await;
    db.put_connection(&connection(
        "0000000001",
        "argocd",
        DEFAULT_CONNECTION,
        "bearer",
    ))
    .await
    .unwrap();
    db.set_connection_suspended(
        "0000000001",
        "argocd",
        DEFAULT_CONNECTION,
        Some(&ConnectionSuspension {
            by: "amy".into(),
            at: 8,
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let [revert_0175, revert_0174, revert_0173, revert_0172, revert_0171, revert_0170, revert_0169, revert_0168, revert_0167, revert_0166, revert_0165, revert_0164, revert_0163, revert_0162, revert_0161, revert_0160, revert_0159, revert_0158, revert_0157, revert_0156, revert_0155, revert_0154, revert_0153, revert_0152, revert_0151, revert_0150] =
        REVERT_LATER;
    sqlx::raw_sql(revert_0175).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0174).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0173).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0172).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0171).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0170).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0169).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0168).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0167).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0166).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0165).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0164).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0163).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0162).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0161).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0160).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0159).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0158).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0157).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0156).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0155).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0154).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0153).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0152).execute(&pool).await.unwrap();
    sqlx::raw_sql(revert_0151).execute(&pool).await.unwrap();

    // The refusals raise inside the script's transaction: run each on one
    // connection and roll that back, so the pool gets no aborted one.
    let refused = |script: &'static str| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            let refused = sqlx::raw_sql(script)
                .execute(&mut *conn)
                .await
                .expect_err("refused")
                .to_string();
            sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
            refused
        }
    };
    let message = refused(REVERT).await;
    assert!(message.contains("150, 148, 147"), "{message}");
    assert!(
        has_table(&pool, "plugin_slot_connections").await,
        "nothing changed"
    );
    assert!(!has_table(&pool, "plugin_connections").await);
    assert!(recorded(&pool, 146).await && recorded(&pool, 150).await);
    let kept = db
        .connection("0000000001", "argocd", DEFAULT_CONNECTION)
        .await
        .unwrap()
        .expect("the connection is kept");
    assert!(kept.suspended.is_some(), "still suspended");
    let message = refused(revert_0150).await;
    assert!(message.contains("suspended"), "{message}");

    db.set_connection_suspended("0000000001", "argocd", DEFAULT_CONNECTION, None)
        .await
        .unwrap()
        .unwrap();
    for revert in [
        revert_0150,
        REVERT_JOURNAL_INDEX,
        REVERT_JOURNAL_COLUMN,
        REVERT,
    ] {
        sqlx::raw_sql(revert).execute(&pool).await.unwrap();
    }
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version >= 146")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
    tdb.cleanup().await;
}
