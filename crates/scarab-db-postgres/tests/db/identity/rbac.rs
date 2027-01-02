//! PG role-binding store (ADR-0049 C2) against *real* Postgres: native grants
//! are authoritative, imports only seed/refresh import-owned rows, a native
//! revoke is a tombstone imports cannot resurrect, and role resolution
//! applies Org→Project inheritance. Skips without `SCARAB_TEST_DATABASE_URL`.

use crate::common::{blocked_count, migrated_db};
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    Binding, BindingOrigin, RbacStore, Role, RoleChange, RoleChangeOutcome, RoleChanger, Scope,
};
use scarab_testkit::SeedRoles;

fn project(org: &str, name: &str) -> Scope {
    Scope::Project {
        org: org.into(),
        name: name.into(),
    }
}

fn binding(subject: &str, scope: Scope, role: Role) -> Binding {
    Binding {
        subject: subject.into(),
        scope,
        role,
    }
}

#[tokio::test]
async fn scoped_roles_inherit_and_origins_respect_authority() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    scarab_testkit::serve_org(&db, "acme").await;

    let app = project("acme", "app");
    let web = project("acme", "web");
    let foreign = project("evil", "app");

    // Org role inherits down to the org's projects — and no further.
    db.grant(
        &binding("alice", Scope::Org("acme".into()), Role::Member),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    assert_eq!(db.role_of("alice", &app).await.unwrap(), Some(Role::Member));
    assert_eq!(db.role_of("alice", &web).await.unwrap(), Some(Role::Member));
    assert_eq!(db.role_of("alice", &foreign).await.unwrap(), None);

    // A project grant maxes with the inherited org role.
    db.grant(
        &binding("alice", app.clone(), Role::Admin),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    assert_eq!(db.role_of("alice", &app).await.unwrap(), Some(Role::Admin));
    assert_eq!(db.role_of("alice", &web).await.unwrap(), Some(Role::Member));

    // Import seeds a fresh subject…
    db.grant(
        &binding("bob", app.clone(), Role::Member),
        BindingOrigin::Import,
    )
    .await
    .unwrap();
    assert_eq!(db.role_of("bob", &app).await.unwrap(), Some(Role::Member));
    // …and a re-sync refreshes import-owned rows…
    db.grant(
        &binding("bob", app.clone(), Role::Viewer),
        BindingOrigin::Import,
    )
    .await
    .unwrap();
    assert_eq!(db.role_of("bob", &app).await.unwrap(), Some(Role::Viewer));
    // …but NEVER clobbers a native grant.
    db.grant(
        &binding("bob", app.clone(), Role::Admin),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    db.grant(
        &binding("bob", app.clone(), Role::Viewer),
        BindingOrigin::Import,
    )
    .await
    .unwrap();
    assert_eq!(db.role_of("bob", &app).await.unwrap(), Some(Role::Admin));

    // A native revoke is a tombstone: the role is gone AND a later import
    // cannot resurrect it.
    db.revoke("bob", &app).await.unwrap();
    assert_eq!(db.role_of("bob", &app).await.unwrap(), None);
    db.grant(
        &binding("bob", app.clone(), Role::Member),
        BindingOrigin::Import,
    )
    .await
    .unwrap();
    assert_eq!(db.role_of("bob", &app).await.unwrap(), None);
    // A native grant clears the tombstone.
    db.grant(
        &binding("bob", app.clone(), Role::Viewer),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    assert_eq!(db.role_of("bob", &app).await.unwrap(), Some(Role::Viewer));

    // An import-owned row, so the listing has both origins to report.
    db.grant(
        &binding("carol", web.clone(), Role::Viewer),
        BindingOrigin::Import,
    )
    .await
    .unwrap();

    // bindings() lists live grants of the org (tombstones excluded), each
    // with the origin of its row.
    let listed = db.bindings("acme").await.unwrap();
    let subjects: Vec<(&str, Option<&str>)> = listed
        .iter()
        .map(|(b, _)| {
            (
                b.subject.as_str(),
                match &b.scope {
                    Scope::Org(_) => None,
                    Scope::Project { name, .. } => Some(name.as_str()),
                },
            )
        })
        .collect();
    assert!(subjects.contains(&("alice", None)));
    assert!(subjects.contains(&("alice", Some("app"))));
    assert!(subjects.contains(&("bob", Some("app"))));
    assert!(listed.iter().all(|(b, _)| b.scope.org() == "acme"));
    let origin_of = |subject: &str, project: &str| {
        listed
            .iter()
            .find(|(b, _)| {
                b.subject == subject
                    && matches!(&b.scope, Scope::Project { name, .. } if name == project)
            })
            .map(|(_, o)| *o)
    };
    assert_eq!(origin_of("bob", "app"), Some(BindingOrigin::Native));
    assert_eq!(origin_of("carol", "web"), Some(BindingOrigin::Import));

    tdb.cleanup().await;
}

/// ADR-0069 §5 re-sync, in SQL: seeds never clobber a native row; a prune
/// removes only this scope's import rows seeded through THIS provider — or
/// before provenance existed — that the listing no longer names; another
/// provider's import rows, other scopes, and native rows are untouched.
#[tokio::test]
async fn import_seeds_prune_only_what_this_provider_seeded_here() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    scarab_testkit::serve_org(&db, "acme").await;
    let app = project("acme", "app");
    let other = project("acme", "api");

    // State before the re-sync:
    // - `legacy`: an import row from before provenance (imported_via NULL);
    // - `native`: a native grant; `tomb`: a native revoke;
    // - `okta-only`: seeded through ANOTHER provider;
    // - `elsewhere`: this provider, but another project.
    sqlx::query(
        "INSERT INTO rbac_bindings (subject, org, project, role, origin)
         VALUES ('legacy', 'acme', 'app', 'member', 'import')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    db.grant(
        &binding("native", app.clone(), Role::Viewer),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    db.revoke("tomb", &app).await.unwrap();
    db.import_seeds(&app, "okta", &[("okta-only".into(), Role::Viewer)], false)
        .await
        .unwrap();
    db.import_seeds(
        &other,
        "github",
        &[("elsewhere".into(), Role::Admin)],
        false,
    )
    .await
    .unwrap();

    // The re-sync lists `stays`, plus `native` and `tomb` as admins.
    let pruned = db
        .import_seeds(
            &app,
            "github",
            &[
                ("stays".into(), Role::Member),
                ("native".into(), Role::Admin),
                ("tomb".into(), Role::Admin),
            ],
            true,
        )
        .await
        .unwrap();
    assert_eq!(pruned, 1, "only `legacy` goes");
    assert_eq!(db.role_of("legacy", &app).await.unwrap(), None);
    assert_eq!(db.role_of("stays", &app).await.unwrap(), Some(Role::Member));
    assert_eq!(
        db.role_of("native", &app).await.unwrap(),
        Some(Role::Viewer),
        "a native grant is never raised by an import"
    );
    assert_eq!(
        db.role_of("tomb", &app).await.unwrap(),
        None,
        "a native revoke is never resurrected"
    );
    assert_eq!(
        db.role_of("okta-only", &app).await.unwrap(),
        Some(Role::Viewer)
    );
    assert_eq!(
        db.role_of("elsewhere", &other).await.unwrap(),
        Some(Role::Admin)
    );

    // The next re-sync prunes `stays` once the forge drops it — its row now
    // carries this provider's provenance.
    let pruned = db.import_seeds(&app, "github", &[], true).await.unwrap();
    assert_eq!(pruned, 1);
    assert_eq!(db.role_of("stays", &app).await.unwrap(), None);
    tdb.cleanup().await;
}

/// ADR-0073's coarse role skip reads the highest role a subject holds
/// ANYWHERE: every Org and Project counts, a tombstone grants nothing.
#[tokio::test]
async fn max_role_is_the_highest_live_role_in_any_scope() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    scarab_testkit::serve_org(&db, "initech").await;

    assert_eq!(db.max_role("amy").await.unwrap(), None);
    db.grant(
        &binding("amy", Scope::Org("acme".into()), Role::Viewer),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    db.grant(
        &binding("amy", project("globex", "web"), Role::Admin),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    db.grant(
        &binding("amy", Scope::Org("initech".into()), Role::Member),
        BindingOrigin::Import,
    )
    .await
    .unwrap();
    // Text order would pick "viewer"; the role order picks Admin.
    assert_eq!(db.max_role("amy").await.unwrap(), Some(Role::Admin));

    db.revoke("amy", &project("globex", "web")).await.unwrap();
    assert_eq!(db.max_role("amy").await.unwrap(), Some(Role::Member));
    assert_eq!(db.max_role("bob").await.unwrap(), None);

    tdb.cleanup().await;
}

/// `acme`'s two Owners are revoked at the same moment, by each other and then
/// by the server's owner: one change goes through, and the other is decided
/// on what the first one left. A held row lock keeps both waiting; without
/// the Org's own lock each would have read both Owners by then, and both
/// would go through.
#[tokio::test]
async fn two_owners_revoked_at_once_leave_one() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = std::sync::Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    for (org, global, refused) in [
        ("acme", None, RoleChangeOutcome::NotAnAdmin),
        ("globex", Some(Role::Owner), RoleChangeOutcome::LastOwner),
    ] {
        let scope = Scope::Org(org.into());
        for owner in ["amy", "bob"] {
            db.grant(
                &binding(owner, scope.clone(), Role::Owner),
                BindingOrigin::Native,
            )
            .await
            .unwrap();
        }

        let mut holder = tdb.pool.begin().await.unwrap();
        sqlx::query("SELECT 1 FROM rbac_bindings WHERE org = $1 FOR UPDATE")
            .bind(org)
            .execute(&mut *holder)
            .await
            .unwrap();
        let revokes: Vec<_> = [("amy", "bob"), ("bob", "amy")]
            .into_iter()
            .map(|(by, subject)| {
                let db = db.clone();
                let change = RoleChange {
                    subject: subject.into(),
                    scope: scope.clone(),
                    to: None,
                    by: RoleChanger {
                        subject: by.into(),
                        global,
                        ceiling: None,
                        caller: "test".into(),
                    },
                    at: 1,
                };
                tokio::spawn(async move { db.change_role(&change).await.unwrap() })
            })
            .collect();
        let mut waiting = 0;
        for _ in 0..200 {
            waiting = blocked_count(&tdb.pool, "%").await;
            if waiting == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(waiting, 2, "{org}: both revokes wait on a lock");
        holder.commit().await.unwrap();

        let mut outcomes = Vec::new();
        for r in revokes {
            outcomes.push(r.await.unwrap());
        }
        assert!(
            outcomes.contains(&RoleChangeOutcome::Changed) && outcomes.contains(&refused),
            "{org}: {outcomes:?}"
        );
        assert_eq!(db.bindings(org).await.unwrap().len(), 1);
    }
    tdb.cleanup().await;
}

/// Migration 0093 made a placeholder Principal for a binding that named
/// nobody. One that is Owner of `acme` does not let its real Owner go: nobody
/// can sign in as it. Someone imported from the forge can sign in, so they
/// count before they have.
#[tokio::test]
async fn an_owner_nobody_can_sign_in_as_is_not_another_owner() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let acme = Scope::Org("acme".into());
    let placeholder: String = sqlx::query_scalar(
        "INSERT INTO principals (handle, created_at, legacy_placeholder)
         VALUES ('gone', 1, TRUE) RETURNING id",
    )
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    for owner in ["amy", placeholder.as_str()] {
        db.grant(
            &binding(owner, acme.clone(), Role::Owner),
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    }
    let amy_leaves = RoleChange {
        subject: "amy".into(),
        scope: acme.clone(),
        to: None,
        by: RoleChanger {
            subject: "amy".into(),
            global: None,
            ceiling: None,
            caller: "test".into(),
        },
        at: 1,
    };
    assert_eq!(
        db.change_role(&amy_leaves).await.unwrap(),
        RoleChangeOutcome::LastOwner
    );

    sqlx::query(
        "INSERT INTO principal_identities
             (provider, external_id, principal_id, handle, email_verified, linked_at)
         VALUES ('github', '7', $1, 'gone', FALSE, 1)",
    )
    .bind(&placeholder)
    .execute(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        db.change_role(&amy_leaves).await.unwrap(),
        RoleChangeOutcome::Changed
    );
    tdb.cleanup().await;
}
