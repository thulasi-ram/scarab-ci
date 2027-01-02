//! `rollback/0150_revert.sql` (a plugin connection's suspension, ADR 0097
//! §7) against real Postgres. Skips cleanly when `SCARAB_TEST_DATABASE_URL`
//! is unset.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_plugin::{
    ConnectionSuspension, PluginConnection, PluginConnectionAuthScheme, PluginStore,
    DEFAULT_CONNECTION,
};
use sqlx::PgPool;

const REVERT: &str = include_str!("../../../../rollback/0150_revert.sql");
/// The migrations after 0150, newest first: their reverts run first.
const REVERT_LATER: [&str; 45] = [
    include_str!("../../../../rollback/0195_revert.sql"),
    include_str!("../../../../rollback/0194_revert.sql"),
    include_str!("../../../../rollback/0193_revert.sql"),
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
    include_str!("../../../../rollback/0152_revert.sql"),
    include_str!("../../../../rollback/0151_revert.sql"),
];

async fn has_column(pool: &PgPool, column: &str) -> bool {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM information_schema.columns
          WHERE table_schema = current_schema()
            AND table_name = 'plugin_slot_connections' AND column_name = $1",
    )
    .bind(column)
    .fetch_one(pool)
    .await
    .unwrap()
        == 1
}

/// The revert refuses while a connection is suspended (a server before
/// 0150 would call it) and changes nothing; once it is resumed the revert
/// drops both columns, and a second run changes nothing. Kills: a revert
/// without its guard, which hands a suspended connection back to callers.
#[tokio::test]
async fn the_0150_revert_refuses_while_a_connection_is_suspended() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    sqlx::query(
        "INSERT INTO plugin_installation_names (org, name, installation_id, installed_at)
         VALUES ('acme', 'argocd', '0000000001', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plugin_installations
             (org, name, id, plugin, image, manifest, manifest_sha256, config, state,
              approved_by, approved_at)
         VALUES ('acme', 'argocd', '0000000001', 'argocd', 'ghcr.io/acme/argocd@sha256:aaaa',
                 '{\"plugin\":\"argocd\",\"capabilities\":[\"use_connection\"],
                   \"connections\":[{\"name\":\"argocd\",\"auth_schemes\":[\"bearer\"]}]}'::jsonb,
                 'sha', '{}', 'enabled', 'amy', 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    db.put_connection(&PluginConnection {
        installation_id: "0000000001".into(),
        slot: "argocd".into(),
        name: DEFAULT_CONNECTION.into(),
        base_url: "https://argo.test".into(),
        auth_scheme: PluginConnectionAuthScheme::Bearer,
        credential_ref: "pc-default".into(),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 1,
        suspended: None,
    })
    .await
    .unwrap();
    db.set_connection_suspended(
        "0000000001",
        "argocd",
        DEFAULT_CONNECTION,
        Some(&ConnectionSuspension {
            by: "amy".into(),
            at: 2,
        }),
        None,
    )
    .await
    .unwrap()
    .unwrap();
    for revert in REVERT_LATER {
        sqlx::raw_sql(revert).execute(&pool).await.unwrap();
    }

    // The refusal raises inside the script's transaction: run it on one
    // connection and roll that back, so the pool gets no aborted one.
    {
        let mut conn = pool.acquire().await.unwrap();
        let refused = sqlx::raw_sql(REVERT)
            .execute(&mut *conn)
            .await
            .expect_err("refused while a connection is suspended");
        assert!(refused.to_string().contains("suspended"), "{refused}");
        sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    }
    assert!(has_column(&pool, "suspended_at").await, "nothing changed");

    db.set_connection_suspended("0000000001", "argocd", DEFAULT_CONNECTION, None, None)
        .await
        .unwrap()
        .unwrap();
    sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert!(!has_column(&pool, "suspended_at").await);
    assert!(!has_column(&pool, "suspended_by").await);
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version >= 150")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
    tdb.cleanup().await;
}
