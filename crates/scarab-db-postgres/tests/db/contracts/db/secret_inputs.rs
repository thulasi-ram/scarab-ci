//! `SecretInputStore` (migration 0185): what a Run keeps of the secrets typed
//! for it, and when a value goes.

use super::*;
use scarab_engine::ports::{NewSecretInput, RetentionPeriods, SealedSecretInput, SecretInput};

const DAY: i64 = 24 * 60 * 60 * 1000;
const AHEAD: Timestamp = Timestamp(i64::MAX);

fn new(name: &str, sealed: &[u8]) -> NewSecretInput {
    NewSecretInput {
        name: name.into(),
        shown: format!("{} characters", sealed.len()),
        sealed: sealed.to_vec(),
    }
}

/// A Run with the values `pw` and `db`.
async fn seed(db: &dyn Db, id: &str, profile: Option<&str>, ends: bool) -> RunId {
    let run = RunId(id.into());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    db.create_run(&run, 1, 1, Timestamp(now)).await.unwrap();
    db.store_run_ir(
        &run,
        &serde_json::json!({ "steps": [], "retention_profile": profile }),
    )
    .await
    .unwrap();
    let rows = [new("pw", b"old-1"), new("db", b"new-22")];
    db.insert_secret_inputs(&run, &rows, Timestamp(1))
        .await
        .unwrap();
    db.record_transition(&run, RunStatus::Pending, RunStatus::Running)
        .await
        .unwrap();
    if ends {
        db.record_transition(&run, RunStatus::Running, RunStatus::Succeeded)
            .await
            .unwrap();
    }
    run
}

/// Kills: a second creation that overwrites a value, or writes half of its
/// rows; one Run's value read for another; a new seal stored over a value
/// that changed or went; a page of old seals that starts again or skips one.
async fn values_are_kept_per_run_and_sealed_again_once(db: &dyn Db) {
    let a = seed(db, "a", None, false).await;
    let b = seed(db, "b", None, false).await;
    let again = [new("other", b"x"), new("pw", b"x")];
    let twice = db.insert_secret_inputs(&a, &again, Timestamp(2)).await;
    assert!(matches!(twice, Err(DbError::Conflict)), "{twice:?}");
    let facts = |name: &str, shown: &str| SecretInput {
        name: name.into(),
        shown: shown.into(),
        stored: true,
    };
    assert_eq!(
        db.secret_inputs(&a).await.unwrap(),
        [facts("db", "6 characters"), facts("pw", "5 characters")]
    );

    let first = db
        .secret_inputs_not_sealed_with(b"new", None, 1)
        .await
        .unwrap();
    let old = SealedSecretInput {
        run: a.clone(),
        name: "pw".into(),
        sealed: b"old-1".to_vec(),
    };
    assert!(first == [old.clone()]);
    let rest = db
        .secret_inputs_not_sealed_with(b"new", Some((&a, "pw")), 9)
        .await
        .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!((&rest[0].run, rest[0].name.as_str()), (&b, "pw"));

    assert!(db.reseal_secret_input(&old, b"new-1").await.unwrap());
    assert!(!db.reseal_secret_input(&old, b"new-9").await.unwrap());
    let value = |name: &str, v: &[u8]| (name.to_string(), v.to_vec());
    assert_eq!(
        db.sealed_secret_inputs(&a).await.unwrap(),
        [value("db", b"new-22"), value("pw", b"new-1")]
    );
    assert_eq!(
        db.sealed_secret_inputs(&b).await.unwrap(),
        [value("db", b"new-22"), value("pw", b"old-1")]
    );
}

contract_test!(
    secret_inputs_kept_and_resealed,
    values_are_kept_per_run_and_sealed_again_once
);

fn pin_event(run: &RunId) -> scarab_engine::EventKind {
    scarab_engine::EventKind {
        version: 1,
        run: run.clone(),
        kind: scarab_engine::EventPayload::Raw(serde_json::json!({ "event": "test" })),
        at: Timestamp(1),
    }
}

/// Kills: a value kept past its Run's own period, or deleted before it, in a
/// Run that goes on or is pinned, or in one that a Rerun or a pin reached
/// after it was listed; a row that goes with its value, so nobody can say what
/// expired; a Run that is due for good and fills each batch.
async fn values_go_with_the_runs_period(db: &dyn Db) {
    let periods = RetentionPeriods {
        default_ms: 0,
        by_profile: vec![("long".into(), DAY)],
    };
    let live = seed(db, "live", None, false).await;
    let long = seed(db, "long", Some("long"), true).await;
    let pinned = seed(db, "pinned", None, true).await;
    let reopened = seed(db, "reopened", None, true).await;
    let gone = seed(db, "gone", None, true).await;
    db.pin_run_snapshots(&pinned, Some("wes"), Timestamp(1), &pin_event(&pinned))
        .await
        .unwrap();
    let due = || async {
        let runs = db.runs_with_due_secret_inputs(AHEAD, &periods, 100).await;
        let mut runs: Vec<String> = runs.unwrap().into_iter().map(|r| r.0).collect();
        runs.sort();
        runs
    };
    assert_eq!(due().await, ["gone", "reopened"]);
    db.record_transition(&reopened, RunStatus::Succeeded, RunStatus::Running)
        .await
        .unwrap();
    for (run, went) in [
        (&live, 0),
        (&long, 0),
        (&pinned, 0),
        (&reopened, 0),
        (&gone, 2),
    ] {
        let n = db.delete_due_secret_inputs(run, AHEAD, &periods).await;
        assert_eq!(n.unwrap(), went, "{run:?}");
        let left = db.sealed_secret_inputs(run).await.unwrap().len();
        assert_eq!(left, 2 - went as usize, "{run:?}");
    }
    let facts = db.secret_inputs(&gone).await.unwrap();
    assert_eq!(facts.len(), 2);
    assert!(facts.iter().all(|f| !f.stored));
    assert!(due().await.is_empty());
}

contract_test!(secret_inputs_expire, values_go_with_the_runs_period);

/// Kills: the values of a Run that was never fully created, which no Step can
/// use, kept for the whole period; those of one still being created deleted.
async fn values_of_a_run_that_was_never_created_go_at_once(db: &dyn Db) {
    let periods = RetentionPeriods {
        default_ms: DAY,
        by_profile: vec![],
    };
    let run = RunId("half".into());
    db.begin_run_creation(&run, 1, 1, Timestamp(1))
        .await
        .unwrap();
    db.insert_secret_inputs(&run, &[new("pw", b"old-1")], Timestamp(1))
        .await
        .unwrap();
    // The time is long before the period ends.
    let now = Timestamp(2);
    let due = || async { db.runs_with_due_secret_inputs(now, &periods, 9).await };
    assert!(due().await.unwrap().is_empty());
    let went = db.delete_due_secret_inputs(&run, now, &periods).await;
    assert_eq!(went.unwrap(), 0);

    scarab_engine::fail_run_creation(db, &run, "the disk is full".into(), now)
        .await
        .unwrap();
    assert_eq!(due().await.unwrap(), std::slice::from_ref(&run));
    let went = db.delete_due_secret_inputs(&run, now, &periods).await;
    assert_eq!(went.unwrap(), 1);
    assert!(due().await.unwrap().is_empty());
}

contract_test!(
    secret_inputs_of_an_unfinished_creation,
    values_of_a_run_that_was_never_created_go_at_once
);
