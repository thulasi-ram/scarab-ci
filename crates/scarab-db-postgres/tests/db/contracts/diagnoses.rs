//! `DiagnosisStore` on Postgres (git-bug 38f1443): one open Diagnosis per
//! problem, a Repair that applies exactly the stored facts in one
//! transaction with its record, and the subject lock that keeps a detection
//! and a Repair of one Project from crossing. Each test carves a throwaway
//! database and skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::sync::Arc;

use crate::common::{blocked_count, migrated_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind, RepoRef};
use scarab_identity::SecurityEvent;
use scarab_project::repair::{
    ClearedBecause, DiagnosisFacts, DiagnosisState, DiagnosisStore, Noted, Observation, RepairHow,
    RepairRefused, RepositoryRecreated,
};

fn app() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

fn recreated(recorded: u64, new: u64, owner: Option<u64>) -> DiagnosisFacts {
    DiagnosisFacts::RepositoryRecreated(RepositoryRecreated {
        connection_id: "fj".into(),
        owner: "acme".into(),
        name: "app".into(),
        recorded_id: recorded,
        new_id: new,
        new_owner_id: owner,
        new_owner_login: owner.map(|_| "acme".into()),
        new_created_at: Some("2026-12-07T08:30:00Z".into()),
    })
}

fn event() -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: format!("ev-{}", rand_suffix()),
        org: None,
        at: 5,
        kind: "repair.applied".into(),
        subject: "p_admin".into(),
        caller: "session:cookie".into(),
        op: Some("diagnosis.repair".into()),
        target: Some("acme/app".into()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: serde_json::json!({}),
    }
}

fn rand_suffix() -> String {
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

/// A migrated database with Forgejo connection `fj` (account 7) and
/// `acme/app` bound through it, recording forge id 11.
async fn seeded() -> Option<(TestDb, Arc<PostgresDb>)> {
    let tdb = migrated_db().await?;
    let db = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    db.migrate().await.unwrap();
    db.put_connection(&ForgeConnection {
        id: "fj".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://forgejo.example".into(),
        credential_ref: "fj-token".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    db.set_connection_account("fj", Some(7), "acme")
        .await
        .unwrap();
    db.upsert_repo_binding("fj", &app(), "acme", "app")
        .await
        .unwrap();
    db.record_repo_forge_id("fj", &app(), 11, ForgeIdRead::AtStart)
        .await
        .unwrap();
    Some((tdb, db))
}

async fn recorded_id(db: &PostgresDb) -> (Option<u64>, bool) {
    let r = db.resolve(&app()).await.unwrap().unwrap();
    (r.forge_repo_id, r.forge_repo_id_by_admin)
}

async fn events(tdb: &TestDb) -> Vec<serde_json::Value> {
    sqlx::query_scalar("SELECT detail FROM org_security_events WHERE kind = 'repair.applied'")
        .fetch_all(&tdb.pool)
        .await
        .unwrap()
}

async fn open_ids(tdb: &TestDb) -> Vec<String> {
    sqlx::query_scalar("SELECT id FROM diagnoses WHERE state = 'open'")
        .fetch_all(&tdb.pool)
        .await
        .unwrap()
}

/// Hold the subject lock (the `forge_repos` row of `acme/app`) in a
/// transaction of its own until the returned one is committed.
async fn hold_subject(tdb: &TestDb) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM forge_repos WHERE owner = 'acme' AND name = 'app' FOR UPDATE")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// Wait until `n` queries of this database wait on the subject lock.
async fn until_blocked(tdb: &TestDb, n: i64) {
    for _ in 0..200 {
        if blocked_count(&tdb.pool, "%FROM forge_repos%FOR UPDATE%").await >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("{n} queries did not wait on the subject lock within 5 s");
}

/// Seeing the same problem again refreshes the open Diagnosis; another
/// problem of the subject replaces it, and the old one names its
/// replacement. Kills: a second row per detection; two open rows for one
/// Project; a replaced Diagnosis left open.
#[tokio::test]
async fn one_open_diagnosis_per_problem() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(first) = db.note(&recreated(11, 12, Some(7)), 10).await.unwrap() else {
        panic!("the first detection opens a Diagnosis");
    };
    assert_eq!(
        db.note(&recreated(11, 12, Some(7)), 20).await.unwrap(),
        Noted::Seen(first.clone())
    );
    let seen = db.get(&first).await.unwrap().unwrap();
    assert_eq!((seen.opened_at, seen.last_seen_at), (10, 20));

    let Noted::Opened(second) = db.note(&recreated(11, 13, Some(7)), 30).await.unwrap() else {
        panic!("another id for the name is another problem");
    };
    let old = db.get(&first).await.unwrap().unwrap();
    assert_eq!(old.state, DiagnosisState::Cleared);
    assert_eq!(old.cleared_because, Some(ClearedBecause::Superseded));
    assert_eq!(old.superseded_by.as_deref(), Some(second.as_str()));
    assert_eq!(open_ids(&tdb).await, vec![second]);
    tdb.cleanup().await;
}

/// A detection whose precondition no longer holds in the database writes
/// nothing: the Project records another id, or is gone. Kills: a detection
/// read before a Repair reopening what the Repair closed.
#[tokio::test]
async fn a_detection_the_project_no_longer_matches_writes_nothing() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    assert_eq!(
        db.note(&recreated(10, 12, None), 10).await.unwrap(),
        Noted::NotHeld
    );
    db.unbind_repo("fj", &app()).await.unwrap();
    assert_eq!(
        db.note(&recreated(11, 12, None), 10).await.unwrap(),
        Noted::NotHeld
    );
    assert!(open_ids(&tdb).await.is_empty());
    tdb.cleanup().await;
}

/// A Repair swaps the recorded id, clears the recorded hook, closes the
/// Diagnosis and appends its record with the facts, together. The new id
/// counts as read by an admin only when the forge confirmed it while a
/// person acted and its owner is the connection's account.
#[tokio::test]
async fn a_repair_applies_the_stored_facts_with_its_record() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    db.set_repo_hook("fj", &app(), scarab_forge::RepoHook::Own)
        .await
        .unwrap();
    let Noted::Opened(id) = db.note(&recreated(11, 12, Some(7)), 10).await.unwrap() else {
        panic!("opened");
    };
    let repaired = db
        .apply(&id, &admin(), &event(), 50)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(repaired.state, DiagnosisState::Repaired);
    assert_eq!(recorded_id(&db).await, (Some(12), true));
    assert_eq!(db.resolve(&app()).await.unwrap().unwrap().hook, None);
    let records = events(&tdb).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["diagnosis"], id);
    assert_eq!(records[0]["facts"]["new_id"], 12);
    assert_eq!(records[0]["counts_as_admin_read"], true);
    tdb.cleanup().await;
}

/// A Repair whose new owner cannot be compared with the connection's
/// account is refused unless the caller accepts that; then the new id is
/// marked unproven, and a later read by an admin (a re-sync) does not make
/// it proof of the account. A disable and enable clears the mark. Kills: a
/// re-sync promoting an id nobody compared (red team B1).
#[tokio::test]
async fn a_repair_with_an_unknown_owner_never_becomes_account_proof() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, None), 10).await.unwrap() else {
        panic!("opened");
    };
    assert!(matches!(
        db.apply(&id, &admin(), &event(), 50).await.unwrap(),
        Err(RepairRefused::Blocked(why)) if why.contains("cannot be compared")
    ));
    assert_eq!(recorded_id(&db).await, (Some(11), false));

    let unchecked = RepairHow {
        owner_unchecked: true,
        ..admin()
    };
    db.apply(&id, &unchecked, &event(), 50)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recorded_id(&db).await, (Some(12), false));
    assert!(
        db.resolve(&app())
            .await
            .unwrap()
            .unwrap()
            .forge_repo_id_unproven
    );
    assert_eq!(events(&tdb).await[0]["owner_unchecked"], true);

    // A re-sync reads the same id while an admin acts: still not proof.
    db.record_repo_forge_id("fj", &app(), 12, ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    assert!(db.admin_read_repo_ids("fj", 10).await.unwrap().is_empty());

    // Proven by the account: the mark goes, and the next admin read counts.
    assert!(db.prove_repo_forge_id("fj", &app(), 12).await.unwrap());
    db.record_repo_forge_id("fj", &app(), 12, ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    assert_eq!(
        db.admin_read_repo_ids("fj", 10).await.unwrap(),
        vec![(app(), 12)]
    );
    tdb.cleanup().await;
}

/// A disable and enable clears the unproven mark with the old row.
#[tokio::test]
async fn a_disable_and_enable_clears_the_unproven_mark() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, None), 10).await.unwrap() else {
        panic!("opened");
    };
    let unchecked = RepairHow {
        owner_unchecked: true,
        ..admin()
    };
    db.apply(&id, &unchecked, &event(), 50)
        .await
        .unwrap()
        .unwrap();
    db.unbind_repo("fj", &app()).await.unwrap();
    db.upsert_repo_binding("fj", &app(), "acme", "app")
        .await
        .unwrap();
    db.record_repo_forge_id("fj", &app(), 12, ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    let bound = db.resolve(&app()).await.unwrap().unwrap();
    assert!(!bound.forge_repo_id_unproven);
    assert_eq!(
        db.admin_read_repo_ids("fj", 10).await.unwrap(),
        vec![(app(), 12)]
    );
    tdb.cleanup().await;
}

/// A Repair whose facts no longer hold changes nothing of the Project,
/// writes no record, and closes the Diagnosis with the reason. Kills: a
/// Repair applied over a disable/enable (another id recorded since).
#[tokio::test]
async fn a_repair_whose_facts_no_longer_hold_changes_nothing() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, Some(7)), 10).await.unwrap() else {
        panic!("opened");
    };
    // Disabled and enabled again: the binding records the forge's answer
    // then.
    db.unbind_repo("fj", &app()).await.unwrap();
    db.upsert_repo_binding("fj", &app(), "acme", "app")
        .await
        .unwrap();
    db.record_repo_forge_id("fj", &app(), 14, ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    assert_eq!(
        db.apply(&id, &admin(), &event(), 50).await.unwrap(),
        Err(RepairRefused::NoLongerHolds(ClearedBecause::ConditionGone))
    );
    assert_eq!(recorded_id(&db).await, (Some(14), true));
    assert!(events(&tdb).await.is_empty());
    assert_eq!(
        db.get(&id).await.unwrap().unwrap().cleared_because,
        Some(ClearedBecause::ConditionGone)
    );
    // Closed: a second try is refused as closed.
    assert!(matches!(
        db.apply(&id, &admin(), &event(), 60).await.unwrap(),
        Err(RepairRefused::NotOpen(_))
    ));
    tdb.cleanup().await;
}

/// The Project moved to another Org (re-bound through the same connection,
/// which keeps the recorded id): the old Org's Diagnosis no longer applies.
/// Kills: an org A admin repairing org B's Project.
#[tokio::test]
async fn a_repair_of_a_project_that_moved_org_is_refused() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, Some(7)), 10).await.unwrap() else {
        panic!("opened");
    };
    sqlx::query("UPDATE forge_repos SET org = 'globex' WHERE owner = 'acme' AND name = 'app'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(
        db.apply(&id, &admin(), &event(), 50).await.unwrap(),
        Err(RepairRefused::NoLongerHolds(ClearedBecause::ProjectMoved))
    );
    assert_eq!(recorded_id(&db).await.0, Some(11));
    tdb.cleanup().await;
}

/// A Repair is refused, and writes nothing, when the new repository is
/// another Project's (renamed onto the name), or is owned by another
/// account than the one the connection serves.
#[tokio::test]
async fn a_repair_that_would_hand_the_project_away_is_blocked() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    // Owned by account 9, the connection serves 7.
    let Noted::Opened(foreign) = db.note(&recreated(11, 12, Some(9)), 10).await.unwrap() else {
        panic!("opened");
    };
    assert!(matches!(
        db.apply(&foreign, &admin(), &event(), 50).await.unwrap(),
        Err(RepairRefused::Blocked(why)) if why.contains("account 9")
    ));
    // Id 13 is acme/other's repository.
    let other = RepoRef {
        owner: "acme".into(),
        name: "other".into(),
    };
    db.upsert_repo_binding("fj", &other, "acme", "other")
        .await
        .unwrap();
    db.record_repo_forge_id("fj", &other, 13, ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    let Noted::Opened(renamed) = db.note(&recreated(11, 13, Some(7)), 20).await.unwrap() else {
        panic!("opened");
    };
    assert!(matches!(
        db.apply(&renamed, &admin(), &event(), 50).await.unwrap(),
        Err(RepairRefused::Blocked(why)) if why.contains("acme/other")
    ));
    assert_eq!(recorded_id(&db).await.0, Some(11));
    assert!(events(&tdb).await.is_empty());
    assert_eq!(open_ids(&tdb).await, vec![renamed]);
    tdb.cleanup().await;
}

/// An answer of another id than the recorded one clears nothing: it may
/// have been read before the repository was created again. Only the
/// recorded id, or no repository, closes the Diagnosis.
#[tokio::test]
async fn only_the_recorded_id_or_no_repository_closes_a_diagnosis() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, None), 10).await.unwrap() else {
        panic!("opened");
    };
    let seen = |id: u64| Observation::RepositoryId { repo: app(), id };
    assert_eq!(db.observe(&seen(13), 20).await.unwrap(), None);
    assert_eq!(db.observe(&seen(12), 20).await.unwrap(), None);
    assert_eq!(open_ids(&tdb).await, vec![id.clone()]);
    assert_eq!(db.observe(&seen(11), 30).await.unwrap(), Some(id.clone()));
    assert_eq!(
        db.get(&id).await.unwrap().unwrap().cleared_because,
        Some(ClearedBecause::ConditionGone)
    );
    tdb.cleanup().await;
}

/// The sweep closes a Diagnosis whose Project was disabled.
#[tokio::test]
async fn the_sweep_closes_a_disabled_projects_diagnosis() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, None), 10).await.unwrap() else {
        panic!("opened");
    };
    assert!(db.sweep(20).await.unwrap().is_empty());
    db.unbind_repo("fj", &app()).await.unwrap();
    assert_eq!(
        db.sweep(30).await.unwrap(),
        vec![(id, ClearedBecause::ProjectDisabled)]
    );
    tdb.cleanup().await;
}

/// Two detections of one problem at once leave one open Diagnosis, and both
/// name it. Both wait on the subject lock while a third transaction holds
/// it, so the window is reached. Kills: no subject lock (each sees no open
/// row and inserts).
#[tokio::test]
async fn two_detections_at_once_leave_one_diagnosis() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let held = hold_subject(&tdb).await;
    let (a, b) = (db.clone(), db.clone());
    let first = tokio::spawn(async move { a.note(&recreated(11, 12, None), 10).await.unwrap() });
    let second = tokio::spawn(async move { b.note(&recreated(11, 12, None), 10).await.unwrap() });
    until_blocked(&tdb, 2).await;
    held.commit().await.unwrap();
    let (first, second) = (first.await.unwrap(), second.await.unwrap());
    let open = open_ids(&tdb).await;
    assert_eq!(open.len(), 1, "{first:?} {second:?}");
    for noted in [first, second] {
        match noted {
            Noted::Opened(id) | Noted::Seen(id) => assert_eq!(id, open[0]),
            Noted::NotHeld => panic!("the precondition holds"),
        }
    }
    tdb.cleanup().await;
}

/// Two Repairs of one Diagnosis at once: one applies, the other is refused
/// as closed, and there is one record.
#[tokio::test]
async fn two_repairs_at_once_apply_once() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, Some(7)), 10).await.unwrap() else {
        panic!("opened");
    };
    let held = hold_subject(&tdb).await;
    let (a, b, ia, ib) = (db.clone(), db.clone(), id.clone(), id.clone());
    let first = tokio::spawn(async move { a.apply(&ia, &admin(), &event(), 50).await.unwrap() });
    let second = tokio::spawn(async move { b.apply(&ib, &admin(), &event(), 50).await.unwrap() });
    until_blocked(&tdb, 2).await;
    held.commit().await.unwrap();
    let results = [first.await.unwrap(), second.await.unwrap()];
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    assert!(results
        .iter()
        .any(|r| matches!(r, Err(RepairRefused::NotOpen(_)))));
    assert_eq!(events(&tdb).await.len(), 1);
    assert_eq!(recorded_id(&db).await.0, Some(12));
    tdb.cleanup().await;
}

/// A detection of the old problem queued behind a Repair opens nothing once
/// the Repair commits: the Project records the new id then.
#[tokio::test]
async fn a_detection_queued_behind_a_repair_reopens_nothing() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, Some(7)), 10).await.unwrap() else {
        panic!("opened");
    };
    let held = hold_subject(&tdb).await;
    let (a, b) = (db.clone(), db.clone());
    let repair = tokio::spawn(async move { a.apply(&id, &admin(), &event(), 50).await.unwrap() });
    until_blocked(&tdb, 1).await;
    let detection =
        tokio::spawn(async move { b.note(&recreated(11, 12, Some(7)), 60).await.unwrap() });
    until_blocked(&tdb, 2).await;
    held.commit().await.unwrap();
    assert!(repair.await.unwrap().is_ok());
    assert_eq!(detection.await.unwrap(), Noted::NotHeld);
    assert!(open_ids(&tdb).await.is_empty());
    tdb.cleanup().await;
}

/// Periodic work is claimed once per interval across every caller.
#[tokio::test]
async fn periodic_work_is_claimed_once_per_interval() {
    use scarab_engine::stores::LeaseStore;
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    assert!(db
        .claim_periodic("repository-check", 100, 1_000)
        .await
        .unwrap());
    assert!(!db
        .claim_periodic("repository-check", 100, 1_050)
        .await
        .unwrap());
    assert!(db.claim_periodic("other", 100, 1_050).await.unwrap());
    assert!(db
        .claim_periodic("repository-check", 100, 1_100)
        .await
        .unwrap());
    tdb.cleanup().await;
}

/// An operator's Repair (not read on the forge) whose new owner matched the
/// connection's account is no admin read, but is not unproven either, and
/// its record says the owner was checked. Before, every Repair that was not
/// an admin read marked the id unproven for good, while the record said the
/// owner was checked.
#[tokio::test]
async fn an_operator_repair_with_a_matching_owner_is_not_unproven() {
    let Some((tdb, db)) = seeded().await else {
        return;
    };
    let Noted::Opened(id) = db.note(&recreated(11, 12, Some(7)), 10).await.unwrap() else {
        panic!("opened");
    };
    let operator = RepairHow {
        by: "operator:repair".into(),
        confirmed_on_forge: false,
        owner_unchecked: false,
        hook_ready: false,
    };
    db.apply(&id, &operator, &event(), 50)
        .await
        .unwrap()
        .unwrap();
    let bound = db.resolve(&app()).await.unwrap().unwrap();
    assert!(!bound.forge_repo_id_unproven);
    assert_eq!(recorded_id(&db).await, (Some(12), false));
    let record = &events(&tdb).await[0];
    assert_eq!(record["owner_unchecked"], false);
    assert_eq!(record["counts_as_admin_read"], false);
    tdb.cleanup().await;
}
