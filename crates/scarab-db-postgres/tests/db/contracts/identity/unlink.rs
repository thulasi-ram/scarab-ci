//! Unlinking a sign-in account (ADR-0069 §6, issue 308): fake/real parity.
//! Each contract is written once over `IdentityStore` and runs against the
//! in-memory store the server tests use (`scarab_testkit::InMemoryIdentities`,
//! unconditional) and the Postgres adapter (skipping when
//! `SCARAB_TEST_DATABASE_URL` is unset; CI sets it).
//!
//! What both must agree on: an unlink leaves the person at least one
//! identity on a provider in `keep_one_of` (the providers people sign in
//! with). An identity on a link-only provider, or on one no longer
//! configured, does not count. A committed unlink drops the role bindings
//! imported through the account; a refused one keeps them. The in-memory
//! store is built over an in-memory role store for that, as Postgres keeps
//! both in one database.

use std::sync::Arc;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    Binding, BindingOrigin, FoldedPasskey, IdentityError, IdentityStore, LinkOutcome, Placeholder,
    ProviderIdentity, RbacStore, Role, Scope,
};
use scarab_testkit::{InMemoryIdentities, InMemoryRbac, SeedRoles};

macro_rules! contract_test {
    ($name:ident, $contract:ident) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn in_memory() {
                let rbac = Arc::new(InMemoryRbac::new());
                let store = InMemoryIdentities::with_rbac(rbac.clone());
                $contract(&store, rbac.as_ref()).await;
            }

            #[tokio::test]
            async fn postgres() {
                let Some(tdb) = migrated_db().await else {
                    eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
                    return;
                };
                let db = PostgresDb::with_pool(tdb.pool.clone());
                db.migrate().await.unwrap();
                scarab_testkit::serve_org(&db, "acme").await;
                $contract(&db, &db).await;
                tdb.cleanup().await;
            }
        }
    };
}

fn account(provider: &str, external_id: &str) -> ProviderIdentity {
    ProviderIdentity {
        provider: provider.into(),
        external_id: external_id.into(),
        handle: format!("ada-{provider}"),
        email: None,
        email_verified: false,
        display_name: None,
    }
}

/// A Principal signed in with `first` and holding an account on each of
/// `linked` too.
async fn person(store: &dyn IdentityStore, first: &str, linked: &[&str]) -> String {
    let id = store
        .sign_in(&account(first, "1"), "ada", Placeholder::Never, 1)
        .await
        .unwrap()
        .id;
    for p in linked {
        let outcome = store
            .link(&id, &account(p, "1"), 2, &FoldedPasskey::Unproven)
            .await
            .unwrap();
        assert!(matches!(outcome, LinkOutcome::Attached), "{outcome:?}");
    }
    id
}

async fn providers_of(store: &dyn IdentityStore, id: &str) -> Vec<String> {
    let mut held: Vec<String> = store
        .identities_of(id)
        .await
        .unwrap()
        .into_iter()
        .map(|i| i.provider)
        .collect();
    held.sort();
    held
}

fn refused(r: Result<(), IdentityError>, needle: &str) {
    match r {
        Err(IdentityError::Conflict(why)) => assert!(why.contains(needle), "{why}"),
        other => panic!("want a Conflict naming `{needle}`, got {other:?}"),
    }
}

/// Okta signs people in; GitHub is link-only. Kills: a store that counts
/// any second identity as a way in (the pre-308 rule); one that ignores
/// `keep_one_of` when the account being removed is the link-only one; one
/// that removes the row before deciding.
async fn a_link_only_account_does_not_count_as_a_way_in(
    store: &dyn IdentityStore,
    _rbac: &dyn RbacStore,
) {
    let ada = person(store, "okta", &["github"]).await;
    let keep = ["okta"];
    refused(
        store.unlink(&ada, "gitlab", &keep).await,
        "no gitlab account",
    );
    refused(
        store.unlink(&ada, "okta", &keep).await,
        "only way to sign in",
    );
    assert_eq!(providers_of(store, &ada).await, ["github", "okta"]);

    store.unlink(&ada, "github", &keep).await.unwrap();
    assert_eq!(providers_of(store, &ada).await, ["okta"]);
    refused(
        store.unlink(&ada, "okta", &keep).await,
        "only way to sign in",
    );
}

/// An account on a provider no longer configured does not count either,
/// and with two sign-in providers either one may go. Kills: a rule that
/// counts any identity not in a link-only list.
async fn an_unconfigured_providers_account_does_not_count(
    store: &dyn IdentityStore,
    _rbac: &dyn RbacStore,
) {
    let ada = person(store, "okta", &["retired"]).await;
    refused(
        store.unlink(&ada, "okta", &["okta"]).await,
        "only way to sign in",
    );
    store.unlink(&ada, "retired", &["okta"]).await.unwrap();

    let bob = store
        .sign_in(&account("okta", "2"), "bob", Placeholder::Never, 1)
        .await
        .unwrap()
        .id;
    store
        .link(&bob, &account("github", "2"), 2, &FoldedPasskey::Unproven)
        .await
        .unwrap();
    store
        .unlink(&bob, "okta", &["okta", "github"])
        .await
        .unwrap();
    assert_eq!(providers_of(store, &bob).await, ["github"]);
}

contract_test!(
    link_only_does_not_count,
    a_link_only_account_does_not_count_as_a_way_in
);
contract_test!(
    unconfigured_does_not_count,
    an_unconfigured_providers_account_does_not_count
);

fn acme() -> Scope {
    Scope::Org("acme".into())
}

fn web() -> Scope {
    Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    }
}

fn docs() -> Scope {
    Scope::Project {
        org: "acme".into(),
        name: "docs".into(),
    }
}

fn api() -> Scope {
    Scope::Project {
        org: "acme".into(),
        name: "api".into(),
    }
}

/// Ada signs in with Okta and holds Forgejo and GitHub accounts. She holds
/// a native org role, a role imported through her Forgejo account and one
/// imported through her GitHub account. An unlink the store refuses (her
/// last way in) keeps the Forgejo import; the committed unlink of Forgejo
/// drops it and keeps the native role and the GitHub import.
/// A Forgejo import keyed by her handle (written before ADR-0080) goes too.
/// Kills: a store that drops the imports before deciding (the race the
/// handler's pre-check left open); one that drops them outside the
/// unlink's transaction and so not at all when the caller forgets; one that
/// drops native rows or another provider's imports; one that matches the
/// id only.
async fn an_unlink_drops_only_the_roles_imported_through_the_account(
    store: &dyn IdentityStore,
    rbac: &dyn RbacStore,
) {
    let ada = person(store, "okta", &["forgejo", "github"]).await;
    rbac.grant(
        &Binding {
            subject: ada.clone(),
            scope: acme(),
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    rbac.import_seeds(&web(), "forgejo", &[(ada.clone(), Role::Admin)], false)
        .await
        .unwrap();
    rbac.import_seeds(&api(), "github", &[(ada.clone(), Role::Member)], false)
        .await
        .unwrap();
    // A row written before ADR-0080 is keyed by the handle.
    let handle = store.principal(&ada).await.unwrap().unwrap().handle;
    rbac.import_seeds(&docs(), "forgejo", &[(handle.clone(), Role::Admin)], false)
        .await
        .unwrap();

    // Forgejo and GitHub are link-only here: Okta is the only way in.
    refused(
        store.unlink(&ada, "okta", &["okta"]).await,
        "only way to sign in",
    );
    // Refused by the same rule: with no sign-in provider configured, no
    // unlink can leave a way in.
    refused(store.unlink(&ada, "forgejo", &[]).await, "sign in");
    assert_eq!(rbac.role_of(&ada, &web()).await.unwrap(), Some(Role::Admin));
    assert_eq!(
        rbac.role_of(&handle, &docs()).await.unwrap(),
        Some(Role::Admin)
    );

    store.unlink(&ada, "forgejo", &["okta"]).await.unwrap();
    assert_eq!(
        rbac.role_of(&handle, &docs()).await.unwrap(),
        None,
        "the import keyed by the handle goes too"
    );
    assert_eq!(
        rbac.role_of(&ada, &web()).await.unwrap(),
        Some(Role::Viewer),
        "the Forgejo import is gone; the native org role still reaches web"
    );
    assert_eq!(
        rbac.role_of(&ada, &api()).await.unwrap(),
        Some(Role::Member)
    );
    let mut held: Vec<(String, BindingOrigin)> = rbac
        .bindings("acme")
        .await
        .unwrap()
        .into_iter()
        .map(|(b, origin)| {
            let scope = match b.scope {
                Scope::Org(_) => String::new(),
                Scope::Project { name, .. } => name,
            };
            (scope, origin)
        })
        .collect();
    held.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        held,
        vec![
            (String::new(), BindingOrigin::Native),
            ("api".to_string(), BindingOrigin::Import),
        ]
    );
}

contract_test!(
    unlink_drops_its_imports,
    an_unlink_drops_only_the_roles_imported_through_the_account
);
