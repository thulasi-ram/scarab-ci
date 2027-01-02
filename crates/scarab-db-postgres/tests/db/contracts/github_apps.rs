//! `GithubAppStore` and the connections that name a registered App
//! (git-bug 0765b19): one contract, run against the in-memory registry in
//! `scarab_testkit` (always) and Postgres (a throwaway database, skipping
//! cleanly when `SCARAB_TEST_DATABASE_URL` is unset). An App id is
//! registered once; a connection may name only a registered App; an App a
//! connection names is not deleted; a replaced key raises the version; and
//! writing a connection never changes the App it names; only
//! `set_connection_github_app` does.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_forge::{
    github_app_credential_ref, github_app_of, ForgeConnection, ForgeConnectionStore, ForgeKind,
    GithubAppDelete, GithubAppStore, RegisteredGithubApp,
};
use scarab_testkit::InMemoryDb;

fn app(app_id: u64, org: &str) -> RegisteredGithubApp {
    RegisteredGithubApp {
        app_id,
        org: org.into(),
        slug: format!("app-{app_id}"),
        name: format!("App {app_id}"),
        owner_login: org.into(),
        owner_id: 7,
        html_url: format!("https://github.com/apps/app-{app_id}"),
        key_version: 1,
        previous_hook_secret_until: None,
        hook_confirmed: false,
        registered_by: "alice".into(),
        registered_at: 1_000,
        key_replaced_at: None,
    }
}

fn installation(id: u64, credential_ref: String) -> ForgeConnection {
    ForgeConnection {
        id: format!("github-install-{id}"),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref,
        org: Some("acme".into()),
        installation_id: Some(id),
        account_id: Some(7),
        account_login: Some("acme".into()),
    }
}

async fn contract<S: GithubAppStore + ForgeConnectionStore>(store: &S) {
    // A connection may not name an App nobody registered.
    assert!(store
        .put_connection(&installation(5, github_app_credential_ref(42)))
        .await
        .is_err());

    assert!(store.insert_github_app(&app(42, "acme")).await.unwrap());
    assert!(
        !store.insert_github_app(&app(42, "globex")).await.unwrap(),
        "an App id is registered once"
    );
    assert_eq!(store.github_app(42).await.unwrap().unwrap().org, "acme");
    assert_eq!(store.github_apps_of("acme").await.unwrap().len(), 1);
    assert!(store.github_apps_of("globex").await.unwrap().is_empty());

    store
        .put_connection(&installation(5, github_app_credential_ref(42)))
        .await
        .unwrap();
    store
        .put_connection(&installation(6, "github-app".into()))
        .await
        .unwrap();
    assert_eq!(
        store.connections_of_github_app(42).await.unwrap(),
        vec!["github-install-5".to_string()]
    );

    // A write that builds the connection without its App keeps the App;
    // one that names an App does not move a server-App connection to it.
    store
        .put_connection(&installation(5, "github-app".into()))
        .await
        .unwrap();
    store
        .put_connection(&installation(6, github_app_credential_ref(42)))
        .await
        .unwrap();
    let five = store
        .get_connection("github-install-5")
        .await
        .unwrap()
        .unwrap();
    let six = store
        .get_connection("github-install-6")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(github_app_of(&five), Some(42));
    assert_eq!(github_app_of(&six), None);

    // An App a connection names is not deleted.
    assert_eq!(
        store.delete_github_app(42).await.unwrap(),
        GithubAppDelete::InUse(vec!["github-install-5".into()])
    );

    // A replaced key raises the version.
    assert!(store.github_app_key_replaced(42, 2_000).await.unwrap());
    let replaced = store.github_app(42).await.unwrap().unwrap();
    assert_eq!(
        (replaced.key_version, replaced.key_replaced_at),
        (2, Some(2_000))
    );
    store
        .set_github_app_hook(42, Some(i64::MAX), false)
        .await
        .unwrap();
    let hook = store.github_app(42).await.unwrap().unwrap();
    assert_eq!(
        (hook.previous_hook_secret_until, hook.hook_confirmed),
        (Some(i64::MAX), false)
    );

    // One rotation at a time: a claim held past `now` refuses another; a
    // released or lapsed one does not.
    assert!(store.claim_github_app_hook(42, 3_000, 4_000).await.unwrap());
    assert!(!store.claim_github_app_hook(42, 3_500, 5_000).await.unwrap());
    assert!(store.claim_github_app_hook(42, 4_000, 5_000).await.unwrap());
    // A release by the rotation whose claim lapsed (until 4 000) leaves the
    // newer claim (until 5 000) held.
    store.release_github_app_hook(42, 4_000).await.unwrap();
    assert!(!store.claim_github_app_hook(42, 4_100, 6_000).await.unwrap());
    store.release_github_app_hook(42, 5_000).await.unwrap();
    assert!(store.claim_github_app_hook(42, 4_100, 5_000).await.unwrap());
    assert!(
        !store.claim_github_app_hook(43, 0, 1).await.unwrap(),
        "no such App"
    );

    // An App's connection is inserted only when its id is free.
    let mut fresh = installation(7, github_app_credential_ref(42));
    fresh.org = None;
    assert!(store.insert_app_connection(&fresh).await.unwrap());
    let mut again = fresh.clone();
    again.org = Some("globex".into());
    assert!(!store.insert_app_connection(&again).await.unwrap());
    assert_eq!(
        store
            .get_connection("github-install-7")
            .await
            .unwrap()
            .unwrap()
            .org,
        None
    );
    // Only an unassigned connection of that App is deleted this way.
    assert!(!store
        .delete_unassigned_app_connection("github-install-7", 43)
        .await
        .unwrap());
    let mut assigned = installation(8, github_app_credential_ref(42));
    assigned.org = Some("acme".into());
    assert!(store.insert_app_connection(&assigned).await.unwrap());
    assert!(!store
        .delete_unassigned_app_connection("github-install-8", 42)
        .await
        .unwrap());
    assert!(store
        .get_connection("github-install-8")
        .await
        .unwrap()
        .is_some());
    store
        .delete_connection(
            "github-install-8",
            scarab_forge::ConnectionChange { by: "test", at: 0 },
        )
        .await
        .unwrap();
    assert!(store
        .delete_unassigned_app_connection("github-install-7", 42)
        .await
        .unwrap());
    assert!(store
        .get_connection("github-install-7")
        .await
        .unwrap()
        .is_none());

    // Only the dedicated write moves a connection between Apps.
    store
        .set_connection_github_app("github-install-5", None, "github-app")
        .await
        .unwrap();
    store
        .set_connection_github_app("github-install-6", Some(42), "github-app")
        .await
        .unwrap();
    assert_eq!(
        store.connections_of_github_app(42).await.unwrap(),
        vec!["github-install-6".to_string()]
    );
    assert!(store
        .set_connection_github_app("github-install-6", Some(43), "github-app")
        .await
        .is_err());

    store
        .delete_connection(
            "github-install-6",
            scarab_forge::ConnectionChange { by: "test", at: 0 },
        )
        .await
        .unwrap();
    assert_eq!(
        store.delete_github_app(42).await.unwrap(),
        GithubAppDelete::Deleted
    );
    assert_eq!(
        store.delete_github_app(42).await.unwrap(),
        GithubAppDelete::Missing
    );
}

#[tokio::test]
async fn github_apps_in_memory() {
    contract(&InMemoryDb::new()).await;
}

#[tokio::test]
async fn github_apps_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    contract(&db).await;
    tdb.cleanup().await;
}
