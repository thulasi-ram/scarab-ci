//! The request to delete a Run's files early where it meets another writer, and the
//! rollback of its tables. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use scarab_db_postgres::file_deletions::{FileDeletionRequested, NewFileDeletion};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::RunFileRoot;
use scarab_engine::stores::*;
use scarab_engine::{DbError, RunFileKind, RunId, Timestamp};
use scarab_identity::SecurityEvent;

use crate::common::{fresh_db, wait_until_blocked, wait_until_n_blocked, TestDb};

const LOCK: &str = "SELECT 1 FROM runs WHERE id = 'src' FOR UPDATE";

/// An ended Run `src` of acme/web, and a Run `new`.
async fn world() -> Option<(TestDb, PostgresDb)> {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for id in ["src", "new"] {
        let run = RunId(id.into());
        db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
        db.set_run_tenant(&run, "acme", "web").await.unwrap();
    }
    sqlx::query("UPDATE runs SET status = 'succeeded' WHERE id = 'src'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    Some((tdb, db))
}

async fn ask(db: &PostgresDb, id: &str, run: &str, kind: RunFileKind) -> FileDeletionRequested {
    let event = SecurityEvent {
        seq: 0,
        id: id.into(),
        org: Some("acme".into()),
        at: 1_000,
        kind: "run.files.deletion_requested".into(),
        subject: "ada".into(),
        caller: "session:cookie".into(),
        op: Some("run.files.delete".into()),
        target: Some(run.into()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: serde_json::json!({}),
    };
    let new = NewFileDeletion {
        id,
        run: &RunId(run.into()),
        kinds: &[kind],
        reason: "a token was printed",
        event: &event,
    };
    db.request_file_deletion(&new).await.unwrap()
}

/// Two people ask at once: one deletion, and the other is told of it. What the API looked
/// at before the passkey is looked at again under the Run's lock.
/// Kills: a check that reads what was there before it waited for the lock, so the second
/// request fails on the index; no check under the lock.
#[tokio::test]
async fn of_two_requests_at_once_one_is_told_of_the_other() {
    use FileDeletionRequested::*;
    let Some((tdb, db)) = world().await else {
        return;
    };
    assert_eq!(ask(&db, "d0", "none", RunFileKind::Logs).await, NoSuchRun);
    assert_eq!(ask(&db, "d0", "new", RunFileKind::Logs).await, RunGoesOn);
    for (pin, want) in [("1", Some(Pinned)), ("NULL", None)] {
        let set = format!("UPDATE runs SET snapshots_pinned_at = {pin} WHERE id = 'src'");
        sqlx::query(&set).execute(&tdb.pool).await.unwrap();
        if let Some(want) = want {
            assert_eq!(ask(&db, "d0", "src", RunFileKind::Logs).await, want);
        }
    }

    let mut other = tdb.pool.begin().await.unwrap();
    sqlx::query(LOCK).execute(&mut *other).await.unwrap();
    let release = async {
        wait_until_n_blocked(&tdb.pool, "%snapshots_pinned_at IS NOT NULL%", 2).await;
        other.commit().await.unwrap();
    };
    let (one, two, ()) = tokio::join!(
        ask(&db, "d1", "src", RunFileKind::Logs),
        ask(&db, "d2", "src", RunFileKind::Artifacts),
        release
    );
    let mut got = [one, two];
    got.sort_by_key(|r| *r != Accepted);
    assert_eq!(got, [Accepted, AlreadyDeleting]);
    tdb.cleanup().await;
}

/// A Run takes the file of another one while an admin asks to delete that file: the
/// request commits after the file was checked and copied, and the new Run records nothing.
/// A Run whose logs alone were deleted still gives its file.
/// Kills: an insert that does not wait for the request, or does not look after it.
#[tokio::test]
async fn a_run_takes_no_file_whose_deletion_was_asked_for_meanwhile() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    let new = RunId("new".into());
    let row = |param: &str| RunFileRoot {
        param: param.into(),
        path: "a.txt".into(),
        root: "root".into(),
        upload_id: None,
        from_run: Some(RunId("src".into())),
    };
    let add = |kind: &str| {
        format!(
            "INSERT INTO run_file_deletion_kinds (deletion_id, run_id, kind)
             SELECT id, run_id, '{kind}' FROM run_file_deletions"
        )
    };
    ask(&db, "d1", "src", RunFileKind::Logs).await;
    db.insert_run_file_roots(&new, &[row("first")], Timestamp(0))
        .await
        .expect("its logs alone were deleted");

    let mut request = tdb.pool.begin().await.unwrap();
    sqlx::query(LOCK).execute(&mut *request).await.unwrap();
    sqlx::query(&add("uploaded_files"))
        .execute(&mut *request)
        .await
        .unwrap();
    let commit = async {
        wait_until_blocked(&tdb.pool, "%ORDER BY id FOR KEY SHARE%").await;
        request.commit().await.unwrap();
    };
    let rows = [row("second")];
    let (taken, ()) = tokio::join!(db.insert_run_file_roots(&new, &rows, Timestamp(0)), commit);
    assert!(
        matches!(taken, Err(DbError::SourceFilesDeleted)),
        "{taken:?}"
    );
    assert_eq!(db.run_file_roots(&new).await.unwrap().len(), 1);
    tdb.cleanup().await;
}

/// A rollback that would show files again stops and changes nothing, unless the operator
/// says so. Kills: the unfinished rows dropped without a word; a script that can be run
/// only once.
#[tokio::test]
async fn a_rollback_does_not_forget_an_unfinished_deletion() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    let first = include_str!("../../../rollback/0198_revert.sql");
    let revert = include_str!("../../../rollback/0197_revert.sql");
    assert_eq!(
        ask(&db, "d1", "src", RunFileKind::Logs).await,
        FileDeletionRequested::Accepted
    );
    let mut conn = tdb.pool.acquire().await.unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(first).execute(&mut *conn).await.unwrap();
    }
    let stopped = sqlx::raw_sql(revert).execute(&mut *conn).await.unwrap_err();
    assert!(
        stopped.to_string().contains("still being deleted"),
        "{stopped}"
    );
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM run_file_deletions")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(left, 1);

    sqlx::raw_sql("SET scarab.drop_unfinished_deletions = 'yes'")
        .execute(&mut *conn)
        .await
        .unwrap();
    for _ in 0..2 {
        sqlx::raw_sql(revert).execute(&mut *conn).await.unwrap();
    }
    drop(conn);
    db.migrate().await.expect("both run again");
    tdb.cleanup().await;
}
