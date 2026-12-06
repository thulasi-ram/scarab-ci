//! `ForgeConnectionStore::project_named` (flow audit B16): one contract, run
//! against the trait's default walk (the in-memory registry in
//! `scarab_testkit`, always) and the Postgres query (a throwaway database,
//! skipping cleanly when `SCARAB_TEST_DATABASE_URL` is unset). A typed name
//! finds the org's Project ignoring ASCII case; when two bindings differ only
//! in case, the one spelled as typed wins, then the first in byte order; and
//! another org's Project is never found.

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_testkit::InMemoryDb;

async fn seed(store: &dyn ForgeConnectionStore) {
    store
        .put_connection(&ForgeConnection {
            id: "fj".into(),
            kind: ForgeKind::Forgejo,
            base_url: "https://forgejo.example".into(),
            credential_ref: "fj-token".into(),
            org: None,
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
    // Two spellings of one acme repository, as configuration may declare
    // them, and globex's own `web-api`.
    for (owner, name) in [
        ("acme", "web-api"),
        ("acme", "Web-API"),
        ("globex", "web-api"),
    ] {
        let repo = RepoRef {
            owner: owner.into(),
            name: name.into(),
        };
        store
            .upsert_repo_binding("fj", &repo, owner, name)
            .await
            .unwrap();
    }
}

async fn assert_project_named(store: &dyn ForgeConnectionStore) {
    let named = |org: &'static str, name: &'static str| async move {
        store.project_named(org, name).await.unwrap()
    };
    assert_eq!(named("acme", "web-api").await.as_deref(), Some("web-api"));
    assert_eq!(named("acme", "Web-API").await.as_deref(), Some("Web-API"));
    // Neither is spelled as typed: byte order, and `W` sorts before `w`.
    assert_eq!(named("acme", "WEB-API").await.as_deref(), Some("Web-API"));
    assert_eq!(named("globex", "WEB-API").await.as_deref(), Some("web-api"));
    assert_eq!(named("acme", "web-ui").await, None);
    assert_eq!(named("initech", "web-api").await, None);
}

#[tokio::test]
async fn project_named_in_memory() {
    let db = InMemoryDb::new();
    seed(&db).await;
    assert_project_named(&db).await;
}

#[tokio::test]
async fn project_named_postgres() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    seed(&db).await;
    assert_project_named(&db).await;
    tdb.cleanup().await;
}
