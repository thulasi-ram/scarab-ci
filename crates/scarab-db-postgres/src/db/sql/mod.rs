//! The statements written so that Postgres can use a partial index, by table.
//! Public so a test can read the plan of the text the store sends.

/// The statuses of a Run that ended: the predicate of `runs_active_idx` and of
/// `runs_finished_idx`, word for word.
macro_rules! ended {
    () => {
        "('succeeded', 'failed', 'cancelled', 'dead_lettered')"
    };
}

pub mod file_deletions;
pub mod outbox;
pub mod retention;
pub mod run_expiry;
pub mod runs;
