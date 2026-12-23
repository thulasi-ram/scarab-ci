//! Cloud identities (ADR-0090, migration 0136) against real Postgres: a
//! scope's Project is matched ignoring ASCII case, and resolution takes the
//! most specific scope. The rules on one identity are pure and tested in
//! `scarab-cloud-identity`. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is
//! unset.

use crate::common::fresh_db;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore, LibraryLimit,
};
use scarab_db_postgres::PostgresDb;
use scarab_secrets::SecretScope;

fn identity(seed: u8, scope: SecretScope, audience: &str) -> CloudIdentity {
    CloudIdentity {
        only_library: None,
        id: CloudIdentityId::from_random_bytes([seed; 24]),
        scope,
        name: CloudIdentityName::parse("deploy").unwrap(),
        service: CloudIdentityService::new(
            CloudIdentityForm::Token,
            Some(audience.into()),
            None,
            None,
        )
        .unwrap(),
        created_at: 1,
        updated_at: 1,
        created_by: "amy".into(),
    }
}

/// Kills: a store that keys a Project scope by its spelling (two
/// identities of one name for one Project), or a resolve that stops at a
/// broader scope.
#[tokio::test]
async fn a_project_is_matched_ignoring_case_and_the_most_specific_scope_wins() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let repo = |name: &str| SecretScope::Repo {
        org: "acme".into(),
        repo: name.into(),
    };
    let name = CloudIdentityName::parse("deploy").unwrap();

    assert!(db
        .insert_cloud_identity(&identity(1, SecretScope::Org { org: "acme".into() }, "org"))
        .await
        .unwrap());
    assert!(db
        .insert_cloud_identity(&identity(2, repo("Web-API"), "repo"))
        .await
        .unwrap());
    assert!(
        !db.insert_cloud_identity(&identity(3, repo("web-api"), "other"))
            .await
            .unwrap(),
        "one name per scope, whatever the Project's spelling"
    );
    let stored = db
        .cloud_identity_at(&repo("WEB-api"), &name)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.scope, repo("Web-API"), "kept as it was made");

    let prod = SecretScope::OrgEnvironment {
        org: "acme".into(),
        environment: "prod".into(),
    };
    assert!(db
        .insert_cloud_identity(&identity(4, prod, "orgenv"))
        .await
        .unwrap());
    let audience =
        |found: Option<CloudIdentity>| found.unwrap().service.audience().unwrap().to_string();
    let resolve = |project: &'static str, env: Option<&'static str>| {
        let db = &db;
        let name = &name;
        async move {
            db.resolve_cloud_identity("acme", project, env, name)
                .await
                .unwrap()
        }
    };
    // The org's value for an Environment comes before the Project's default.
    assert_eq!(audience(resolve("web-api", Some("prod")).await), "orgenv");
    assert_eq!(audience(resolve("web-api", Some("staging")).await), "repo");
    assert_eq!(audience(resolve("other", None).await), "org");
    tdb.cleanup().await;
}

/// A library limit is kept with the identity, and a change made without
/// seeing it is refused: the limit stays.
/// Kills: an update by id alone, which removes a limit set a moment before.
#[tokio::test]
async fn a_change_that_did_not_see_the_limit_does_not_remove_it() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let open = identity(1, SecretScope::Org { org: "acme".into() }, "one");
    assert!(db.insert_cloud_identity(&open).await.unwrap());
    let limited = CloudIdentity {
        only_library: Some(LibraryLimit {
            source: "github.com/acme/libs//image.yaml".into(),
            repository_id: 100,
        }),
        ..open.clone()
    };
    assert!(db.update_cloud_identity(&limited, None).await.unwrap());
    assert!(!db.update_cloud_identity(&open, None).await.unwrap());
    let read = db.cloud_identity("acme", &open.id).await.unwrap();
    assert_eq!(read.unwrap().only_library, limited.only_library);
    let seen = limited.only_library.as_ref();
    assert!(db.update_cloud_identity(&open, seen).await.unwrap());
    let read = db.cloud_identity("acme", &open.id).await.unwrap();
    assert_eq!(read.unwrap().only_library, None);
    tdb.cleanup().await;
}
