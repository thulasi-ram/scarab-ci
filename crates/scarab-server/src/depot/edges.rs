//! What every reader of `depot_fence_borrows` that decides on a deletion has to
//! know (migration 0165).
//!
//! `depot repair-records` replaces the rows with a `TRUNCATE`. A statement whose
//! snapshot is older than that finds the table empty, which reads as "nobody
//! borrows anything". So such a reader asks [`IS_COMPLETE_SQL`] **in the same
//! statement** and stops on `false`.

use std::time::Duration;

use sqlx::PgConnection;
use tokio::time::Instant;

/// Whether the statement it is part of sees the table whole.
pub(crate) const IS_COMPLETE_SQL: &str = "EXISTS (SELECT 1 FROM depot_fence_borrows \
     WHERE borrower_fence = '#complete' AND owner_fence = '#complete')";

/// The mark of a version that computes the rows of borrowers anew one by one.
/// None does: `depot repair-records --mode exact` writes them all in one transaction.
/// Between two steps of such a one no row may be dropped because its owner leads
/// to the same fence: that owner's rows change.
pub(crate) const RECOMPUTING: &str = "#recomputing";

/// A mark other than `#complete`, if there is one. It goes from borrower to
/// borrower in the primary key's index: a range of all that start with `#`
/// needs the C collation, and the table can have millions of rows.
pub(crate) async fn other_mark(db: &mut PgConnection) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "WITH RECURSIVE borrowers (fence) AS ( \
             (SELECT borrower_fence FROM depot_fence_borrows ORDER BY borrower_fence LIMIT 1) \
             UNION ALL \
             SELECT (SELECT n.borrower_fence FROM depot_fence_borrows n \
                     WHERE n.borrower_fence > b.fence ORDER BY n.borrower_fence LIMIT 1) \
             FROM borrowers b WHERE b.fence IS NOT NULL) \
         SELECT fence FROM borrowers \
         WHERE starts_with(fence, '#') AND fence <> '#complete' LIMIT 1",
    )
    .persistent(false)
    .fetch_optional(db)
    .await
}

/// Whether migration 0165 is applied. Before that every statement about the
/// marks fails, and says so in words that help nobody.
async fn is_migrated(db: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_attribute \
         WHERE attrelid = to_regclass('depot_fence_borrows') AND attname = 'via_chain' \
           AND NOT attisdropped)",
    )
    .fetch_one(db)
    .await
}

/// How long a command waits for migration 0165, and how often it looks. The
/// chart starts its Job beside the server that migrates.
#[derive(Debug, Clone)]
pub(crate) struct MigrationWait {
    pub at_most: Duration,
    pub every: Duration,
}

impl Default for MigrationWait {
    fn default() -> Self {
        Self {
            at_most: Duration::from_secs(600),
            every: Duration::from_secs(5),
        }
    }
}

/// Whether migration 0165 is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Migrated {
    Before,
    /// It came during the wait, so an upgrade is going on.
    Meanwhile,
    No,
}

/// Wait for migration 0165. Between two looks `db` is idle, without a
/// transaction, and a look reads the catalog without a lock on the table, so
/// nothing here holds the migration up.
pub(crate) async fn wait_for_migration(
    db: &mut PgConnection,
    wait: &MigrationWait,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<Migrated, sqlx::Error> {
    if is_migrated(db).await? {
        return Ok(Migrated::Before);
    }
    out(format!(
        "Waiting up to {} minutes for a server of this version to start and migrate the database.",
        wait.at_most.as_secs() / 60
    ));
    let until = Instant::now() + wait.at_most;
    while Instant::now() < until {
        tokio::time::sleep(wait.every).await;
        if is_migrated(db).await? {
            return Ok(Migrated::Meanwhile);
        }
    }
    Ok(Migrated::No)
}

/// What to say after [`Migrated::No`].
pub(crate) const NOT_MIGRATED: &str = "no server of this version has started on this database \
     yet. Start one, and run this again when it is ready";

/// The error of a reader that does not see the table whole.
pub(crate) fn incomplete() -> sqlx::Error {
    sqlx::Error::Protocol(
        "depot_fence_borrows has no row '#complete': the table was read while `depot repair-records` \
         replaced it, or it was emptied or restored from a backup of that moment. Nothing may be \
         deleted by what it says"
            .to_string(),
    )
}
