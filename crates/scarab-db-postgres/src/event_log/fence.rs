//! Up to which row a log can be read without missing one that commits later.
//!
//! A `BIGSERIAL` number is handed out at the INSERT and seen by others at the
//! commit, so row 101 can be there while row 100 is not. A reader that keeps
//! only "the last number I read" would pass row 100 for good.
//!
//! Three facts of Postgres answer it:
//!
//! 1. an INSERT takes a `RowExclusiveLock` on its table before it computes
//!    `nextval`, and keeps it until the transaction ends;
//! 2. a transaction can be seen, or is rolled back, before its locks go;
//! 3. a sequence with a cache of 1 hands its numbers out in rising order.
//!
//! So: take the highest committed row, then, in a later statement, list who
//! holds that lock. Whoever can still commit a lower number is in the list.
//! Once none of them is left, every row up to that one can be seen by the next
//! statement. Those who came later have higher numbers and do not matter.
//!
//! Each log has its own mark, so a slow write to one does not hold another.

use std::future::{ready, Future};
use std::sync::atomic::{AtomicU64, Ordering};

use scarab_engine::DbError;
use sqlx::{PgPool, Row};

use crate::db_err;

/// A log that a reader follows by `seq`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventLog {
    /// `events`: what happened to each Run.
    Runs,
    /// `org_security_events`: the audit log.
    Security,
    /// `sign_ins`.
    SignIns,
}

impl EventLog {
    pub const ALL: [EventLog; 3] = [EventLog::Runs, EventLog::Security, EventLog::SignIns];

    /// What it is called in the relay's tables, in an event's id and in a
    /// metric. An event's id must not change, so neither may these.
    pub fn name(self) -> &'static str {
        match self {
            EventLog::Runs => "run",
            EventLog::Security => "security",
            EventLog::SignIns => "sign_in",
        }
    }

    /// Its table, which has the columns `seq` and `at`.
    pub fn table(self) -> &'static str {
        match self {
            EventLog::Runs => "events",
            EventLog::Security => "org_security_events",
            EventLog::SignIns => "sign_ins",
        }
    }

    /// How many rows this process could not write while what they record was
    /// done. Whoever logs such an error counts it ([`count_lost`](Self::count_lost)).
    /// A change that is refused when its row cannot be written loses none, and a
    /// process killed between the two counts nothing. It is counted before the
    /// transaction commits: a commit that then fails is counted too.
    pub fn lost(self) -> u64 {
        LOST[self as usize].load(Ordering::Relaxed)
    }

    pub(crate) fn count_lost(self) {
        LOST[self as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// [`EventLog::lost`], by log.
static LOST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// One row of a log, by its number and its time. After a failover that lost
/// the last commits, Postgres hands their numbers out again: `seq` alone would
/// name another row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogPoint {
    pub seq: i64,
    pub at: i64,
}

/// The highest committed row of a log, and who was writing to it then.
#[derive(Debug, Clone)]
pub struct EventLogMark {
    log: EventLog,
    row: LogPoint,
    /// The virtual transaction ids of the first writers.
    writers: Vec<String>,
}

/// What [`EventLogMark::read`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkedRows {
    /// A writer from before the mark is still open: ask again later. The
    /// server processes to look for in `pg_stat_activity`; `None` is a
    /// prepared transaction, which has none.
    Writing(Vec<Option<i32>>),
    /// The marked row is gone, or is another one now: take a new mark.
    Gone,
    /// The numbers of the rows, lowest first. No other row will appear among
    /// them, or between them and the mark when they are fewer than the limit.
    Rows(Vec<i64>),
}

/// A transaction with the lock of an INSERT on the log.
struct Writer {
    transaction: String,
    pid: Option<i32>,
}

impl EventLogMark {
    /// Mark the end of `log` as it is now; `None` for an empty one.
    pub async fn take(pool: &PgPool, log: EventLog) -> Result<Option<Self>, DbError> {
        Self::take_with_pause(pool, log, ready(())).await
    }

    /// [`take`](Self::take), with `pause` run between its two statements. For
    /// the test of their order.
    #[doc(hidden)]
    pub async fn take_with_pause(
        pool: &PgPool,
        log: EventLog,
        pause: impl Future<Output = ()>,
    ) -> Result<Option<Self>, DbError> {
        let highest = format!(
            "SELECT seq, at FROM {} ORDER BY seq DESC LIMIT 1",
            log.table()
        );
        let Some(row) = sqlx::query(&highest)
            .fetch_optional(pool)
            .await
            .map_err(db_err)?
        else {
            return Ok(None);
        };
        // A statement of its own, after the one above: the other way round, a
        // transaction could start in between and commit a lower number.
        pause.await;
        let writers = open_writers(pool, log).await?;
        Ok(Some(EventLogMark {
            log,
            row: LogPoint {
                seq: row.try_get("seq").map_err(db_err)?,
                at: row.try_get("at").map_err(db_err)?,
            },
            writers: writers.into_iter().map(|w| w.transaction).collect(),
        }))
    }

    /// The marked row's number.
    pub fn seq(&self) -> i64 {
        self.row.seq
    }

    pub(super) fn log(&self) -> EventLog {
        self.log
    }

    pub(super) fn row(&self) -> LogPoint {
        self.row
    }

    /// The first `limit` rows after `after`, up to the mark, once no writer
    /// from before it is left.
    pub async fn read(&self, pool: &PgPool, after: i64, limit: i64) -> Result<MarkedRows, DbError> {
        self.read_with_pause(pool, after, limit, ready(())).await
    }

    /// [`read`](Self::read), with `pause` run between its two statements. For
    /// the test of their order.
    #[doc(hidden)]
    pub async fn read_with_pause(
        &self,
        pool: &PgPool,
        after: i64,
        limit: i64,
        pause: impl Future<Output = ()>,
    ) -> Result<MarkedRows, DbError> {
        if !self.writers.is_empty() {
            // `PREPARE TRANSACTION` changes the name of a transaction that
            // stays open, so one with no process may be any of the first.
            let still: Vec<Option<i32>> = open_writers(pool, self.log)
                .await?
                .into_iter()
                .filter(|w| w.pid.is_none() || self.writers.contains(&w.transaction))
                .map(|w| w.pid)
                .collect();
            if !still.is_empty() {
                return Ok(MarkedRows::Writing(still));
            }
        }
        pause.await;
        // A later statement than the one above: a writer that commits between
        // the two is then seen here, and the other way round it is missed.
        //
        // One statement, so the rows and the marked row are seen together. A
        // new transaction that holds a number handed out twice is not among
        // the first writers; the marked row's absence tells of it.
        let table = self.log.table();
        let rows = format!(
            "SELECT pg_is_in_recovery() AS standby,
                    EXISTS (SELECT 1 FROM {table} WHERE seq = $2 AND at = $3) AS stands,
                    ARRAY(SELECT seq FROM {table} WHERE seq > $1 AND seq <= $2
                          ORDER BY seq LIMIT $4) AS seqs"
        );
        let row = sqlx::query(&rows)
            .bind(after)
            .bind(self.row.seq)
            .bind(self.row.at)
            .bind(limit)
            .fetch_one(pool)
            .await
            .map_err(db_err)?;
        refuse_standby(row.try_get("standby").map_err(db_err)?)?;
        if !row.try_get::<bool, _>("stands").map_err(db_err)? {
            return Ok(MarkedRows::Gone);
        }
        Ok(MarkedRows::Rows(row.try_get("seqs").map_err(db_err)?))
    }
}

/// Who may still commit a row to `log` whose number is already handed out.
async fn open_writers(pool: &PgPool, log: EventLog) -> Result<Vec<Writer>, DbError> {
    // The outer join keeps one row when nobody writes: it says whether this is
    // a standby, which lists none of the primary's writers.
    let rows = sqlx::query(
        "SELECT s.standby, l.virtualtransaction, l.pid
           FROM (SELECT pg_is_in_recovery() AS standby) s
           LEFT JOIN pg_locks l
             ON l.locktype = 'relation' AND l.mode = 'RowExclusiveLock' AND l.granted
            AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database())
            AND l.relation = $1::text::regclass",
    )
    .bind(log.table())
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let mut writers = Vec::new();
    for row in rows {
        refuse_standby(row.try_get("standby").map_err(db_err)?)?;
        let transaction: Option<String> = row.try_get("virtualtransaction").map_err(db_err)?;
        if let Some(transaction) = transaction {
            let pid = row.try_get("pid").map_err(db_err)?;
            writers.push(Writer { transaction, pid });
        }
    }
    Ok(writers)
}

fn refuse_standby(standby: bool) -> Result<(), DbError> {
    if standby {
        return Err(DbError::Other(
            "this Postgres is a standby: it does not know who is writing on the primary, so no \
             row of a log is known to be final"
                .into(),
        ));
    }
    Ok(())
}
