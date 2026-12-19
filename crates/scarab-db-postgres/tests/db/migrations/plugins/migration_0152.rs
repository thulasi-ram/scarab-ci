//! Migration 0152 (link bindings keyed by connection, ADR 0097 §11) and
//! `rollback/0152_revert.sql` against real Postgres.
//!
//! A database migrated up to just before 0152 holds a link binding and a
//! last base URL as the schema before it has them; then 0152 runs and the
//! store reads them back through its own code. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_db_postgres::{PostgresDb, MIGRATOR};
use scarab_plugin::{LinkSlotState, PluginLinkBinding, PluginStore};
use sqlx::PgPool;

const VERSION: i64 = 152;

const REVERT: &str = include_str!("../../../../rollback/0152_revert.sql");

async fn apply(pool: &PgPool, which: impl Fn(i64) -> bool) {
    for m in MIGRATOR.iter().filter(|m| which(m.version)) {
        sqlx::raw_sql(&m.sql)
            .execute(pool)
            .await
            .unwrap_or_else(|e| panic!("apply migration {}: {e}", m.version));
    }
}

/// A manifest with a page, the connection slot `argocd` and the link slot
/// `dashboard`, bound once per connection of `argocd` when `per_connection`.
fn manifest(per_connection: bool) -> String {
    let (multiple, of) = if per_connection {
        (r#","multiple":true"#, r#","per_connection_of":"argocd""#)
    } else {
        ("", "")
    };
    format!(
        r#"{{"plugin":"argocd","capabilities":["use_connection","contribute_ui"],
            "connections":[{{"name":"argocd","auth_schemes":["bearer"]{multiple}}}],
            "ui":[{{"point":"step_panel","entry":"step.html","height":300}}],
            "links":{{"dashboard":{{"description":"The app"{of}}}}}}}"#
    )
}

async fn set_manifest(pool: &PgPool, per_connection: bool) {
    sqlx::query("UPDATE plugin_installations SET manifest = $1::jsonb WHERE id = '0000000001'")
        .bind(manifest(per_connection))
        .execute(pool)
        .await
        .unwrap();
}

/// The installation `argocd` (`0000000001`), as every schema since 0122
/// writes it.
async fn seed_installation(pool: &PgPool) {
    sqlx::query(
        "INSERT INTO plugin_installation_names (org, name, installation_id, installed_at)
         VALUES ('acme', 'argocd', '0000000001', 1)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plugin_installations
             (org, name, id, plugin, image, manifest, manifest_sha256, config, state,
              approved_by, approved_at)
         VALUES ('acme', 'argocd', '0000000001', 'argocd', 'ghcr.io/acme/argocd@sha256:aaaa',
                 $1::jsonb, 'sha', '{}', 'enabled', 'amy', 1)",
    )
    .bind(manifest(false))
    .execute(pool)
    .await
    .unwrap();
}

/// A link binding and a last base URL from before 0152 are the connection
/// `default`'s after it, and the upsert a server before 0152 makes fails
/// rather than write a row keyed by the slot alone. Kills: existing
/// bindings not read as `default` (the acceptance line), an older server
/// still writing slot-keyed rows.
#[tokio::test]
async fn link_bindings_from_before_0152_are_default_and_an_old_upsert_fails() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    apply(&pool, |v| v < VERSION).await;
    seed_installation(&pool).await;
    sqlx::query(
        "INSERT INTO plugin_link_bindings (installation_id, slot, base_url, updated_by, updated_at)
         VALUES ('0000000001', 'dashboard', 'https://argo.example', 'amy', 7)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plugin_link_last_base_urls (installation_id, slot, base_url)
         VALUES ('0000000001', 'dashboard', 'https://argo.example')",
    )
    .execute(&pool)
    .await
    .unwrap();
    apply(&pool, |v| v >= VERSION).await;

    let db = PostgresDb::with_pool(pool.clone());
    let default = PluginLinkBinding {
        installation_id: "0000000001".into(),
        slot: "dashboard".into(),
        connection: "default".into(),
        base_url: "https://argo.example".into(),
        updated_by: "amy".into(),
        updated_at: 7,
    };
    assert_eq!(
        db.link_slot_states("0000000001")
            .await
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![(
            ("dashboard".to_string(), "default".to_string()),
            LinkSlotState::Set(default)
        )]
    );
    let old_upsert = sqlx::query(
        "INSERT INTO plugin_link_bindings (installation_id, slot, base_url, updated_by, updated_at)
         VALUES ('0000000001', 'dashboard', 'https://other.example', 'eve', 8)
         ON CONFLICT (installation_id, slot) DO UPDATE SET base_url = EXCLUDED.base_url",
    )
    .execute(&pool)
    .await;
    assert!(old_upsert.is_err(), "an older server's upsert went through");
    tdb.cleanup().await;
}

/// The revert refuses while a manifest names `per_connection_of` (a server
/// before 0152 cannot read it) and changes nothing; then it keeps only the
/// `default` rows under the old key, and runs twice. Kills: a revert
/// without its guard, or one that keeps another connection's row as the
/// slot's.
#[tokio::test]
async fn the_0152_revert_refuses_per_connection_of_and_keeps_only_default() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    seed_installation(&pool).await;
    set_manifest(&pool, true).await;
    for (connection, url) in [
        ("default", "https://argo.example"),
        ("qa", "https://qa.example"),
    ] {
        sqlx::query(
            "INSERT INTO plugin_link_bindings
                 (installation_id, slot, connection, base_url, updated_by, updated_at)
             VALUES ('0000000001', 'dashboard', $1, $2, 'amy', 9)",
        )
        .bind(connection)
        .bind(url)
        .execute(&pool)
        .await
        .unwrap();
    }
    {
        let mut conn = pool.acquire().await.unwrap();
        let refused = sqlx::raw_sql(REVERT)
            .execute(&mut *conn)
            .await
            .expect_err("refused while a manifest names per_connection_of");
        assert!(
            refused.to_string().contains("`per_connection_of`"),
            "{refused}"
        );
        sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    }
    assert_eq!(db.link_bindings("0000000001").await.unwrap().len(), 2);

    set_manifest(&pool, false).await;
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    let kept: Vec<(String, String)> =
        sqlx::query_as("SELECT slot, base_url FROM plugin_link_bindings")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        kept,
        vec![("dashboard".to_string(), "https://argo.example".to_string())]
    );
    // The old key again: a second row for the slot is refused.
    let second = sqlx::query(
        "INSERT INTO plugin_link_bindings (installation_id, slot, base_url, updated_by, updated_at)
         VALUES ('0000000001', 'dashboard', 'https://other.example', 'eve', 8)",
    )
    .execute(&pool)
    .await;
    assert!(second.is_err(), "the slot holds one row");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 152")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    tdb.cleanup().await;
}
