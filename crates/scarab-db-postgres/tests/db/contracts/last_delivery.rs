//! `ForgeConnectionStore::last_delivery_at` (flow audit 0.18.0 L6): one
//! contract, run against the in-memory registry in `scarab_testkit`
//! (always) and the Postgres query (a throwaway database, skipping cleanly
//! when `SCARAB_TEST_DATABASE_URL` is unset). A delivery counts for a set
//! of ids when its id is one of the prefixes followed by text with no `:`,
//! so one App's, one connection's or the server App's deliveries are not
//! another's.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_forge::{DeliveryIds, ForgeConnectionStore, ForgeKind};
use scarab_testkit::InMemoryDb;

async fn record(store: &dyn ForgeConnectionStore, forge: ForgeKind, id: &str) {
    store.begin_delivery_try(forge, id, 60_000).await.unwrap();
}

async fn seen(store: &dyn ForgeConnectionStore, forge: ForgeKind, prefixes: &[&str]) -> bool {
    let ids = DeliveryIds::new(prefixes.iter().map(|p| p.to_string()).collect());
    store.last_delivery_at(forge, &ids).await.unwrap().is_some()
}

async fn assert_last_delivery(store: &dyn ForgeConnectionStore) {
    use ForgeKind::{Forgejo, GitHub};
    // App 7's delivery is App 7's alone: not the server App's (the empty
    // prefix), not App 70's, not a Forgejo connection's.
    record(store, GitHub, "github-app-7:d1").await;
    assert!(seen(store, GitHub, &["github-app-7:"]).await);
    assert!(!seen(store, GitHub, &[""]).await);
    assert!(!seen(store, GitHub, &["github-app-70:"]).await);
    assert!(!seen(store, Forgejo, &["github-app-7:"]).await);

    // The server App's delivery is recorded under the sender's id alone.
    record(store, GitHub, "d2").await;
    assert!(seen(store, GitHub, &[""]).await);
    assert!(!seen(store, GitHub, &["github-app-8:"]).await);

    // Connection `a:b`'s move id is not connection `a`'s.
    record(store, Forgejo, "hook-move:a:b:ff").await;
    assert!(!seen(store, Forgejo, &["a:", "hook-move:a:"]).await);
    assert!(seen(store, Forgejo, &["a%3Ab:", "hook-move:a:b:"]).await);
    record(store, Forgejo, "a:d3").await;
    assert!(seen(store, Forgejo, &["a:", "hook-move:a:"]).await);
}

#[tokio::test]
async fn last_delivery_in_memory() {
    assert_last_delivery(&InMemoryDb::new()).await;
}

#[tokio::test]
async fn last_delivery_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    assert_last_delivery(&db).await;
    tdb.cleanup().await;
}
