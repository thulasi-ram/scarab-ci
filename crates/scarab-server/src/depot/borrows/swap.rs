//! The one transaction that replaces the rows of `depot_fence_borrows`.
//!
//! It locks the table against everybody, so it is short: the rows to keep are
//! in a temporary table before it asks for the lock, and every wait in it has an
//! end. `TRUNCATE` gives the disk back when it commits. A drain that is about to
//! write its rows waits for it.
//!
//! What it checks again **under the lock**, where nothing can change any more:
//! that this session holds expiry's pass lock, that no older server is there,
//! that the table is whole, that the records are those that were read, and that
//! each row to keep is there.

use std::time::Duration;

use sqlx::PgConnection;
use tokio::time::Instant;

use super::{check_marks, End, Options, Servers};
use crate::depot::workspaced::PACK_RECLAIM_ADVISORY_LOCK;

/// Rows sent by one statement.
const ROWS_AT_ONCE: usize = 5_000;

/// Records that may be new since the read, and their rows. All of them are
/// copied under the lock, so with more it is better to read again.
const NEW_RECORDS: usize = 500;
const NEW_ROWS: i64 = 200_000;

/// From the moment the table is locked until the `COMMIT` has answered. After
/// it the session is given up. Postgres does not notice that while a statement
/// runs, so each gets no more than what is left of this ([`until`]).
const LOCKED_AT_MOST: Duration = Duration::from_secs(25);

const LOCK_NOT_AVAILABLE: &str = "55P03";

/// What to write.
pub(crate) struct Plan {
    /// The records that were read, with their `posted_at`.
    pub records: Vec<(String, i64)>,
    /// Borrower, owner, and whether the borrower loses other rows.
    pub keep: Vec<(String, String, bool)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Swap {
    Done {
        rows: u64,
    },
    /// Somebody else uses the table.
    Busy,
    /// The records are no longer those that were read.
    Again(String),
}

/// Replace the rows by those of `plan` and those of records it does not know.
/// After an error, `db` may still be in the transaction and is not to be used
/// again.
pub(crate) async fn swap(
    db: &mut PgConnection,
    plan: &Plan,
    options: &Options,
) -> Result<Swap, End> {
    // At another level the statements below would not see what a drain wrote
    // while this waited for the lock, and `TRUNCATE` would take it away.
    begin(db).await?;
    send(db, plan).await?;
    for setting in [
        "SET LOCAL lock_timeout = '3s'",
        // The old table is large, and few of its rows are wanted.
        "SET LOCAL enable_seqscan = off",
        "SET LOCAL enable_hashjoin = off",
        "SET LOCAL enable_mergejoin = off",
    ] {
        run(db, setting).await?;
    }
    match run(
        db,
        "LOCK TABLE depot_fence_borrows IN ACCESS EXCLUSIVE MODE",
    )
    .await
    {
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.code().is_some_and(|c| c == LOCK_NOT_AVAILABLE) => {
            run(db, "ROLLBACK").await?;
            return Ok(Swap::Busy);
        }
        Err(e) => return Err(e.into()),
    }

    let mut committing = false;
    let end = Instant::now() + LOCKED_AT_MOST;
    let locked = replace(db, plan, options, end, &mut committing);
    let answer = match tokio::time::timeout_at(end, locked).await {
        Ok(answer) => answer,
        Err(_) => Err(End::Refused(format!(
            "the swap did not end within {} seconds",
            LOCKED_AT_MOST.as_secs()
        ))),
    };
    match answer {
        Ok(Swap::Again(why)) => {
            run(db, "ROLLBACK").await?;
            Ok(Swap::Again(why))
        }
        Err(End::Refused(why)) if committing => Err(End::Unknown(why)),
        other => other,
    }
}

/// The part under the lock.
async fn replace(
    db: &mut PgConnection,
    plan: &Plan,
    options: &Options,
    end: Instant,
    committing: &mut bool,
) -> Result<Swap, End> {
    until(db, end).await?;
    check_pass_lock(db).await?;
    until(db, end).await?;
    let servers = Servers::read(db).await?;
    if servers.unknown() && !options.servers_checked {
        return refuse(servers.refusal());
    }
    until(db, end).await?;
    check_marks(db).await?;

    until(db, end).await?;
    let gone: Option<String> = sqlx::query_scalar(
        "SELECT k.fence_key FROM borrows_read k \
         LEFT JOIN depot_drain_records r \
           ON r.fence_key = k.fence_key AND r.posted_at = k.posted_at \
         WHERE r.fence_key IS NULL LIMIT 1",
    )
    .persistent(false)
    .fetch_optional(&mut *db)
    .await?;
    if let Some(gone) = gone {
        return Ok(Swap::Again(format!("the record {gone} is gone")));
    }
    // Posted since, or not read because they are errors or older than the
    // epoch. Their rows stay as they are. Those without a row do not count:
    // error records have none, and there can be many.
    until(db, end).await?;
    let new: Vec<String> = sqlx::query_scalar(
        "SELECT r.fence_key FROM depot_drain_records r \
         LEFT JOIN borrows_read k ON k.fence_key = r.fence_key \
         WHERE k.fence_key IS NULL \
           AND (SELECT TRUE FROM depot_fence_borrows b \
                WHERE b.borrower_fence = r.fence_key LIMIT 1) \
         LIMIT $1",
    )
    .persistent(false)
    .bind(NEW_RECORDS as i64 + 1)
    .fetch_all(&mut *db)
    .await?;
    until(db, end).await?;
    let new_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM (SELECT 1 FROM depot_fence_borrows \
         WHERE borrower_fence = ANY($1) LIMIT $2) b",
    )
    .persistent(false)
    .bind(&new)
    .bind(NEW_ROWS + 1)
    .fetch_one(&mut *db)
    .await?;
    if new.len() > NEW_RECORDS || new_rows > NEW_ROWS {
        return Ok(Swap::Again(format!(
            "{} or more records came meanwhile, with {new_rows} rows",
            new.len()
        )));
    }

    // A record that lost rows earlier keeps its mark.
    until(db, end).await?;
    let kept = run(
        db,
        "CREATE TEMP TABLE borrows_rows ON COMMIT DROP AS \
         SELECT b.borrower_fence, b.owner_fence, b.run, b.created_at, \
                b.via_chain OR k.via_chain AS via_chain \
         FROM borrows_keep k \
         JOIN depot_fence_borrows b \
           ON b.borrower_fence = k.borrower_fence AND b.owner_fence = k.owner_fence",
    )
    .await?;
    if kept != plan.keep.len() as u64 {
        return refuse(format!(
            "{} rows were read and are to stay, and {kept} of them are there",
            plan.keep.len()
        ));
    }
    // Rows of borrowers without a record are left out: they hold nothing.
    until(db, end).await?;
    sqlx::query(
        "INSERT INTO borrows_rows \
         SELECT borrower_fence, owner_fence, run, created_at, via_chain \
         FROM depot_fence_borrows WHERE borrower_fence = ANY($1)",
    )
    .persistent(false)
    .bind(&new)
    .execute(&mut *db)
    .await?;
    until(db, end).await?;
    run(db, "TRUNCATE depot_fence_borrows").await?;
    until(db, end).await?;
    let rows = run(
        db,
        "INSERT INTO depot_fence_borrows \
             (borrower_fence, owner_fence, run, created_at, via_chain) \
         SELECT borrower_fence, owner_fence, run, created_at, via_chain FROM borrows_rows",
    )
    .await?;
    if rows != kept + new_rows as u64 {
        return refuse(format!(
            "{rows} rows were written instead of {}",
            kept + new_rows as u64
        ));
    }
    until(db, end).await?;
    run(
        db,
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
         VALUES ('#complete', '#complete', '', 0)",
    )
    .await?;
    #[cfg(test)]
    if let Some(sql) = options.faults.before_commit {
        run(db, sql).await?;
    }
    until(db, end).await?;
    *committing = true;
    run(db, "COMMIT").await?;
    Ok(Swap::Done { rows })
}

/// Let the next statement run, and the session wait for one, no longer than
/// until `end`. 0 would mean no limit.
async fn until(db: &mut PgConnection, end: Instant) -> Result<(), sqlx::Error> {
    let left = end.saturating_duration_since(Instant::now()).as_millis();
    sqlx::query(
        "SELECT set_config('statement_timeout', $1, TRUE), \
                set_config('idle_in_transaction_session_timeout', $1, TRUE)",
    )
    .persistent(false)
    .bind(left.max(1).to_string())
    .execute(db)
    .await?;
    Ok(())
}

/// Begin a transaction that sees what others commit meanwhile.
pub(super) async fn begin(db: &mut PgConnection) -> Result<(), End> {
    run(db, "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE").await?;
    let isolation: String = sqlx::query_scalar("SELECT current_setting('transaction_isolation')")
        .persistent(false)
        .fetch_one(&mut *db)
        .await?;
    if isolation != "read committed" {
        return refuse(format!("the transaction runs at {isolation}"));
    }
    Ok(())
}

/// Refuse when this session does not hold expiry's pass lock. Behind a pooler
/// that shares sessions, the lock can be another one's.
pub(super) async fn check_pass_lock(db: &mut PgConnection) -> Result<(), End> {
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_locks \
         WHERE locktype = 'advisory' AND granted AND pid = pg_backend_pid() \
           AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
           AND objsubid = 1 AND (classid::bigint << 32) | objid::bigint = $1)",
    )
    .persistent(false)
    .bind(PACK_RECLAIM_ADVISORY_LOCK)
    .fetch_one(&mut *db)
    .await?;
    if !held {
        return refuse(
            "this session does not hold the lock that keeps expiry off. Is there a connection \
             pooler in transaction mode? Connect to Postgres itself",
        );
    }
    Ok(())
}

/// Put the plan into temporary tables.
async fn send(db: &mut PgConnection, plan: &Plan) -> Result<(), sqlx::Error> {
    run(
        db,
        "CREATE TEMP TABLE borrows_read (fence_key TEXT PRIMARY KEY, posted_at BIGINT NOT NULL) \
         ON COMMIT DROP",
    )
    .await?;
    run(
        db,
        "CREATE TEMP TABLE borrows_keep (borrower_fence TEXT, owner_fence TEXT, \
         via_chain BOOLEAN NOT NULL, PRIMARY KEY (borrower_fence, owner_fence)) ON COMMIT DROP",
    )
    .await?;
    for some in plan.records.chunks(ROWS_AT_ONCE) {
        let keys: Vec<&str> = some.iter().map(|(key, _)| key.as_str()).collect();
        let posted: Vec<i64> = some.iter().map(|(_, posted)| *posted).collect();
        sqlx::query("INSERT INTO borrows_read SELECT * FROM unnest($1::text[], $2::bigint[])")
            .persistent(false)
            .bind(&keys)
            .bind(&posted)
            .execute(&mut *db)
            .await?;
    }
    for some in plan.keep.chunks(ROWS_AT_ONCE) {
        let borrowers: Vec<&str> = some.iter().map(|(b, _, _)| b.as_str()).collect();
        let owners: Vec<&str> = some.iter().map(|(_, o, _)| o.as_str()).collect();
        let lose: Vec<bool> = some.iter().map(|(_, _, loses)| *loses).collect();
        sqlx::query(
            "INSERT INTO borrows_keep SELECT * FROM unnest($1::text[], $2::text[], $3::bool[])",
        )
        .persistent(false)
        .bind(&borrowers)
        .bind(&owners)
        .bind(&lose)
        .execute(&mut *db)
        .await?;
    }
    run(db, "ANALYZE borrows_read").await?;
    run(db, "ANALYZE borrows_keep").await?;
    Ok(())
}

/// Run one statement and answer how many rows it wrote. Not kept prepared: the
/// temporary tables are others at the next try.
pub(super) async fn run(db: &mut PgConnection, sql: &str) -> Result<u64, sqlx::Error> {
    let done = sqlx::query(sql).persistent(false).execute(db).await?;
    Ok(done.rows_affected())
}

pub(super) fn refuse<T>(why: impl Into<String>) -> Result<T, End> {
    Err(End::Refused(why.into()))
}
