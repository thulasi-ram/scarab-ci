//! The one transaction in which `--mode exact` changes the rows.
//!
//! It does not lock the table, so no drain waits for it, and expiry's pass lock
//! keeps expiry away. Even a pass without that lock is safe: it takes
//! `FOR UPDATE` on the packs of what it wants to delete before it asks who
//! borrows from it, and this holds `FOR SHARE` on those that the new rows lead
//! to. So it waits and sees the new rows, or this finds the packs gone.
//!
//! What was read is compared again: the records, all their rows, and the packs
//! whose bytes were hashed.

use std::collections::BTreeSet;
use std::time::Duration;

use futures::TryStreamExt as _;
use sqlx::PgConnection;

use super::needs::{Change, Rows};
use super::swap::{begin, check_pass_lock, refuse, run};
use super::{check_marks, rows_of_records, End, Options, ROW_BYTES, SWAP_ROOM};
use crate::depot::verify::{Record, Stored};

/// Rows sent by one statement.
const ROWS_AT_ONCE: usize = 5_000;

/// From `BEGIN` until the `COMMIT` has answered. Meanwhile vacuum cannot clean
/// up what others delete.
const AT_MOST: Duration = Duration::from_secs(600);

/// What the change can take of the disk: a new row takes its place and one and
/// a half times that in the WAL, a deleted one half (measured).
pub(super) fn needs_of(change: &Change<'_>) -> u64 {
    let (delete, insert) = (change.delete.len() as u64, change.insert.len() as u64);
    SWAP_ROOM + insert * ROW_BYTES * 3 + delete * ROW_BYTES
}

/// What the change rests on.
pub(super) struct Basis<'a> {
    /// The records that were walked.
    pub records: &'a [Record],
    /// The rows at the start.
    pub rows: &'a Rows,
    /// The packs that the new rows lead to.
    pub packs: &'a BTreeSet<Stored>,
}

/// Make the change. After an error, `db` may still be in the transaction and is
/// not to be used again.
pub(super) async fn write(
    db: &mut PgConnection,
    basis: &Basis<'_>,
    change: &Change<'_>,
    options: &Options,
) -> Result<(), End> {
    let mut committing = false;
    let written = replace(db, basis, change, options, &mut committing);
    let answer = match tokio::time::timeout(AT_MOST, written).await {
        Ok(answer) => answer,
        Err(_) => refuse(format!(
            "the write did not end within {} seconds",
            AT_MOST.as_secs()
        )),
    };
    match answer {
        Err(End::Refused(why)) if committing => Err(End::Unknown(why)),
        other => other,
    }
}

async fn replace(
    db: &mut PgConnection,
    basis: &Basis<'_>,
    change: &Change<'_>,
    options: &Options,
    committing: &mut bool,
) -> Result<(), End> {
    begin(db).await?;
    for setting in [
        "SET LOCAL lock_timeout = '3s'",
        "SET LOCAL statement_timeout = '60s'",
        "SET LOCAL idle_in_transaction_session_timeout = '60s'",
    ] {
        run(db, setting).await?;
    }
    check_pass_lock(db).await?;
    check_marks(db).await?;
    lock_packs(db, basis.packs).await?;
    check_records(db, basis.records).await?;
    check_rows(db, basis).await?;

    let mut deleted = 0;
    for some in change.delete.chunks(ROWS_AT_ONCE) {
        let (borrowers, owners): (Vec<&str>, Vec<&str>) = some.iter().copied().unzip();
        let done = sqlx::query(
            "DELETE FROM depot_fence_borrows b USING unnest($1::text[], $2::text[]) AS d(b, o) \
             WHERE b.borrower_fence = d.b AND b.owner_fence = d.o",
        )
        .bind(&borrowers)
        .bind(&owners)
        .execute(&mut *db)
        .await?;
        deleted += done.rows_affected();
    }
    let mut inserted = 0;
    for some in change.insert.chunks(ROWS_AT_ONCE) {
        let (borrowers, owners): (Vec<&str>, Vec<&str>) = some.iter().copied().unzip();
        let done = sqlx::query(
            "INSERT INTO depot_fence_borrows \
                 (borrower_fence, owner_fence, run, created_at, via_chain) \
             SELECT r.fence_key, i.o, r.run, r.posted_at, FALSE \
             FROM unnest($1::text[], $2::text[]) AS i(b, o) \
             JOIN depot_drain_records r ON r.fence_key = i.b",
        )
        .bind(&borrowers)
        .bind(&owners)
        .execute(&mut *db)
        .await?;
        inserted += done.rows_affected();
    }
    let want = (change.delete.len() as u64, change.insert.len() as u64);
    if (deleted, inserted) != want {
        return refuse(format!(
            "{deleted} rows were deleted and {inserted} written instead of {} and {}",
            want.0, want.1
        ));
    }
    #[cfg(test)]
    if let Some(sql) = options.faults.before_commit {
        run(db, sql).await?;
    }
    #[cfg(not(test))]
    let _ = options;
    *committing = true;
    run(db, "COMMIT").await?;
    Ok(())
}

/// Each pack that was hashed is still there, committed, and stays until the
/// `COMMIT`.
async fn lock_packs(db: &mut PgConnection, packs: &BTreeSet<Stored>) -> Result<(), End> {
    let packs: Vec<&Stored> = packs.iter().collect();
    for some in packs.chunks(ROWS_AT_ONCE) {
        let keys: Vec<&str> = some.iter().map(|stored| stored.pack.as_str()).collect();
        let there: Vec<(String, String)> = sqlx::query_as(
            "SELECT pack_key, fence_key FROM depot_packs \
             WHERE pack_key = ANY($1) AND committed ORDER BY pack_key FOR SHARE",
        )
        .bind(&keys)
        .fetch_all(&mut *db)
        .await?;
        let there: BTreeSet<Stored> = there
            .into_iter()
            .map(|(pack, fence)| Stored { pack, fence })
            .collect();
        if let Some(gone) = some.iter().find(|stored| !there.contains(**stored)) {
            return refuse(format!(
                "the pack {} is no longer what it was when it was read",
                gone.pack
            ));
        }
    }
    Ok(())
}

async fn check_records(db: &mut PgConnection, records: &[Record]) -> Result<(), End> {
    for some in records.chunks(ROWS_AT_ONCE) {
        let keys: Vec<&str> = some.iter().map(|r| r.fence_key.as_str()).collect();
        let posted: Vec<i64> = some.iter().map(|r| r.posted_at).collect();
        let there: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM unnest($1::text[], $2::bigint[]) AS w(fence_key, posted_at) \
             JOIN depot_drain_records r USING (fence_key, posted_at)",
        )
        .bind(&keys)
        .bind(&posted)
        .fetch_one(&mut *db)
        .await?;
        if there != some.len() as i64 {
            return refuse("records went or changed during the read");
        }
    }
    Ok(())
}

/// The records that were walked have the rows they had, and no other has a
/// flagged one: it could count on rows that change.
async fn check_rows(db: &mut PgConnection, basis: &Basis<'_>) -> Result<(), End> {
    let walked: BTreeSet<&str> = basis.records.iter().map(|r| r.fence_key.as_str()).collect();
    let expected: usize = walked.iter().map(|&r| basis.rows.rows_of(r)).sum();
    let mut same = 0;
    let mut rows = rows_of_records(db);
    while let Some((borrower, owner, flagged)) = rows.try_next().await? {
        let was_walked = walked.contains(borrower.as_str());
        if was_walked && basis.rows.has(&borrower, &owner, flagged) {
            same += 1;
        } else if was_walked || flagged {
            return refuse(format!(
                "the rows of the record {borrower} changed during the read"
            ));
        }
    }
    if same != expected {
        return refuse(format!(
            "{} rows went during the read",
            expected.saturating_sub(same)
        ));
    }
    Ok(())
}
