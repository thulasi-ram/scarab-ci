//! Who opened which org (migration 0142): fake/real parity. Each contract is
//! written once over `IdentityStore` and runs against the in-memory store the
//! server tests use (`scarab_testkit::InMemoryIdentities`, unconditional) and
//! the Postgres adapter (skipping when `SCARAB_TEST_DATABASE_URL` is unset;
//! CI sets it). A merge is Postgres-only: the in-memory store refuses one.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    IdentityStore, OrgVisit, Placeholder, ProviderIdentity, ORG_VISIT_RETENTION_MS,
};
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

fn github(external_id: &str, handle: &str) -> ProviderIdentity {
    ProviderIdentity {
        provider: "github".into(),
        external_id: external_id.into(),
        handle: handle.into(),
        email: None,
        email_verified: false,
        display_name: None,
    }
}

/// A signed-in Principal's id.
async fn person(store: &dyn IdentityStore, external_id: &str, handle: &str) -> String {
    store
        .sign_in(
            &github(external_id, handle),
            &format!("github:{handle}"),
            Placeholder::Never,
            1,
        )
        .await
        .unwrap()
        .id
}

/// `(principal, first, last)` of `org`'s visits since `since`, by principal.
async fn visits(store: &dyn IdentityStore, org: &str, since: i64) -> Vec<(String, i64, i64)> {
    let mut out: Vec<_> = store
        .org_visits(org, since)
        .await
        .unwrap()
        .into_iter()
        .map(
            |OrgVisit {
                 principal,
                 first_seen_at,
                 last_seen_at,
             }| { (principal, first_seen_at, last_seen_at) },
        )
        .collect();
    out.sort();
    out
}

/// The first visit is kept and the latest only moves forward; another org's
/// list is untouched. Kills: an upsert that overwrites the first visit, or
/// moves the latest back when an older write lands after a newer one.
async fn an_upsert_keeps_the_first_and_the_latest(store: &dyn IdentityStore) {
    let ada = person(store, "11", "ada").await;
    for at in [100, 300, 200] {
        store.record_org_visit("acme", &ada, at).await.unwrap();
    }
    assert_eq!(visits(store, "acme", 0).await, vec![(ada, 100, 300)]);
    assert!(visits(store, "globex", 0).await.is_empty());
}

/// Only visits whose latest time is at or after the cutoff are read.
/// Kills: a cutoff on the first visit, or an exclusive bound.
async fn the_cutoff_leaves_out_older_visits(store: &dyn IdentityStore) {
    let ada = person(store, "11", "ada").await;
    let bob = person(store, "12", "bob").await;
    store.record_org_visit("acme", &ada, 100).await.unwrap();
    store.record_org_visit("acme", &bob, 50).await.unwrap();
    store.record_org_visit("acme", &bob, 500).await.unwrap();

    assert_eq!(
        visits(store, "acme", 200).await,
        vec![(bob.clone(), 50, 500)]
    );
    assert_eq!(visits(store, "acme", 500).await, vec![(bob, 50, 500)]);
    assert_eq!(visits(store, "acme", 0).await.len(), 2);
}

/// A write deletes the org's rows last seen more than 90 days before it,
/// and only that org's: a row exactly 90 days old stays.
/// Kills: no retention; a delete across every org; an off-by-one that
/// deletes a row on the boundary.
async fn a_write_deletes_the_orgs_visits_older_than_90_days(store: &dyn IdentityStore) {
    let ada = person(store, "11", "ada").await;
    let bob = person(store, "12", "bob").await;
    let cy = person(store, "13", "cy").await;
    store.record_org_visit("acme", &ada, 100).await.unwrap();
    store.record_org_visit("acme", &cy, 101).await.unwrap();
    store.record_org_visit("globex", &ada, 100).await.unwrap();

    let later = 101 + ORG_VISIT_RETENTION_MS;
    store.record_org_visit("acme", &bob, later).await.unwrap();
    assert_eq!(visits(store, "acme", i64::MIN).await, {
        let mut want = vec![(bob, later, later), (cy, 101, 101)];
        want.sort();
        want
    });
    assert_eq!(
        visits(store, "globex", i64::MIN).await,
        vec![(ada, 100, 100)]
    );
}

contract_test!(
    upsert_keeps_first_and_latest,
    an_upsert_keeps_the_first_and_the_latest
);
contract_test!(
    cutoff_leaves_out_older_visits,
    the_cutoff_leaves_out_older_visits
);
contract_test!(
    write_deletes_visits_older_than_90_days,
    a_write_deletes_the_orgs_visits_older_than_90_days
);

/// A merge moves the folded Principal's visits to the one it folds into,
/// keeping the earlier first visit and the later last one, and a visit
/// recorded for the folded Principal afterwards is not read.
/// Kills: a merge that leaves the rows on the merged-away id, which the
/// listing hides; one that overwrites instead of LEAST/GREATEST; a listing
/// that reads merged Principals.
#[tokio::test]
async fn a_merge_moves_the_visits_and_hides_the_merged_principal() {
    use scarab_identity::{FoldedPasskey, LinkOutcome};
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let okta = ProviderIdentity {
        provider: "okta".into(),
        ..github("00u-ada", "ada@example.com")
    };
    let ada = db
        .sign_in(&okta, "okta:ada@example.com", Placeholder::Never, 1)
        .await
        .unwrap()
        .id;
    let stray = person(&db, "1001", "ada-gh").await;
    db.record_org_visit("acme", &ada, 100).await.unwrap();
    db.record_org_visit("acme", &ada, 300).await.unwrap();
    db.record_org_visit("acme", &stray, 50).await.unwrap();
    db.record_org_visit("acme", &stray, 400).await.unwrap();
    db.record_org_visit("globex", &stray, 10).await.unwrap();

    let outcome = db
        .link(&ada, &github("1001", "ada-gh"), 3, &FoldedPasskey::Unproven)
        .await
        .unwrap();
    assert!(matches!(outcome, LinkOutcome::Merged { .. }), "{outcome:?}");
    assert_eq!(visits(&db, "acme", 0).await, vec![(ada.clone(), 50, 400)]);
    assert_eq!(visits(&db, "globex", 0).await, vec![(ada, 10, 10)]);

    db.record_org_visit("initech", &stray, 600).await.unwrap();
    assert!(visits(&db, "initech", 0).await.is_empty());
    tdb.cleanup().await;
}
