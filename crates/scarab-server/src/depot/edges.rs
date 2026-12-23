//! What every reader of `depot_fence_borrows` that decides on a deletion has to
//! know (migration 0165).
//!
//! `depot borrows` replaces the rows with a `TRUNCATE`. A statement whose
//! snapshot is older than that finds the table empty, which reads as "nobody
//! borrows anything". So such a reader asks [`IS_COMPLETE_SQL`] **in the same
//! statement** and stops on `false`.

/// Whether the statement it is part of sees the table whole.
pub(crate) const IS_COMPLETE_SQL: &str = "EXISTS (SELECT 1 FROM depot_fence_borrows \
     WHERE borrower_fence = '#complete' AND owner_fence = '#complete')";

/// Whether somebody has begun to compute the rows of single borrowers anew, by
/// what each needs. Nothing does yet. From then on a row may no longer be
/// dropped because its owner leads to the same fence: that owner's rows change.
pub(crate) const IS_RECOMPUTING_SQL: &str = "EXISTS (SELECT 1 FROM depot_fence_borrows \
     WHERE borrower_fence = '#recomputing' AND owner_fence = '#recomputing')";

/// The error of a reader that does not see the table whole.
pub(crate) fn incomplete() -> sqlx::Error {
    sqlx::Error::Protocol(
        "depot_fence_borrows has no row '#complete': the table was read while `depot borrows` \
         replaced it, or it was emptied or restored from a backup of that moment. Nothing may be \
         deleted by what it says"
            .to_string(),
    )
}
