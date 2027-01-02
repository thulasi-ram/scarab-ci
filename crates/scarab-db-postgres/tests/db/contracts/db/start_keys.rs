//! `RunCreationStore::begin_keyed_run_creation` and `start_key_holder` (git-bug
//! 5a02e90): one Run holds an Idempotency key. Each contract runs against both
//! stores.

use super::*;
use scarab_engine::{fail_run_creation, KeyedRunWrite, RunStartKey, StartKeyHolder};

fn rid(id: &str) -> RunId {
    RunId(id.into())
}

fn start(key: &str, request: &str) -> RunStartKey {
    RunStartKey {
        key: key.into(),
        request: request.into(),
    }
}

async fn begin(db: &dyn Db, run: &str, start: &RunStartKey) -> KeyedRunWrite {
    db.begin_keyed_run_creation(&rid(run), 1, 1, start, Timestamp(7))
        .await
        .unwrap()
}

/// Kills: a second Run written for a held key, or written before the answer;
/// the holder's request replaced by the later one; a Run with no key taken
/// for one that holds a key.
async fn one_run_holds_a_key(db: &dyn Db) {
    assert_eq!(
        begin(db, "a", &start("k", "q1")).await,
        KeyedRunWrite::Written
    );
    let holder = StartKeyHolder {
        run: rid("a"),
        request: "q1".into(),
        status: RunStatus::Pending,
        creating: true,
        created_at: Timestamp(7),
    };
    assert_eq!(
        db.start_key_holder("k").await.unwrap(),
        Some(holder.clone())
    );

    assert_eq!(begin(db, "b", &start("k", "q2")).await, KeyedRunWrite::Held);
    assert_eq!(db.run_status(&rid("b")).await.unwrap(), None);
    assert_eq!(db.start_key_holder("k").await.unwrap(), Some(holder));

    assert_eq!(
        begin(db, "c", &start("k2", "q1")).await,
        KeyedRunWrite::Written
    );
    for run in ["d", "e"] {
        db.begin_run_creation(&rid(run), 1, 1, Timestamp(7))
            .await
            .unwrap();
    }
    assert_eq!(db.start_key_holder("k3").await.unwrap(), None);
}

/// A Run whose creation failed, and one cancelled while it was being created.
/// Kills: a key held for good by a Run of which nothing ran.
async fn a_run_that_ends_while_it_is_created_gives_its_key_back(db: &dyn Db) {
    let k = start("k", "q");
    begin(db, "failed", &k).await;
    fail_run_creation(db, &rid("failed"), "a write failed".into(), Timestamp(8))
        .await
        .unwrap();
    assert_eq!(db.start_key_holder("k").await.unwrap(), None);

    assert_eq!(begin(db, "cancelled", &k).await, KeyedRunWrite::Written);
    db.record_transition(&rid("cancelled"), RunStatus::Pending, RunStatus::Cancelled)
        .await
        .unwrap();
    assert_eq!(db.start_key_holder("k").await.unwrap(), None);

    assert_eq!(begin(db, "next", &k).await, KeyedRunWrite::Written);
}

/// Kills: a key given back by any Run that ends, so a request sent again
/// after its Run failed runs it a second time.
async fn a_created_run_keeps_its_key_after_it_ends(db: &dyn Db) {
    let k = start("k", "q");
    begin(db, "a", &k).await;
    assert!(db.finish_run_creation(&rid("a")).await.unwrap());
    for (from, to) in [
        (RunStatus::Pending, RunStatus::Running),
        (RunStatus::Running, RunStatus::Failed),
    ] {
        db.record_transition(&rid("a"), from, to).await.unwrap();
    }
    let holder = db.start_key_holder("k").await.unwrap().expect("a holder");
    assert_eq!(holder.run, rid("a"));
    assert_eq!(holder.status, RunStatus::Failed);
    assert!(!holder.creating);
    assert_eq!(begin(db, "b", &k).await, KeyedRunWrite::Held);
}

/// `end` ends a Run the way a 0.30 server does, whose leader may sweep a Run
/// a new one is creating: the status alone moves, and the row keeps
/// `creating` and its key.
/// Kills: a key held for good by such a Run, so every resend is told to wait;
/// a release on the lookup alone, or on the write alone.
async fn a_key_an_older_server_left_on_an_ended_run_is_free(
    db: &dyn Db,
    end: impl AsyncFn(&RunId),
) {
    let looked_up = start("k", "q");
    begin(db, "a", &looked_up).await;
    end(&rid("a")).await;
    assert_eq!(db.start_key_holder("k").await.unwrap(), None);
    assert_eq!(begin(db, "b", &looked_up).await, KeyedRunWrite::Written);

    let written = start("k2", "q");
    begin(db, "c", &written).await;
    end(&rid("c")).await;
    assert_eq!(begin(db, "d", &written).await, KeyedRunWrite::Written);
    let holder = db.start_key_holder("k2").await.unwrap().expect("a holder");
    assert_eq!(holder.run, rid("d"));
    assert_eq!(
        db.run_status(&rid("c")).await.unwrap(),
        Some(RunStatus::Failed)
    );
}

#[tokio::test]
async fn left_by_an_older_server_in_memory() {
    let db = InMemoryDb::new();
    a_key_an_older_server_left_on_an_ended_run_is_free(&db, async |run: &RunId| {
        db.seed_run(run, RunStatus::Failed)
    })
    .await;
}

#[tokio::test]
async fn left_by_an_older_server_postgres() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    a_key_an_older_server_left_on_an_ended_run_is_free(&db, async |run: &RunId| {
        sqlx::query("UPDATE runs SET status = 'failed' WHERE id = $1 AND status = 'pending'")
            .bind(&run.0)
            .execute(&tdb.pool)
            .await
            .unwrap();
    })
    .await;
    tdb.cleanup().await;
}

contract_test!(one_holder, one_run_holds_a_key);
contract_test!(
    given_back,
    a_run_that_ends_while_it_is_created_gives_its_key_back
);
contract_test!(kept, a_created_run_keeps_its_key_after_it_ends);
