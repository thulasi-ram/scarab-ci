//! `RbacStore::change_role` (git-bug 7637936): fake/real parity. Written once
//! and run against the in-memory store the server tests use
//! (`scarab_testkit::InMemoryRbac`) and the Postgres adapter (skipping when
//! `SCARAB_TEST_DATABASE_URL` is unset; CI sets it).
//!
//! What both must agree on: the role whoever asks acts with is made of their
//! bindings in the scope, an Org's inherited, their global role and their
//! token's ceiling; nobody grants, changes or revokes a role above it; an Org
//! keeps its last Owner; a Project is named ignoring case; and a refused
//! change writes nothing.

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    Binding, BindingOrigin, RbacStore, Role, RoleChange, RoleChangeOutcome, RoleChanger, Scope,
};
use scarab_testkit::{InMemoryRbac, SeedRoles};
use RoleChangeOutcome::{Changed, GrantsHigherRole, HoldsHigherRole, LastOwner, NotAnAdmin};

#[tokio::test]
async fn in_memory() {
    a_role_change_is_decided_on_the_stored_roles(&InMemoryRbac::new()).await;
}

#[tokio::test]
async fn postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    a_role_change_is_decided_on_the_stored_roles(&db).await;
    tdb.cleanup().await;
}

fn acme() -> Scope {
    Scope::Org("acme".into())
}

fn project(name: &str) -> Scope {
    Scope::Project {
        org: "acme".into(),
        name: name.into(),
    }
}

/// `subject`, signed in with no global role and no token.
fn person(subject: &str) -> RoleChanger {
    RoleChanger {
        subject: subject.into(),
        global: None,
        ceiling: None,
        caller: "test".into(),
    }
}

/// eve is acme's Owner, amy its Admin, max a Member, and pia Owner of the
/// Project `Web-API`.
async fn a_role_change_is_decided_on_the_stored_roles(rbac: &dyn RbacStore) {
    for (subject, scope, role) in [
        ("eve", acme(), Role::Owner),
        ("amy", acme(), Role::Admin),
        ("max", acme(), Role::Member),
        ("pia", project("Web-API"), Role::Owner),
    ] {
        let seed = Binding {
            subject: subject.into(),
            scope,
            role,
        };
        rbac.grant(&seed, BindingOrigin::Native).await.unwrap();
    }
    let root = RoleChanger {
        global: Some(Role::Owner),
        ..person("root")
    };
    let eves_admin_token = RoleChanger {
        ceiling: Some(Role::Admin),
        ..person("eve")
    };
    let own = Role::Admin;
    let held = Role::Owner;

    let refused = [
        ("no role", person("zoe"), "max", acme(), None, NotAnAdmin),
        (
            "a Member",
            person("max"),
            "zoe",
            acme(),
            Some(Role::Viewer),
            NotAnAdmin,
        ),
        (
            "an Owner of one Project",
            person("pia"),
            "max",
            acme(),
            None,
            NotAnAdmin,
        ),
        (
            "an Admin makes an Owner",
            person("amy"),
            "amy",
            acme(),
            Some(Role::Owner),
            GrantsHigherRole { own },
        ),
        (
            "an Admin lowers an Owner",
            person("amy"),
            "eve",
            acme(),
            Some(Role::Viewer),
            HoldsHigherRole { own, held },
        ),
        (
            "an Admin revokes an Owner",
            person("amy"),
            "eve",
            acme(),
            None,
            HoldsHigherRole { own, held },
        ),
        (
            "a Project in another case",
            person("amy"),
            "pia",
            project("web-api"),
            None,
            HoldsHigherRole { own, held },
        ),
        (
            "an Owner's Admin token",
            eves_admin_token,
            "max",
            acme(),
            Some(Role::Owner),
            GrantsHigherRole { own },
        ),
        (
            "the last Owner leaves",
            person("eve"),
            "eve",
            acme(),
            None,
            LastOwner,
        ),
        (
            "the last Owner is lowered",
            root.clone(),
            "eve",
            acme(),
            Some(Role::Admin),
            LastOwner,
        ),
    ];
    for (what, by, subject, scope, to, outcome) in refused {
        let before = rbac.role_of(subject, &scope).await.unwrap();
        let change = RoleChange {
            subject: subject.into(),
            scope: scope.clone(),
            to,
            by,
            at: 1,
        };
        assert_eq!(rbac.change_role(&change).await.unwrap(), outcome, "{what}");
        assert_eq!(
            rbac.role_of(subject, &scope).await.unwrap(),
            before,
            "{what}"
        );
    }

    // In order: each is decided on what the one before it left.
    let made = [
        (
            "an Admin's Org role reaches a Project",
            person("amy"),
            "max",
            project("web-api"),
            Some(Role::Admin),
        ),
        (
            "the server's owner makes a second Owner",
            root,
            "amy",
            acme(),
            Some(Role::Owner),
        ),
        (
            "so the first one may leave",
            person("eve"),
            "eve",
            acme(),
            None,
        ),
        (
            "and the new one may revoke a Project's Owner",
            person("amy"),
            "pia",
            project("web-api"),
            None,
        ),
    ];
    for (what, by, subject, scope, to) in made {
        let change = RoleChange {
            subject: subject.into(),
            scope: scope.clone(),
            to,
            by,
            at: 1,
        };
        assert_eq!(rbac.change_role(&change).await.unwrap(), Changed, "{what}");
        assert_eq!(rbac.role_of(subject, &scope).await.unwrap(), to, "{what}");
    }
}
