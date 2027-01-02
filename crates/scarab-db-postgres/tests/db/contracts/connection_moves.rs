//! A Project's move to another connection of its Org as a Repair, on
//! Postgres (git-bug ea2fa30): the stored facts are applied under the locks
//! of the Org, both connections and the binding, or refused with nothing
//! written. Seeded: Org `acme`; A = `gh-1` on the server's App,
//! installation 1; B = `gh-2` on App 42 of `acme`, installation 2; both
//! serve account 7; `acme/app` bound through A, recording id 11.

use std::sync::Arc;

use crate::common::{blocked_count, migrated_db, wait_until_blocked, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_forge::{
    github_app_credential_ref, ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind,
    GithubAppStore, RegisteredGithubApp, RepoRef,
};
use scarab_identity::SecurityEvent;
use scarab_project::repair::{
    ClearedBecause, ConnectionMove, DiagnosisFacts, DiagnosisState, DiagnosisStore, Noted,
    RepairHow, RepairRefused, RepositoryRecreated,
};

fn app() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

fn moved(account: u64) -> DiagnosisFacts {
    DiagnosisFacts::ConnectionMove(ConnectionMove {
        owner: "acme".into(),
        name: "app".into(),
        from_connection_id: "gh-1".into(),
        to_connection_id: "gh-2".into(),
        forge_repo_id: 11,
        account_id: account,
        account_login: Some("acme".into()),
        to_installation_id: Some(2),
        to_github_app_id: Some(42),
    })
}

fn event() -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: format!("ev-{}", uuid_like()),
        org: None,
        at: 5,
        kind: "repair.applied".into(),
        subject: "p_admin".into(),
        caller: "session:cookie".into(),
        op: Some("diagnosis.repair".into()),
        target: Some("acme/app id 11: gh-1 -> gh-2".into()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: serde_json::json!({}),
    }
}

fn uuid_like() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    N.fetch_add(1, Ordering::SeqCst).to_string()
}

fn admin() -> RepairHow {
    RepairHow {
        by: "p_admin".into(),
        confirmed_on_forge: true,
        owner_unchecked: false,
        hook_ready: false,
    }
}

fn github(id: &str, credential_ref: &str, installation: u64) -> ForgeConnection {
    ForgeConnection {
        id: id.into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: credential_ref.into(),
        org: Some("acme".into()),
        installation_id: Some(installation),
        account_id: None,
        account_login: None,
    }
}

async fn seeded() -> (TestDb, Arc<PostgresDb>) {
    let tdb = migrated_db().await.expect("SCARAB_TEST_DATABASE_URL");
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    db.insert_github_app(&RegisteredGithubApp {
        app_id: 42,
        org: "acme".into(),
        slug: "acme-ci".into(),
        name: "Acme CI".into(),
        owner_login: "acme".into(),
        owner_id: 7,
        html_url: "https://github.com/apps/acme-ci".into(),
        key_version: 1,
        previous_hook_secret_until: None,
        hook_confirmed: true,
        registered_by: "alice".into(),
        registered_at: 1,
        key_replaced_at: None,
    })
    .await
    .unwrap();
    db.put_connection(&github("gh-1", "github-app", 1))
        .await
        .unwrap();
    db.put_connection(&github("gh-2", &github_app_credential_ref(42), 2))
        .await
        .unwrap();
    for id in ["gh-1", "gh-2"] {
        db.set_connection_account(id, Some(7), "acme")
            .await
            .unwrap();
    }
    db.upsert_repo_binding("gh-1", &app(), "acme", "app")
        .await
        .unwrap();
    db.record_repo_forge_id("gh-1", &app(), 11, ForgeIdRead::AtStart)
        .await
        .unwrap();
    (tdb, db)
}

async fn opened(db: &PostgresDb, facts: &DiagnosisFacts, at: i64) -> String {
    match db.note(facts, at).await.unwrap() {
        Noted::Opened(id) => id,
        other => panic!("expected a new Diagnosis, got {other:?}"),
    }
}

async fn events(tdb: &TestDb) -> Vec<serde_json::Value> {
    sqlx::query_scalar("SELECT detail FROM org_security_events WHERE kind = 'repair.applied'")
        .fetch_all(&tdb.pool)
        .await
        .unwrap()
}

/// The binding's connection and id.
async fn bound(db: &PostgresDb) -> (String, Option<u64>) {
    let r = db.resolve(&app()).await.unwrap().unwrap();
    (r.connection.id, r.forge_repo_id)
}

/// A move applies the stored facts with its record: the binding is on B
/// with the same id, read by an admin, its hook and unreachable mark gone;
/// the Diagnosis is repaired.
#[tokio::test]
async fn a_move_binds_the_project_through_the_new_connection_with_its_record() {
    let (tdb, db) = seeded().await;
    sqlx::query("UPDATE forge_repos SET hook = 'own', unreachable_since = 3")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let id = opened(&db, &moved(7), 1).await;
    let done = db.apply(&id, &admin(), &event(), 5).await.unwrap().unwrap();
    assert_eq!(done.state, DiagnosisState::Repaired);
    let r = db.resolve(&app()).await.unwrap().unwrap();
    assert_eq!(
        (
            r.connection.id.as_str(),
            r.forge_repo_id,
            r.forge_repo_id_by_admin,
            r.forge_repo_id_unproven,
            r.reach_unproven_from.as_deref(),
            r.unreachable_since,
        ),
        ("gh-2", Some(11), true, false, None, None)
    );
    let hook: Option<String> = sqlx::query_scalar("SELECT hook FROM forge_repos")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(hook, None, "A's hook is not B's");
    let recorded = events(&tdb).await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["reach_unproven"], false);
    assert_eq!(recorded[0]["facts"]["from_connection_id"], "gh-1");
    assert_eq!(recorded[0]["facts"]["to_connection_id"], "gh-2");
    tdb.cleanup().await;
}

/// Each fact a move rests on, changed through the store after it was
/// noted, refuses the Repair with nothing written and no record.
#[tokio::test]
async fn a_move_whose_facts_changed_is_refused_with_nothing_written() {
    let changes = [
        ("B assigned to another Org", ClearedBecause::ConditionGone),
        ("B serves another account", ClearedBecause::ConditionGone),
        ("B on another App", ClearedBecause::ConditionGone),
        ("B deleted", ClearedBecause::ConditionGone),
        ("the Project disabled", ClearedBecause::ProjectDisabled),
    ];
    for (what, why) in changes {
        let (tdb, db) = seeded().await;
        let id = opened(&db, &moved(7), 1).await;
        match what {
            "B assigned to another Org" => {
                db.assign_connection_org(
                    "gh-2",
                    "globex",
                    scarab_forge::ConnectionChange { by: "test", at: 0 },
                    &|_| None,
                )
                .await
                .unwrap()
                .unwrap();
            }
            "B serves another account" => db
                .set_connection_account("gh-2", Some(8), "other")
                .await
                .unwrap(),
            "B on another App" => db
                .set_connection_github_app("gh-2", None, "github-app")
                .await
                .unwrap(),
            "B deleted" => db
                .delete_connection("gh-2", scarab_forge::ConnectionChange { by: "test", at: 0 })
                .await
                .unwrap(),
            _ => db.unbind_repo("gh-1", &app()).await.unwrap(),
        }
        let refused = db.apply(&id, &admin(), &event(), 5).await.unwrap();
        assert!(
            matches!(refused, Err(RepairRefused::NoLongerHolds(w)) if w == why),
            "{what}: {refused:?}"
        );
        if let Some(r) = db.resolve(&app()).await.unwrap() {
            assert_eq!(r.connection.id, "gh-1", "{what}");
        }
        assert!(events(&tdb).await.is_empty(), "{what}");
        tdb.cleanup().await;
    }
}

/// A move between connections of two accounts is never stored.
#[tokio::test]
async fn a_move_between_two_accounts_is_not_noted() {
    let (tdb, db) = seeded().await;
    assert_eq!(db.note(&moved(8), 1).await.unwrap(), Noted::NotHeld);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM diagnoses")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    tdb.cleanup().await;
}

/// Two Repairs of one move at once apply it once, with one record.
#[tokio::test]
async fn two_repairs_of_one_move_apply_it_once() {
    let (tdb, db) = seeded().await;
    let id = opened(&db, &moved(7), 1).await;
    let mut hold = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM forge_repos WHERE owner = 'acme' AND name = 'app' FOR UPDATE")
        .execute(&mut *hold)
        .await
        .unwrap();
    let first = tokio::spawn({
        let (db, id) = (db.clone(), id.clone());
        async move { db.apply(&id, &admin(), &event(), 5).await.unwrap() }
    });
    wait_until_blocked(&tdb.pool, "%FROM forge_repos%FOR UPDATE%").await;
    let second = tokio::spawn({
        let (db, id) = (db.clone(), id.clone());
        async move { db.apply(&id, &admin(), &event(), 6).await.unwrap() }
    });
    // The second waits for the first on the Org's lock.
    wait_until_blocked(&tdb.pool, "%pg_advisory_xact_lock%").await;
    hold.commit().await.unwrap();
    let results = [first.await.unwrap(), second.await.unwrap()];
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert!(
        results
            .iter()
            .any(|r| matches!(r, Err(RepairRefused::NotOpen(_)))),
        "{results:?}"
    );
    assert_eq!(events(&tdb).await.len(), 1);
    assert_eq!(bound(&db).await, ("gh-2".into(), Some(11)));
    tdb.cleanup().await;
}

/// An open Diagnosis of a repository created again under the Project's
/// name blocks a move: the open question would move with the Project and
/// lose its record. Both stay open and the binding stays.
#[tokio::test]
async fn an_open_recreated_diagnosis_blocks_a_move() {
    let (tdb, db) = seeded().await;
    let recreated = opened(
        &db,
        &DiagnosisFacts::RepositoryRecreated(RepositoryRecreated {
            connection_id: "gh-1".into(),
            owner: "acme".into(),
            name: "app".into(),
            recorded_id: 11,
            new_id: 12,
            new_owner_id: Some(7),
            new_owner_login: Some("acme".into()),
            new_created_at: None,
        }),
        1,
    )
    .await;
    let id = opened(&db, &moved(7), 1).await;
    let refused = db.apply(&id, &admin(), &event(), 5).await.unwrap();
    assert!(
        matches!(&refused, Err(RepairRefused::Blocked(why)) if why.contains(&recreated)),
        "{refused:?}"
    );
    for open in [&recreated, &id] {
        let d = db.get(open).await.unwrap().unwrap();
        assert_eq!(d.state, DiagnosisState::Open, "{open}");
    }
    assert_eq!(bound(&db).await, ("gh-1".into(), Some(11)));
    assert!(events(&tdb).await.is_empty());
    tdb.cleanup().await;
}

/// A change to the target connection committed while a move waits for it
/// is seen by the move: the connection rows are read under a lock, not from
/// the snapshot the move started with.
#[tokio::test]
async fn a_move_waits_for_a_change_of_the_target_connection_and_sees_it() {
    let (tdb, db) = seeded().await;
    let id = opened(&db, &moved(7), 1).await;
    let mut change = tdb.pool.begin().await.unwrap();
    sqlx::query("UPDATE forge_connections SET account_id = 8 WHERE id = 'gh-2'")
        .execute(&mut *change)
        .await
        .unwrap();
    let apply = tokio::spawn({
        let (db, id) = (db.clone(), id.clone());
        async move { db.apply(&id, &admin(), &event(), 5).await.unwrap() }
    });
    wait_until_blocked(&tdb.pool, "%FROM forge_connections%FOR SHARE%").await;
    change.commit().await.unwrap();
    let refused = apply.await.unwrap();
    assert!(
        matches!(
            refused,
            Err(RepairRefused::NoLongerHolds(ClearedBecause::ConditionGone))
        ),
        "{refused:?}"
    );
    assert_eq!(bound(&db).await, ("gh-1".into(), Some(11)));
    assert_eq!(blocked_count(&tdb.pool, "%").await, 0);
    tdb.cleanup().await;
}

/// A check that read the forge before a move was applied, and notes after
/// it, opens nothing: the Project is bound through B now.
#[tokio::test]
async fn a_check_noted_after_the_move_opens_nothing() {
    let (tdb, db) = seeded().await;
    let id = opened(&db, &moved(7), 1).await;
    db.apply(&id, &admin(), &event(), 5).await.unwrap().unwrap();
    assert_eq!(db.note(&moved(7), 6).await.unwrap(), Noted::NotHeld);
    tdb.cleanup().await;
}

/// The hourly sweep closes a move nobody applied within a day as
/// `expired`, keeps a fresh one, and closes one whose target is gone.
#[tokio::test]
async fn the_sweep_expires_a_day_old_move_and_closes_one_whose_target_is_gone() {
    const DAY: i64 = 24 * 60 * 60 * 1000;
    let (tdb, db) = seeded().await;
    let id = opened(&db, &moved(7), 1_000).await;
    assert!(
        db.sweep(1_000 + DAY).await.unwrap().is_empty(),
        "a day old exactly stays"
    );
    assert_eq!(
        db.sweep(1_000 + DAY + 1).await.unwrap(),
        vec![(id.clone(), ClearedBecause::Expired)]
    );
    assert_eq!(
        db.get(&id).await.unwrap().unwrap().cleared_because,
        Some(ClearedBecause::Expired)
    );
    let again = opened(&db, &moved(7), 2 * DAY).await;
    db.delete_connection("gh-2", scarab_forge::ConnectionChange { by: "test", at: 0 })
        .await
        .unwrap();
    assert_eq!(
        db.sweep(2 * DAY + 1).await.unwrap(),
        vec![(again, ClearedBecause::ConditionGone)]
    );
    tdb.cleanup().await;
}

/// A move the forge did not confirm (an operator's `--forge-unchecked`)
/// marks the binding: the id is not an admin's read, and the reach through
/// B is unproven until a proof through B clears it. A proof for another id
/// or connection clears nothing.
#[tokio::test]
async fn an_unconfirmed_move_marks_the_reach_unproven_until_a_proof_through_the_new_connection() {
    let (tdb, db) = seeded().await;
    let id = opened(&db, &moved(7), 1).await;
    let how = RepairHow {
        by: "operator:repair".into(),
        confirmed_on_forge: false,
        owner_unchecked: false,
        hook_ready: false,
    };
    db.apply(&id, &how, &event(), 5).await.unwrap().unwrap();
    let r = db.resolve(&app()).await.unwrap().unwrap();
    assert_eq!(
        (
            r.connection.id.as_str(),
            r.forge_repo_id,
            r.forge_repo_id_by_admin,
            r.forge_repo_id_unproven,
            r.reach_unproven_from.as_deref()
        ),
        ("gh-2", Some(11), false, false, Some("gh-1"))
    );
    assert_eq!(events(&tdb).await[0]["reach_unproven"], true);
    let marked = db.repos_with_unproven_reach().await.unwrap();
    assert_eq!(marked.len(), 1);
    assert_eq!(
        (
            marked[0].connection_id.as_str(),
            marked[0].forge_repo_id,
            marked[0].moved_from.as_str()
        ),
        ("gh-2", 11, "gh-1")
    );
    assert!(!db.prove_repo_reach("gh-2", &app(), 12).await.unwrap());
    assert!(!db.prove_repo_reach("gh-1", &app(), 11).await.unwrap());
    assert!(db.repos_with_unproven_reach().await.unwrap().len() == 1);
    assert!(db.prove_repo_reach("gh-2", &app(), 11).await.unwrap());
    assert!(db.repos_with_unproven_reach().await.unwrap().is_empty());
    assert_eq!(
        db.resolve(&app())
            .await
            .unwrap()
            .unwrap()
            .reach_unproven_from,
        None
    );
    tdb.cleanup().await;
}

/// A target connection whose App another Org registered, or whose App's
/// webhook GitHub has not confirmed, refuses the move under its locks with
/// nothing written: its deliveries would not reach the Project, or verify.
#[tokio::test]
async fn a_move_to_an_app_another_org_registered_or_unconfirmed_is_blocked() {
    let (tdb, db) = seeded().await;
    db.insert_github_app(&RegisteredGithubApp {
        app_id: 43,
        org: "globex".into(),
        slug: "globex-ci".into(),
        name: "Globex CI".into(),
        owner_login: "globex".into(),
        owner_id: 9,
        html_url: "https://github.com/apps/globex-ci".into(),
        key_version: 1,
        previous_hook_secret_until: None,
        hook_confirmed: true,
        registered_by: "gina".into(),
        registered_at: 1,
        key_replaced_at: None,
    })
    .await
    .unwrap();
    db.set_connection_github_app("gh-2", Some(43), "github-app")
        .await
        .unwrap();
    let DiagnosisFacts::ConnectionMove(facts) = moved(7) else {
        unreachable!()
    };
    let other = DiagnosisFacts::ConnectionMove(ConnectionMove {
        to_github_app_id: Some(43),
        ..facts.clone()
    });
    let id = opened(&db, &other, 1).await;
    let refused = db.apply(&id, &admin(), &event(), 5).await.unwrap();
    assert!(
        matches!(&refused, Err(RepairRefused::Blocked(why)) if why.contains("another Org")),
        "{refused:?}"
    );
    assert_eq!(bound(&db).await, ("gh-1".into(), Some(11)));

    db.set_connection_github_app("gh-2", Some(42), "github-app")
        .await
        .unwrap();
    db.set_github_app_hook(42, None, false).await.unwrap();
    let id = opened(&db, &moved(7), 2).await;
    let refused = db.apply(&id, &admin(), &event(), 6).await.unwrap();
    assert!(
        matches!(&refused, Err(RepairRefused::Blocked(why)) if why.contains("has not confirmed")),
        "{refused:?}"
    );
    assert_eq!(bound(&db).await, ("gh-1".into(), Some(11)));
    assert!(events(&tdb).await.is_empty());
    tdb.cleanup().await;
}

/// Acme's two connections are deleted at once: the first delete has not
/// committed when the second begins.
/// Kills: a last-connection check without the Org's lock: each delete sees the
/// other's connection still there, and the roles outlive both.
#[tokio::test]
async fn two_connections_deleted_at_once_still_end_the_roles() {
    let Some(tdb) = migrated_db().await else {
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    for id in ["one", "two"] {
        db.put_connection(&scarab_forge::ForgeConnection {
            id: id.into(),
            kind: scarab_forge::ForgeKind::GitHub,
            base_url: "https://api.github.com".into(),
            credential_ref: "github-app".into(),
            org: Some("acme".into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
    }
    sqlx::raw_sql(
        "INSERT INTO rbac_bindings (subject, org, project, role, origin)
         VALUES ('ada', 'acme', 'web', 'member', 'import')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();

    // What a delete of `one` holds before it commits.
    let mut first = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('scarab:org:acme', 0))")
        .execute(&mut *first)
        .await
        .unwrap();
    sqlx::query("DELETE FROM forge_connections WHERE id = 'one'")
        .execute(&mut *first)
        .await
        .unwrap();
    let second = tokio::spawn({
        let db = PostgresDb::with_pool(tdb.pool.clone());
        async move {
            let change = scarab_forge::ConnectionChange { by: "bob", at: 1 };
            db.delete_connection("two", change).await
        }
    });
    wait_until_blocked(&tdb.pool, "%pg_advisory_xact_lock%").await;
    first.commit().await.unwrap();
    second.await.unwrap().unwrap();
    assert!(db.given_roles("acme").await.unwrap().given.is_empty());
    tdb.cleanup().await;
}

/// A re-sync read the forge, and acme's only connection is being deleted when
/// it comes to write.
/// Kills: an import that writes after the connection's roles ended: nothing
/// would end these again.
#[tokio::test]
async fn an_import_that_comes_after_the_last_connection_went_writes_nothing() {
    let Some(tdb) = migrated_db().await else {
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    scarab_testkit::serve_org(&db, "acme").await;
    let mut delete = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('scarab:org:acme', 0))")
        .execute(&mut *delete)
        .await
        .unwrap();
    sqlx::query("DELETE FROM forge_connections")
        .execute(&mut *delete)
        .await
        .unwrap();
    let import = tokio::spawn({
        let db = PostgresDb::with_pool(tdb.pool.clone());
        async move {
            let web = scarab_identity::Scope::Project {
                org: "acme".into(),
                name: "web".into(),
            };
            let seeds = [("ada".to_string(), scarab_identity::Role::Member)];
            scarab_identity::RbacStore::import_seeds(&db, &web, "github", &seeds, true).await
        }
    });
    wait_until_blocked(&tdb.pool, "%pg_advisory_xact_lock%").await;
    delete.commit().await.unwrap();
    let refused = import.await.unwrap();
    assert!(
        matches!(refused, Err(scarab_identity::IdentityError::Conflict(_))),
        "{refused:?}"
    );
    assert!(db.given_roles("acme").await.unwrap().given.is_empty());
    tdb.cleanup().await;
}

/// A connection that is assigned to no Org, as servers before migration 0076
/// left them, holds acme/web. A re-sync reads the people of that repository
/// through it.
/// Kills: an import that counts only the connections assigned to the Org.
#[tokio::test]
async fn a_re_sync_works_through_a_connection_that_is_assigned_to_no_org() {
    let Some(tdb) = migrated_db().await else {
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    scarab_testkit::serve_org(&db, "acme").await;
    sqlx::query("UPDATE forge_connections SET org = NULL")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let import = || async {
        let web = scarab_identity::Scope::Project {
            org: "acme".into(),
            name: "web".into(),
        };
        let seeds = [("ada".to_string(), scarab_identity::Role::Member)];
        scarab_identity::RbacStore::import_seeds(&db, &web, "github", &seeds, true).await
    };
    // It holds no repository of acme yet.
    assert!(import().await.is_err());
    let web = scarab_forge::RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    };
    db.bind_repo("serves-acme", &web, "acme", "web")
        .await
        .unwrap();
    import().await.unwrap();
    assert_eq!(db.given_roles("acme").await.unwrap().given.len(), 1);
    tdb.cleanup().await;
}
