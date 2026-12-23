//! What every reader of `depot_fence_borrows` that decides on a deletion has to
//! know (migration 0165).
//!
//! `depot borrows` replaces the rows with a `TRUNCATE`. A statement whose
//! snapshot is older than that finds the table empty, which reads as "nobody
//! borrows anything". So such a reader asks [`IS_COMPLETE_SQL`] **in the same
//! statement** and stops on `false`.

use sqlx::PgConnection;

/// Whether the statement it is part of sees the table whole.
pub(crate) const IS_COMPLETE_SQL: &str = "EXISTS (SELECT 1 FROM depot_fence_borrows \
     WHERE borrower_fence = '#complete' AND owner_fence = '#complete')";

/// The mark of somebody who has begun to compute the rows of single borrowers
/// anew, by what each needs. Nothing does yet. From then on a row may no longer
/// be dropped because its owner leads to the same fence: that owner's rows
/// change.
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
pub(crate) async fn is_migrated(db: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_attribute \
         WHERE attrelid = to_regclass('depot_fence_borrows') AND attname = 'via_chain' \
           AND NOT attisdropped)",
    )
    .fetch_one(db)
    .await
}

/// What to say when [`is_migrated`] is false.
pub(crate) const NOT_MIGRATED: &str = "no server of this version has started on this database \
     yet. Start one, and run this again when it is ready";

/// The error of a reader that does not see the table whole.
pub(crate) fn incomplete() -> sqlx::Error {
    sqlx::Error::Protocol(
        "depot_fence_borrows has no row '#complete': the table was read while `depot borrows` \
         replaced it, or it was emptied or restored from a backup of that moment. Nothing may be \
         deleted by what it says"
            .to_string(),
    )
}
