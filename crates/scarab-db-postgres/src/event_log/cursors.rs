//! How far a receiver has been sent each log, and what comes next for it.
//!
//! The place is kept in Postgres alone. A reader that remembered it would, after
//! a failover to a standby that was behind, pass the rows that got the lost
//! rows' numbers.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};

use scarab_engine::DbError;
use scarab_identity::{SecurityEvent, SignInRecord};

use super::fence::{EventLog, EventLogMark, LogPoint, MarkedRows};
use super::security_events::{event_from_row, EVENT_COLUMNS};
use crate::{db_err, PostgresDb};

/// The places of one receiver, by its name.
#[derive(Debug, Clone)]
pub struct EventCursors {
    pool: PgPool,
    sink: String,
}

/// Where a receiver stands in one log, and how much is left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPlace {
    pub log: EventLog,
    /// The last row that needs no more work.
    pub seq: i64,
    /// The log's highest row; `0` for an empty log.
    pub end: i64,
    /// When the first row after `seq` was written.
    pub next_at: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct LogRow {
    pub point: LogPoint,
    pub record: LogRecord,
}

#[derive(Debug, Clone)]
pub enum LogRecord {
    Run {
        run: String,
        /// `None`: of a kind that was not asked for.
        payload: Option<Value>,
    },
    Security(Box<SecurityEvent>),
    SignIn(SignInRecord),
}

/// Which entries of the Run log are read whole. The log is large, and most of
/// it is not sent.
#[derive(Debug, Clone, Copy)]
pub struct RunEntries {
    /// Variants of `EventPayload`, by the names they are stored under.
    pub variants: &'static [&'static str],
    /// The `event` of `Raw` entries.
    pub raw: &'static [&'static str],
}

/// What [`EventCursors::next_rows`] found.
#[derive(Debug, Clone)]
pub enum NextRows {
    /// See [`MarkedRows::Writing`].
    Writing(Vec<Option<i32>>),
    /// See [`MarkedRows::Gone`].
    Gone,
    /// Lowest first.
    Rows(Vec<LogRow>),
}

/// What became of the row a place moves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Passed {
    /// The receiver took its event, or it has none.
    Done,
    /// The receiver refused its event, with this status or without an answer,
    /// and took a stand-in.
    StandIn(Option<u16>),
}

/// What an event says of its Run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunLabel {
    pub org: Option<String>,
    pub project: Option<String>,
    pub number: Option<i64>,
    /// The Pipeline file's path.
    pub pipeline: Option<String>,
    pub git_ref: Option<String>,
    pub sha: Option<String>,
}

impl PostgresDb {
    /// The places of the receiver called `sink`.
    pub fn event_cursors(&self, sink: &str) -> EventCursors {
        EventCursors {
            pool: self.pool().clone(),
            sink: sink.to_string(),
        }
    }
}

impl EventCursors {
    /// Give the receiver a place in each log it has none in: the start of the
    /// log, or its end. `true` when one was new.
    pub async fn start(&self, from_beginning: bool, now: i64) -> Result<bool, DbError> {
        let mut new = false;
        for log in EventLog::ALL {
            let made = sqlx::query(&format!(
                "INSERT INTO event_relay_cursors (sink, log, seq, updated_at)
                 SELECT $1::text, $2::text,
                        CASE WHEN $3::boolean THEN 0 ELSE COALESCE(max(seq), 0) END, $4::bigint
                   FROM {}
                 ON CONFLICT (sink, log) DO NOTHING",
                log.table()
            ))
            .bind(&self.sink)
            .bind(log.name())
            .bind(from_beginning)
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
            new |= made.rows_affected() > 0;
        }
        Ok(new)
    }

    /// Where the receiver stands in each log it has a place in.
    pub async fn places(&self) -> Result<Vec<LogPlace>, DbError> {
        let of_log = |log: EventLog| {
            let (name, table) = (log.name(), log.table());
            format!(
                "SELECT c.log, c.seq,
                        (SELECT COALESCE(max(seq), 0) FROM {table}) AS last,
                        (SELECT at FROM {table} WHERE seq > c.seq ORDER BY seq LIMIT 1) AS next_at
                   FROM event_relay_cursors c WHERE c.sink = $1 AND c.log = '{name}'"
            )
        };
        let query = EventLog::ALL.map(of_log).join(" UNION ALL ");
        let rows = sqlx::query(&query)
            .bind(&self.sink)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut places = Vec::new();
        for row in rows {
            let name: String = row.get("log");
            let Some(log) = EventLog::ALL.into_iter().find(|l| l.name() == name) else {
                continue;
            };
            places.push(LogPlace {
                log,
                seq: row.get("seq"),
                end: row.get("last"),
                next_at: row.get("next_at"),
            });
        }
        Ok(places)
    }

    /// Mark the end of `log`; `None` for an empty one.
    pub async fn mark(&self, log: EventLog) -> Result<Option<EventLogMark>, DbError> {
        EventLogMark::take(&self.pool, log).await
    }

    /// The first `limit` rows after `after`, up to `mark`.
    pub async fn next_rows(
        &self,
        mark: &EventLogMark,
        after: i64,
        limit: i64,
        entries: RunEntries,
    ) -> Result<NextRows, DbError> {
        let seqs = match mark.read(&self.pool, after, limit).await? {
            MarkedRows::Writing(pids) => return Ok(NextRows::Writing(pids)),
            MarkedRows::Gone => return Ok(NextRows::Gone),
            MarkedRows::Rows(seqs) if seqs.is_empty() => return Ok(NextRows::Rows(Vec::new())),
            MarkedRows::Rows(seqs) => seqs,
        };
        // The marked row is looked for again, in the statement that reads the
        // rows: a failover since the numbers were read may have given them to
        // other rows, with a lower one still uncommitted.
        let read_from = |columns: &str, table: &str| {
            format!(
                "SELECT {columns} FROM {table} WHERE seq = ANY($1)
                    AND EXISTS (SELECT 1 FROM {table} WHERE seq = $2 AND at = $3)
                  ORDER BY seq"
            )
        };
        let marked = mark.row();
        let (columns, table) = match mark.log() {
            EventLog::Runs => (
                "seq, at, run_id, CASE WHEN payload ?| $4
                      OR payload->'Raw'->>'event' = ANY($5) THEN payload END AS payload",
                EventLog::Runs.table(),
            ),
            EventLog::Security => (EVENT_COLUMNS, EventLog::Security.table()),
            EventLog::SignIns => (SIGN_IN_COLUMNS, EventLog::SignIns.table()),
        };
        let text = read_from(columns, table);
        let mut query = sqlx::query(&text)
            .bind(&seqs)
            .bind(marked.seq)
            .bind(marked.at);
        if mark.log() == EventLog::Runs {
            query = query.bind(entries.variants).bind(entries.raw);
        }
        let rows = query.fetch_all(&self.pool).await.map_err(db_err)?;
        if rows.is_empty() {
            return Ok(NextRows::Gone);
        }
        let row = |r: &PgRow| LogRow {
            point: LogPoint {
                seq: r.get("seq"),
                at: r.get("at"),
            },
            record: match mark.log() {
                EventLog::Runs => LogRecord::Run {
                    run: r.get("run_id"),
                    payload: r.get("payload"),
                },
                EventLog::Security => LogRecord::Security(Box::new(event_from_row(r))),
                EventLog::SignIns => LogRecord::SignIn(sign_in_from_row(r)),
            },
        };
        Ok(NextRows::Rows(rows.iter().map(row).collect()))
    }

    /// Move the place in `log` from `old` to the row `new`, and keep an event
    /// that was refused there. `false`, and nothing is written, when the place
    /// is not at `old` any more (another relay moved it) or the row is not the
    /// one that was read (a failover took it back).
    pub async fn advance(
        &self,
        log: EventLog,
        old: i64,
        new: LogPoint,
        passed: Passed,
        now: i64,
    ) -> Result<bool, DbError> {
        let (stand_in, status) = match passed {
            Passed::Done => (false, None),
            Passed::StandIn(status) => (true, status.map(i32::from)),
        };
        let moved: i64 = sqlx::query_scalar(&format!(
            "WITH moved AS (
                 UPDATE event_relay_cursors
                    SET seq = $4, updated_at = $6
                  WHERE sink = $1 AND log = $2 AND seq = $3
                    AND EXISTS (SELECT 1 FROM {} WHERE seq = $4 AND at = $5)
                 RETURNING 1),
             kept AS (
                 INSERT INTO event_relay_refused (sink, log, seq, status, at)
                 SELECT $1, $2, $4, $8::int, $6 FROM moved WHERE $7::boolean
                 ON CONFLICT (sink, log, seq) DO UPDATE
                    SET status = EXCLUDED.status, at = EXCLUDED.at)
             SELECT count(*) FROM moved",
            log.table()
        ))
        .bind(&self.sink)
        .bind(log.name())
        .bind(old)
        .bind(new.seq)
        .bind(new.at)
        .bind(now)
        .bind(stand_in)
        .bind(status)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(moved > 0)
    }

    /// Move a place that is past the end of its log down to the last row that
    /// was there when the place was written, so rows that got the numbers in
    /// between are read. `false` when it is not past the end.
    pub async fn step_back(&self, log: EventLog, old: i64, now: i64) -> Result<bool, DbError> {
        let moved = sqlx::query(&format!(
            "UPDATE event_relay_cursors c
                SET updated_at = $4,
                    seq = (SELECT COALESCE(max(seq), 0) FROM {table} WHERE at <= c.updated_at)
              WHERE c.sink = $1 AND c.log = $2 AND c.seq = $3
                AND (SELECT COALESCE(max(seq), 0) FROM {table}) < c.seq",
            table = log.table()
        ))
        .bind(&self.sink)
        .bind(log.name())
        .bind(old)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(moved.rows_affected() > 0)
    }

    /// What there is to say of each of `runs`, by id.
    pub async fn run_labels(&self, runs: &[String]) -> Result<HashMap<String, RunLabel>, DbError> {
        if runs.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query(
            "SELECT id, tenant_org, tenant_project, run_number, pipeline_path, origin_ref, origin_sha
               FROM runs WHERE id = ANY($1)",
        )
        .bind(runs)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let label = |r: &PgRow| RunLabel {
            org: r.get("tenant_org"),
            project: r.get("tenant_project"),
            number: r.get("run_number"),
            pipeline: r.get("pipeline_path"),
            git_ref: r.get("origin_ref"),
            sha: r.get("origin_sha"),
        };
        Ok(rows.iter().map(|r| (r.get("id"), label(r))).collect())
    }
}

pub(crate) const SIGN_IN_COLUMNS: &str =
    "seq, at, kind, principal_id, provider, login_kind, reason, count, session_hash, ended_by, client_address";

pub(crate) fn sign_in_from_row(r: &PgRow) -> SignInRecord {
    SignInRecord {
        seq: r.get("seq"),
        at: r.get("at"),
        kind: r.get("kind"),
        principal_id: r.get("principal_id"),
        provider: r.get("provider"),
        login_kind: r.get("login_kind"),
        reason: r.get("reason"),
        count: r.get("count"),
        session_hash: r.get("session_hash"),
        ended_by: r.get("ended_by"),
        client_address: r.get("client_address"),
    }
}
