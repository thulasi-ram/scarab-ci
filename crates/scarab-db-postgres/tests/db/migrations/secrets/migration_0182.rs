//! Migration 0182 and `rollback/0182_revert.sql` (cloud identities usable
//! before approval). Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use crate::common::fresh_db;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore,
};
use scarab_db_postgres::PostgresDb;
use scarab_secrets::SecretScope;

const REVERT: &str = include_str!("../../../../rollback/0182_revert.sql");

fn marked(seed: u8, scope: SecretScope) -> CloudIdentity {
    CloudIdentity {
        only_library: None,
        usable_before_approval: true,
        id: CloudIdentityId::from_random_bytes([seed; 24]),
        scope,
        name: CloudIdentityName::parse("aws-plan").unwrap(),
        service: CloudIdentityService::new(
            CloudIdentityForm::Token,
            Some("sts.example".into()),
            None,
            None,
        )
        .unwrap(),
        created_at: 1,
        updated_at: 1,
        created_by: "amy".into(),
    }
}

/// The mark is kept at the two scopes that name an Environment and refused at
/// the two that do not, a change leaves it, and the revert refuses while one
/// exists.
/// Kills: a mark at a Project scope, which its own admin could set; a change
/// that writes the mark; and a revert that turns the identity of a plan's role
/// into an ordinary one.
#[tokio::test]
async fn a_mark_needs_an_environment_survives_a_change_and_stops_the_0182_revert() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    let org = || "acme".to_string();
    for scope in [
        SecretScope::Org { org: org() },
        SecretScope::Repo {
            org: org(),
            repo: "infra".into(),
        },
    ] {
        let refused = db.insert_cloud_identity(&marked(1, scope)).await;
        let refused = refused.expect_err("refused").to_string();
        assert!(
            refused.contains("cloud_identities_before_approval_scope"),
            "{refused}"
        );
    }
    let shared = marked(
        2,
        SecretScope::OrgEnvironment {
            org: org(),
            environment: "prod".into(),
        },
    );
    let own = marked(
        3,
        SecretScope::EnvironmentProject {
            org: org(),
            project: "infra".into(),
            environment: "prod".into(),
        },
    );
    for identity in [&shared, &own] {
        assert!(db.insert_cloud_identity(identity).await.unwrap());
    }
    // The change a server makes that read the row without the column.
    let unseen = CloudIdentity {
        usable_before_approval: false,
        updated_at: 2,
        ..own.clone()
    };
    assert!(db.update_cloud_identity(&unseen, &unseen).await.unwrap());
    let read = db.cloud_identity("acme", &own.id).await.unwrap().unwrap();
    assert_eq!((read.updated_at, read.usable_before_approval), (2, true));

    // The refusal raises inside the script's transaction: one connection,
    // rolled back, so the pool gets no aborted one.
    let mut conn = pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(REVERT)
        .execute(&mut *conn)
        .await
        .expect_err("refused while an identity is usable before approval")
        .to_string();
    for identity in [&shared, &own] {
        assert!(refused.contains(identity.id.as_str()), "{refused}");
    }
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);

    for identity in [&shared, &own] {
        assert!(db
            .delete_cloud_identity("acme", &identity.id)
            .await
            .unwrap());
    }
    for _ in 0..2 {
        sqlx::raw_sql(REVERT).execute(&pool).await.unwrap();
    }
    db.migrate().await.expect("0182 runs again");
    tdb.cleanup().await;
}
