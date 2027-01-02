//! A role on all orgs (ADR-0111 §2), as [`RbacStore`] reads it: fake/real
//! parity. Written once and run against the in-memory store the server tests
//! use and the Postgres adapter (skipping when `SCARAB_TEST_DATABASE_URL` is
//! unset; CI sets it).
//!
//! The server knows the orgs acme and beta; globex is a name nobody added, and
//! `_forge` one of Scarab's own.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    AllOrgsRole, Binding, BindingOrigin, RbacStore, Role, RoleChange, RoleChangeOutcome,
    RoleChanger, Scope,
};
use scarab_testkit::{InMemoryRbac, SeedRoles};
use Role::{Admin, Member, Viewer};

const PEOPLE: [&str; 7] = ["nobody", "orla", "rita", "gone", "vera", "dana", "both"];

#[tokio::test]
async fn in_memory() {
    let rbac = InMemoryRbac::new();
    for org in ["acme", "beta", "_forge"] {
        rbac.know_org(org);
    }
    a_role_on_all_orgs_counts_in_the_orgs_there_are(&rbac).await;
}

#[tokio::test]
async fn postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    sqlx::query("INSERT INTO orgs (name) VALUES ('acme'), ('beta'), ('_forge')")
        .execute(&tdb.pool)
        .await
        .unwrap();
    for who in PEOPLE {
        sqlx::query(
            "INSERT INTO principals (id, handle, created_at, claimed_at) VALUES ($1, $1, 0, 1)",
        )
        .bind(who)
        .execute(&tdb.pool)
        .await
        .unwrap();
    }
    a_role_on_all_orgs_counts_in_the_orgs_there_are(&db).await;
    tdb.cleanup().await;
}

fn org(name: &str) -> Scope {
    Scope::Org(name.into())
}

fn web() -> Scope {
    Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    }
}

/// What is expected of one person.
struct Reads {
    who: &'static str,
    /// The role that counts in acme, and the one given there.
    acme: [Option<Role>; 2],
    /// The same in acme's repository `web`.
    web: [Option<Role>; 2],
    beta: Option<Role>,
    highest: Option<Role>,
    orgs: &'static [&'static str],
}

/// Kills: the role counted in an org that does not exist or in Scarab's own
/// names; a revoke in one org that ends it there; the live and the given role
/// mixed up; and a read that leaves it out (the highest role decides who is
/// asked for a passkey, the orgs decide whose passkeys an org's Owner resets).
async fn a_role_on_all_orgs_counts_in_the_orgs_there_are(rbac: &dyn RbacStore) {
    for (subject, scope) in [
        ("orla", org("acme")),
        ("rita", web()),
        ("gone", org("acme")),
        ("both", org("acme")),
    ] {
        let given = Binding {
            subject: subject.into(),
            scope,
            role: Member,
        };
        rbac.grant(&given, BindingOrigin::Native).await.unwrap();
    }
    rbac.revoke("gone", &org("acme")).await.unwrap();
    rbac.revoke("dana", &org("acme")).await.unwrap();
    let on_all_orgs = |subject: &str, role| AllOrgsRole {
        subject: subject.into(),
        role,
        granted_by: "root".into(),
        granted_at: 1,
    };
    for (who, role) in [("vera", Viewer), ("dana", Admin), ("both", Viewer)] {
        let grant = on_all_orgs(who, role);
        assert!(rbac.grant_all_orgs_role(&grant).await.unwrap(), "{who}");
        assert!(!rbac.grant_all_orgs_role(&grant).await.unwrap(), "{who}");
    }
    for role in [Member, Role::Owner] {
        let refused = rbac.grant_all_orgs_role(&on_all_orgs("vera", role)).await;
        assert!(refused.is_err(), "{role:?} is no role to hold on all orgs");
    }

    let (member, viewer, admin) = (Some(Member), Some(Viewer), Some(Admin));
    for r in [
        Reads {
            who: "nobody",
            acme: [None, None],
            web: [None, None],
            beta: None,
            highest: None,
            orgs: &[],
        },
        Reads {
            who: "orla",
            acme: [member, member],
            web: [member, member],
            beta: None,
            highest: member,
            orgs: &["acme"],
        },
        Reads {
            who: "rita",
            acme: [None, None],
            web: [member, member],
            beta: None,
            highest: member,
            orgs: &["acme"],
        },
        Reads {
            who: "gone",
            acme: [None, None],
            web: [None, None],
            beta: None,
            highest: None,
            orgs: &[],
        },
        Reads {
            who: "vera",
            acme: [viewer, None],
            web: [viewer, None],
            beta: viewer,
            highest: viewer,
            orgs: &["acme", "beta"],
        },
        Reads {
            who: "dana",
            acme: [admin, None],
            web: [admin, None],
            beta: admin,
            highest: admin,
            orgs: &["acme", "beta"],
        },
        Reads {
            who: "both",
            acme: [member, member],
            web: [member, member],
            beta: viewer,
            highest: member,
            orgs: &["acme", "beta"],
        },
    ] {
        let who = r.who;
        for (scope, [live, given]) in [(org("acme"), r.acme), (web(), r.web)] {
            assert_eq!(rbac.role_of(who, &scope).await.unwrap(), live, "{who}");
            let found = rbac.given_role_of(who, &scope).await.unwrap();
            assert_eq!(found, given, "{who}: given in {scope:?}");
        }
        assert_eq!(rbac.role_of(who, &org("beta")).await.unwrap(), r.beta);
        for no_org in ["globex", "_forge"] {
            let found = rbac.role_of(who, &org(no_org)).await.unwrap();
            assert_eq!(found, None, "{who} in {no_org}");
        }
        assert_eq!(rbac.max_role(who).await.unwrap(), r.highest, "{who}");
        assert_eq!(rbac.orgs_of(who).await.unwrap(), r.orgs, "{who}");
        let mut of: Vec<_> = rbac.bindings_of(who).await.unwrap();
        of.retain(|b| b.scope != org("acme") && b.scope != web());
        let elsewhere: Vec<_> = of.into_iter().map(|b| (b.scope, b.role)).collect();
        let in_beta: Vec<_> = r.beta.map(|role| (org("beta"), role)).into_iter().collect();
        assert_eq!(elsewhere, in_beta, "{who}: outside acme");
    }
    let mut listed: Vec<String> = rbac
        .bindings("acme")
        .await
        .unwrap()
        .into_iter()
        .map(|(b, _)| b.subject)
        .collect();
    listed.sort();
    assert_eq!(listed, ["both", "orla", "rita"], "the roles given in acme");

    an_admin_through_it_gives_themselves_no_role(rbac).await;

    assert!(rbac.revoke_all_orgs_role("dana").await.unwrap());
    assert!(!rbac.revoke_all_orgs_role("dana").await.unwrap());
    assert_eq!(rbac.role_of("dana", &org("acme")).await.unwrap(), None);
    assert_eq!(rbac.max_role("dana").await.unwrap(), None);
}

/// Dana administers acme through her role on all orgs alone.
/// Kills: a role in acme that she gave herself and that outlives the one it
/// came from.
async fn an_admin_through_it_gives_themselves_no_role(rbac: &dyn RbacStore) {
    for (subject, outcome) in [
        ("dana", RoleChangeOutcome::OwnRoleThroughAllOrgs),
        ("nobody", RoleChangeOutcome::Changed),
    ] {
        let change = RoleChange {
            subject: subject.into(),
            scope: org("acme"),
            to: Some(Viewer),
            by: RoleChanger {
                subject: "dana".into(),
                global: None,
                ceiling: None,
                caller: "test".into(),
            },
            at: 1,
        };
        assert_eq!(rbac.change_role(&change).await.unwrap(), outcome);
    }
    assert_eq!(
        rbac.given_role_of("dana", &org("acme")).await.unwrap(),
        None
    );
}
