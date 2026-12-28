//! The sign-in log (`sign_ins`) on real Postgres: written with the session it
//! is about, never in the session's way, read newest first, and pruned.
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::time::Duration;

use crate::common::{fresh_db, TestDb};
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    session_id_hash, LoginKind, Principal, Session, SessionStore, SignInFilter, SignInKind,
    SignInLog, SignInRecord, SignInRefusal,
};

async fn world() -> Option<(TestDb, PostgresDb)> {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    Some((tdb, db))
}

fn session(id: &str, subject: &str, created_at: i64) -> Session {
    Session {
        id: id.into(),
        principal: Principal::unpinned(subject, None, vec![]),
        expires_at: created_at + 10_000,
        csrf_hash: String::new(),
        created_at,
        login_kind: LoginKind::Browser,
    }
}

fn refused(at: i64) -> SignInRecord {
    let reason = SignInRefusal::CodeRefused;
    SignInRecord::refused(reason, Some("github"), LoginKind::Api, 7, at)
}

async fn log(db: &PostgresDb, filter: SignInFilter) -> Vec<SignInRecord> {
    db.list_sign_ins(&filter).await.unwrap()
}

/// Everything in the log, newest first, without `seq`.
async fn all(db: &PostgresDb) -> Vec<SignInRecord> {
    let filter = SignInFilter {
        limit: 100,
        ..Default::default()
    };
    let rows = log(db, filter).await;
    rows.into_iter()
        .map(|r| SignInRecord { seq: 0, ..r })
        .collect()
}

/// Kills: a sign-out that does not name the person or its session, a row for a
/// logout with an id nobody has or of a session that expired before, and a
/// filter or a page that loses a row.
#[tokio::test]
async fn a_session_leaves_a_row_when_it_starts_and_when_it_ends() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    db.put(&session("sid-1", "amy", 1_000), Some("github"))
        .await
        .unwrap();
    db.delete("sid-1", 2_000).await.unwrap();
    db.delete("sid-1", 3_000).await.unwrap();
    db.delete("never-issued", 3_000).await.unwrap();
    let expired = session("sid-old", "amy", 1_000);
    db.put(&expired, Some("github")).await.unwrap();
    sqlx::query("DELETE FROM sign_ins WHERE session_hash = $1")
        .bind(session_id_hash("sid-old"))
        .execute(&tdb.pool)
        .await
        .unwrap();
    db.delete("sid-old", expired.expires_at).await.unwrap();
    assert_eq!(db.get("sid-old").await.unwrap(), None);
    db.append_refused(&refused(4_000)).await.unwrap();
    db.put(&session("sid-2", "bob", 5_000), None).await.unwrap();

    let row = |at, kind: SignInKind, principal: &str, sid: &str| SignInRecord {
        seq: 0,
        at,
        kind: kind.as_str().into(),
        principal_id: Some(principal.into()),
        provider: None,
        login_kind: Some("browser".into()),
        reason: None,
        count: 1,
        session_hash: Some(session_id_hash(sid)),
    };
    let bob = row(5_000, SignInKind::SignedIn, "bob", "sid-2");
    let out = row(2_000, SignInKind::SignedOut, "amy", "sid-1");
    let amy = SignInRecord {
        provider: Some("github".into()),
        ..row(1_000, SignInKind::SignedIn, "amy", "sid-1")
    };
    assert_eq!(
        all(&db).await,
        [bob.clone(), refused(4_000), out.clone(), amy.clone()]
    );

    let of_amy = SignInFilter {
        principals: vec!["amy".into(), "amy-before-a-link".into()],
        limit: 1,
        ..Default::default()
    };
    let first = log(&db, of_amy.clone()).await;
    assert_eq!(first[0].kind, out.kind);
    let next = SignInFilter {
        before_seq: Some(first[0].seq),
        limit: 10,
        ..of_amy
    };
    let next = log(&db, next).await;
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].kind, amy.kind);
    let only_refused = SignInFilter {
        kind: Some(SignInKind::Refused),
        limit: 10,
        ..Default::default()
    };
    assert_eq!(log(&db, only_refused).await.len(), 1);
    tdb.cleanup().await;
}

/// While another session holds the log, and once the table is gone, people
/// still sign in and out. Kills: the row in the session's own statement, and
/// an append or a sweep with no lock timeout.
#[tokio::test]
async fn a_log_that_cannot_be_written_stops_neither_a_sign_in_nor_a_sign_out() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    let old = session("sid-old", "amy", 1_000);
    db.put(&old, None).await.unwrap();
    let written = all(&db).await;

    let mut holder = tdb.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE sign_ins IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let new = session("sid-new", "bob", 2_000);
    let row = refused(2_000);
    let all_four = async {
        tokio::join!(
            db.put(&new, None),
            db.delete("sid-old", 2_000),
            db.append_refused(&row),
            db.delete_sign_ins_before(2_000, 10)
        )
    };
    let (put, deleted, appended, swept) = tokio::time::timeout(Duration::from_secs(30), all_four)
        .await
        .expect("they answer while the log is held");
    put.unwrap();
    deleted.unwrap();
    assert!(appended.is_err(), "{appended:?}");
    assert!(swept.is_err(), "{swept:?}");
    holder.rollback().await.unwrap();
    assert_eq!(db.get("sid-new").await.unwrap(), Some(new));
    assert_eq!(db.get("sid-old").await.unwrap(), None);
    assert_eq!(all(&db).await, written);

    sqlx::query("DROP TABLE sign_ins")
        .execute(&tdb.pool)
        .await
        .unwrap();
    db.put(&old, None).await.unwrap();
    db.delete("sid-new", 3_000).await.unwrap();
    assert_eq!(db.get("sid-old").await.unwrap(), Some(old));
    assert_eq!(db.get("sid-new").await.unwrap(), None);
    tdb.cleanup().await;
}

/// Kills: a cutoff that takes the row at it, and a batch that reads past its
/// limit.
#[tokio::test]
async fn the_sweep_deletes_only_old_rows_among_the_oldest() {
    let Some((tdb, db)) = world().await else {
        return;
    };
    for at in [100, 199, 200, 150] {
        db.append_refused(&refused(at)).await.unwrap();
    }
    assert_eq!(db.delete_sign_ins_before(200, 1).await.unwrap(), 1);
    // Of the three left the oldest two are read: 199 goes, 200 stays.
    assert_eq!(db.delete_sign_ins_before(200, 2).await.unwrap(), 1);
    let left: Vec<i64> = all(&db).await.iter().map(|r| r.at).collect();
    assert_eq!(left, [150, 200]);
    tdb.cleanup().await;
}
