//! The person search an org's Grant role dialog asks (git-bug 31a1c80) and
//! the batch read of linked accounts a list of people makes: fake/real
//! parity. Each contract is written once over `IdentityStore` and runs
//! against the in-memory store the server tests use
//! (`scarab_testkit::InMemoryIdentities`, unconditional) and the Postgres
//! adapter (skipping when `SCARAB_TEST_DATABASE_URL` is unset; CI sets it).
//! A merge is Postgres-only: the in-memory store refuses one.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{FoldedPasskey, IdentityStore, Placeholder, ProviderIdentity};
use scarab_testkit::InMemoryIdentities;

macro_rules! contract_test {
    ($name:ident, $contract:ident) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn in_memory() {
                $contract(&InMemoryIdentities::new()).await;
            }

            #[tokio::test]
            async fn postgres() {
                let Some(tdb) = migrated_db().await else {
                    eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
                    return;
                };
                let db = PostgresDb::with_pool(tdb.pool.clone());
                db.migrate().await.unwrap();
                $contract(&db).await;
                tdb.cleanup().await;
            }
        }
    };
}

fn account(provider: &str, external_id: &str, handle: &str) -> ProviderIdentity {
    ProviderIdentity {
        provider: provider.into(),
        external_id: external_id.into(),
        handle: handle.into(),
        email: None,
        email_verified: false,
        display_name: None,
    }
}

/// A signed-in Principal `github:<handle>`; its id.
async fn person(store: &dyn IdentityStore, external_id: &str, handle: &str) -> String {
    store
        .sign_in(
            &account("github", external_id, handle),
            &format!("github:{handle}"),
            Placeholder::Never,
            1,
        )
        .await
        .unwrap()
        .id
}

async fn handles(
    store: &dyn IdentityStore,
    q: &str,
    among: &[String],
    limit: usize,
) -> Vec<String> {
    store
        .search(q, among, limit)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.handle)
        .collect()
}

/// 25 people outside the set sort ahead of the one inside it, and the limit
/// is 20: the one inside is still found, and nobody outside is.
/// Kills: a store that filters after the limit (the one inside falls past
/// it); one that ignores `among`; one that reads an empty `among` as
/// "everyone".
async fn only_people_among_the_set_are_found_and_they_take_no_place(store: &dyn IdentityStore) {
    for i in 0..25 {
        person(store, &format!("{}", 100 + i), &format!("a{i:02}")).await;
    }
    let az = person(store, "200", "az").await;
    let among = vec![az.clone(), "p_nobody".to_string()];

    assert_eq!(handles(store, "github:a", &among, 20).await, ["github:az"]);
    let found = store.search("github:a", &among, 20).await.unwrap();
    assert_eq!(found[0].id, az);
    assert_eq!(found[0].identities.len(), 1, "{found:?}");
    assert_eq!(found[0].identities[0].handle, "az");
    assert!(handles(store, "github:a", &[], 20).await.is_empty());
    assert!(handles(store, "github:b", &among, 20).await.is_empty());
}

contract_test!(
    search_only_among,
    only_people_among_the_set_are_found_and_they_take_no_place
);

/// Each Principal's identities, by id, in one read; an id with none has no
/// entry. Kills: a batch read that drops all but one identity of a person,
/// mixes two people's, or answers for ids not asked about.
async fn identities_of_many_reads_each_persons_accounts(store: &dyn IdentityStore) {
    let ada = person(store, "1", "ada").await;
    store
        .link(
            &ada,
            &account("okta", "ada-sub", "ada@example.com"),
            2,
            &FoldedPasskey::Unproven,
        )
        .await
        .unwrap();
    let bob = person(store, "2", "bob").await;
    let _carol = person(store, "3", "carol").await;

    let got = store
        .identities_of_many(&[ada.clone(), bob.clone(), "p_nobody".into()])
        .await
        .unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    let providers: Vec<&str> = got[&ada].iter().map(|i| i.provider.as_str()).collect();
    assert_eq!(providers, ["github", "okta"]);
    assert_eq!(got[&bob].len(), 1);
    assert_eq!(got[&bob][0].handle, "bob");
    assert!(store.identities_of_many(&[]).await.unwrap().is_empty());
}

contract_test!(
    identities_of_many,
    identities_of_many_reads_each_persons_accounts
);

/// A Principal merged into another is never found, even when its id is in
/// the set. Kills: a search that drops the `merged_into IS NULL` filter now
/// that the set is checked.
#[tokio::test]
async fn a_merged_principal_is_not_found() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let ada = db
        .sign_in(
            &account("okta", "ada-sub", "ada@example.com"),
            "okta:ada",
            Placeholder::Never,
            1,
        )
        .await
        .unwrap()
        .id;
    let stray = person(&db, "1001", "ada-gh").await;
    db.link(
        &ada,
        &account("github", "1001", "ada-gh"),
        3,
        &FoldedPasskey::Unproven,
    )
    .await
    .unwrap();

    let among = vec![ada.clone(), stray];
    let found = db.search("github:ada", &among, 20).await.unwrap();
    assert!(found.is_empty(), "{found:?}");
    let found = db.search("ada", &among, 20).await.unwrap();
    let ids: Vec<&str> = found.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, [ada.as_str()], "the merge target only");
    tdb.cleanup().await;
}
