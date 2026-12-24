//! `scarab-server depot repair-records`: remove the rows of `depot_fence_borrows` that
//! only repeat others (git-bug d34026b), and then those that nobody needs
//! ([`exact`]).
//!
//! Before 0.28.1 nearly every record borrowed from all the earlier ones, so on
//! an install of that time the table is large and says the same many times
//! over. This changes no decision of expiry: [`graph`] says why.
//!
//! - **`trim-report`** reads, computes, proves and prints. Its session cannot write.
//! - **`trim`** does the same, and then replaces the rows in one short
//!   transaction ([`swap`]). It holds expiry's pass lock from before the first
//!   read. Whatever it cannot be sure of ends it, and the rows stay.
//!
//! Only records with more than [`Limits::reduce_above`] rows lose any. Those of
//! 0.28.1 and later have a few rows, one for each fence they need, and keep
//! them.
//!
//! **Cost.** The read is an index-only scan where the visibility map is set.
//! Where it is not, or the hint bits are not, a read can write WAL (with
//! `data_checksums` or `wal_log_hints`), so `trim-report` says how much was written
//! meanwhile and `--max-wal-mb` ends the command. After each batch it rests as
//! long as the batch took. Memory: two bits for each pair of records.

mod exact;
mod graph;
mod needs;
mod swap;
mod write;

use std::collections::BTreeMap;
use std::time::Duration;

use futures::stream::BoxStream;
use futures::TryStreamExt as _;
use sqlx::postgres::PgConnectOptions;
use sqlx::{ConnectOptions as _, Connection as _, PgConnection};
use tokio::time::Instant;

use crate::base::config::{Cli, DepotCommand, RepairMode};
use crate::base::process::session;
use crate::depot::edges::{
    incomplete, other_mark, wait_for_migration, Migrated, MigrationWait, IS_COMPLETE_SQL,
    NOT_MIGRATED, RECOMPUTING,
};
use crate::depot::verify::Stores;
use crate::depot::workspaced::PACK_RECLAIM_ADVISORY_LOCK;
pub(crate) use exact::{exact, Reads};
use graph::{Graph, Kept, Stop};
pub(crate) use swap::{swap, Plan, Swap};

/// Records whose rows are read by one statement.
const RECORDS_AT_ONCE: usize = 20;

/// What a row takes with its share of both indexes (measured: 441 to 456).
const ROW_BYTES: u64 = 460;

/// Room for what the swap writes besides rows: WAL segments, catalog rows and
/// whole pages.
const SWAP_ROOM: u64 = 64 * MB;

/// The swap writes each row it keeps to two temporary tables and the new one,
/// and that to the WAL, also as whole pages.
const SWAP_COPIES: u64 = 6;

const MB: u64 = 1_000_000;

/// How often it says how far the read is.
const PROGRESS_EVERY: Duration = Duration::from_secs(10);

/// How often everything is read again because too much changed meanwhile.
const ROUNDS: u32 = 3;

/// What the operator asked for.
#[derive(Debug, Clone)]
pub(crate) struct Options {
    /// Write; otherwise only report.
    pub on: bool,
    /// The operator says that no older server is connected.
    pub servers_checked: bool,
    /// Free disk of the volume with `pg_wal`, which Postgres does not tell.
    pub free_disk_mb: Option<u64>,
    pub max_wal_mb: u64,
    /// Megabytes a second from the bucket, for [`exact`].
    pub max_mbps: u32,
    pub limits: Limits,
    #[cfg(test)]
    pub faults: Faults,
}

/// What a test makes go wrong.
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct Faults {
    /// The computed result loses a row.
    pub wrong_result: bool,
    /// Run in the transaction that writes, just before its `COMMIT`.
    pub before_commit: Option<&'static str>,
    /// Run between the walk of [`exact`] and that transaction.
    pub after_walk: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Limits {
    /// Records, and fences they borrow from.
    pub fences: usize,
    /// A record with no more rows than this keeps them all.
    pub reduce_above: usize,
    /// How long to wait for a pass of expiry or of the Depot's reclaimer.
    pub pass_wait: Duration,
    /// The most rows `trim` keeps. More take longer than the table may stay
    /// locked (measured: 122,500 in 2.3 s).
    pub keep: usize,
    /// Rows that [`exact`] reads, and as many that it leaves.
    pub exact_rows: u64,
    /// With more rows for each record than this, on average, `trim` comes before
    /// [`exact`]. Records of 0.28.1 and later were seen to have 250; those from
    /// before have one for each record that was there.
    pub exact_rows_each: u64,
    /// How often the swap tries to lock the table, and [`exact`] to walk a
    /// record, and the pause between.
    pub tries: u32,
    pub pause: Duration,
    pub migration: MigrationWait,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fences: 20_000,
            reduce_above: 32,
            keep: 700_000,
            exact_rows: 3_000_000,
            exact_rows_each: 1_000,
            pass_wait: Duration::from_secs(300),
            tries: 5,
            pause: Duration::from_secs(30),
            migration: MigrationWait::default(),
        }
    }
}

/// How it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum End {
    /// Nothing was asked for, or a report is done.
    Reported,
    /// `trim` found no row to remove.
    Nothing,
    Swapped,
    /// `exact` is done, and every record has the rows it needs.
    Exact,
    /// `exact` is done, and so many records kept their rows.
    Partly(usize),
    /// The result does not say the same as the rows.
    Unproved(String),
    /// Something is in the way, or did not answer. The rows are as they were.
    Refused(String),
    /// The answer to `COMMIT` did not arrive.
    Unknown(String),
}

impl End {
    /// 0 done, 1 the proof failed or `exact` left records out, 2 refused or not
    /// known.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Reported | Self::Nothing | Self::Swapped | Self::Exact => 0,
            Self::Unproved(_) | Self::Partly(_) => 1,
            Self::Refused(_) | Self::Unknown(_) => 2,
        }
    }

    fn closing(&self) -> String {
        match self {
            Self::Reported => "Nothing was changed.".to_string(),
            Self::Nothing => "There is nothing to change. Nothing was changed.".to_string(),
            Self::Swapped => "Done. Now run `depot verify` of this version.".to_string(),
            Self::Exact => "Done: every record has the rows it needs. Now run `depot verify` of \
                            this version. Before you set SCARAB_DEPOT_EXPIRY to `on`, save the \
                            rows for the way back."
                .to_string(),
            Self::Partly(kept) => format!(
                "DO NOT SET SCARAB_DEPOT_EXPIRY TO `on`: {kept} records keep the rows they had. \
                 For each one named above some file has no good copy that stays, and expiry \
                 would delete the last good copy of some of them. All others have the rows they \
                 need."
            ),
            Self::Unproved(why) => format!(
                "PROOF FAILED: {why}. Nothing was changed. This is a fault in Scarab: please \
                 report it."
            ),
            Self::Refused(why) => format!("NOT DONE: {why}. Nothing was changed."),
            Self::Unknown(why) => format!(
                "NOT KNOWN: the connection was lost while the change was committed ({why}). It \
                 is either all there or not at all, and both are safe. Run it with --mode trim-report to see."
            ),
        }
    }
}

impl From<sqlx::Error> for End {
    fn from(e: sqlx::Error) -> Self {
        Self::Refused(format!("the database: {e}"))
    }
}

impl From<Stop> for End {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Unproved(why) => Self::Unproved(why),
            other => Self::Refused(other.to_string()),
        }
    }
}

/// Run the command, print what it says, and return the exit code.
pub async fn run(cli: &Cli, command: &DepotCommand) -> i32 {
    let &DepotCommand::RepairRecords {
        mode,
        servers_checked,
        free_disk_mb,
        max_wal_mb,
        max_mbps,
    } = command
    else {
        return 2;
    };
    let out = &mut |line: String| println!("{line}");
    let on = match mode {
        RepairMode::Off => {
            out("off: nothing was read. Ask for --mode trim-report.".to_string());
            return 0;
        }
        RepairMode::TrimReport | RepairMode::ExactReport => false,
        RepairMode::Trim | RepairMode::Exact => true,
    };
    let options = Options {
        on,
        servers_checked,
        free_disk_mb,
        max_wal_mb,
        max_mbps,
        limits: Limits::default(),
        #[cfg(test)]
        faults: Faults::default(),
    };
    let Some(url) = cli.database_url.as_deref().filter(|url| !url.is_empty()) else {
        out(End::Refused("SCARAB_DATABASE_URL is not set".to_string()).closing());
        return 2;
    };
    let mut db = match connect(url, on).await {
        Ok(db) => db,
        Err(e) => {
            out(End::from(e).closing());
            return 2;
        }
    };
    // When it cannot tell, it does the work.
    if never_needed(&mut db).await.unwrap_or(false) {
        out(
            "This database was first made by Scarab 0.29.0 or later, so its records need no \
             repair. Nothing was changed. If you copied records into it from an install that ran a \
             version before 0.28.1, they keep the rows they came with: that takes space, and no \
             file is lost by it."
                .to_string(),
        );
        return 0;
    }
    if matches!(mode, RepairMode::TrimReport | RepairMode::Trim) {
        return borrows(db, &options, out).await.exit_code();
    }
    let stores = match Stores::open(cli).await {
        Ok(stores) => stores,
        Err(why) => {
            out(End::Refused(why).closing());
            return 2;
        }
    };
    let reads = Reads {
        db: &stores.db,
        bucket: &stores.bucket,
        registry: &stores.registry,
    };
    exact(db, &reads, &options, out).await.exit_code()
}

/// The one session of the command. Without `on` (a mode that writes) it refuses to write.
pub(crate) async fn connect(url: &str, on: bool) -> Result<PgConnection, sqlx::Error> {
    let options: PgConnectOptions = url.parse()?;
    let mut db = options.application_name(session::NAME).connect().await?;
    let read_only = if on { "off" } else { "on" };
    for setting in [
        format!("SET default_transaction_read_only = {read_only}"),
        "SET statement_timeout = '60s'".to_string(),
    ] {
        sqlx::query(&setting).execute(&mut db).await?;
    }
    Ok(db)
}

/// Whether the database was first made by a version that has migration 0165, so
/// that no version before 0.28.1 wrote a record: one start applied all
/// migrations up to it, and no record is older. One start is two minutes here:
/// after a slower one the command does the work, which changes nothing that
/// matters. The record is for data that was copied into a new database.
pub(crate) async fn never_needed(db: &mut PgConnection) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "WITH made AS ( \
             SELECT (array_agg(installed_on ORDER BY version))[1] AS first, \
                    max(installed_on) FILTER (WHERE version = 165) AS marked \
             FROM _sqlx_migrations) \
         SELECT COALESCE(marked >= first AND marked - first < interval '2 minutes', FALSE) AND NOT EXISTS ( \
             SELECT 1 FROM depot_drain_records \
             WHERE record->>'error' IS NULL \
               AND posted_at < (SELECT EXTRACT(EPOCH FROM marked)::bigint FROM made)) \
         FROM made",
    )
    .fetch_one(db)
    .await
}

/// Do what `options` say on `db`, and tell `out` about it line by line. The
/// session ends with it, and its lock too.
pub(crate) async fn borrows(
    mut db: PgConnection,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> End {
    let end = work(&mut db, options, out).await;
    close(db, end, out).await
}

/// Say how it ended, and end the session.
async fn close(
    db: PgConnection,
    end: Result<End, End>,
    out: &mut (dyn FnMut(String) + Send),
) -> End {
    let (Ok(end) | Err(end)) = end;
    out(end.closing());
    // Not a clean close when a statement may still run.
    if !matches!(end, End::Refused(_) | End::Unknown(_)) {
        let _ = db.close().await;
    }
    end
}

/// Refuse a standby, and wait for the migration.
async fn wait_until_ready(
    db: &mut PgConnection,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<Migrated, End> {
    let refuse = |why: &str| Err(End::Refused(why.to_string()));
    let standby: bool = sqlx::query_scalar("SELECT pg_is_in_recovery()")
        .fetch_one(&mut *db)
        .await?;
    if standby {
        return refuse("this is a standby; connect to the primary");
    }
    match wait_for_migration(db, &options.limits.migration, out).await? {
        Migrated::No => refuse(NOT_MIGRATED),
        migrated => Ok(migrated),
    }
}

/// The free disk the operator named, in bytes, if it covers the WAL of the read
/// and [`SWAP_ROOM`].
fn free_disk(options: &Options) -> Result<u64, End> {
    let Some(free) = options.free_disk_mb else {
        return Err(End::Refused(
            "Postgres does not tell how much disk is free. Look at the volume with `pg_wal`, \
             and at that of the data if it is another one, and pass the smaller number as \
             --free-disk-mb"
                .to_string(),
        ));
    };
    if free * MB < options.max_wal_mb * MB + SWAP_ROOM {
        return Err(End::Refused(format!(
            "{free} MB of free disk do not cover --max-wal-mb {} and the write. Lower the \
             first or make room",
            options.max_wal_mb
        )));
    }
    Ok(free * MB)
}

/// Refuse when the WAL written so far and the write do not fit into `free`.
fn check_disk(free: u64, needs: u64) -> Result<(), End> {
    if free >= needs {
        return Ok(());
    }
    Err(End::Refused(format!(
        "the write and the WAL written so far take up to {} MB, and {} MB are free",
        needs.div_ceil(MB),
        free / MB
    )))
}

async fn work(
    db: &mut PgConnection,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<End, End> {
    let on = options.on;
    let refuse = |why: &str| Err(End::Refused(why.to_string()));
    let mut options = options.clone();
    let migrated = wait_until_ready(db, &options, out).await?;
    // The operator looked before the upgrade that is going on now.
    if migrated == Migrated::Meanwhile && on && options.servers_checked {
        options.servers_checked = false;
        out(
            "The database was migrated just now, so older servers may still run: \
             --servers-checked does not count this time."
                .to_string(),
        );
    }
    let options = &options;
    check_marks(db).await?;
    let servers = Servers::read(db).await?;
    for line in servers.lines() {
        out(line);
    }
    let mut free = 0;
    if on {
        if servers.unknown() && !options.servers_checked {
            return Err(End::Refused(servers.refusal()));
        }
        free = free_disk(options)?;
        hold_off_expiry(db, options.limits.pass_wait).await?;
    }

    let facts = Facts::read(db).await?;
    for line in facts.lines() {
        out(line);
    }
    for _ in 0..ROUNDS {
        let read = read(db, options, &facts, out).await?;
        let read_rows = read.graph.rows();
        let limits = options.limits.clone();
        #[cfg(test)]
        let wrong_result = options.faults.wrong_result;
        // Seconds of work at the limit.
        let computed = tokio::task::spawn_blocking(move || {
            #[allow(unused_mut)]
            let mut kept = read.graph.reduce(limits.reduce_above)?;
            #[cfg(test)]
            if wrong_result {
                kept.damage();
            }
            read.graph.prove(&kept)?;
            Ok::<(Read, Kept), Stop>((read, kept))
        });
        let (read, kept) = computed
            .await
            .map_err(|e| End::Refused(format!("the computation ended: {e}")))??;
        let kept_rows = kept.rows();
        let written = facts.wal_since(db).await?;
        for line in facts.result(read.records.len(), read_rows, kept_rows, written) {
            out(line);
        }
        if kept_rows < read_rows && kept_rows > options.limits.keep {
            let why = format!(
                "{kept_rows} rows repeat no other, and with more than {} the table would be \
                 locked for too long",
                options.limits.keep
            );
            if on {
                return Err(End::Refused(why));
            }
            out(format!("`trim` will refuse: {why}."));
        }
        if !on {
            return Ok(End::Reported);
        }
        if kept_rows == read_rows {
            return Ok(End::Nothing);
        }
        check_disk(free, written + swap_needs(kept_rows))?;
        let plan = Plan {
            keep: read
                .graph
                .named(&kept)
                .map(|(borrower, owner, loses)| (borrower.to_string(), owner.to_string(), loses))
                .collect(),
            records: read.records,
        };
        match swap_when_free(db, &plan, options, out).await? {
            Swap::Done { rows } => {
                facts.after(db, rows, out).await;
                return Ok(End::Swapped);
            }
            Swap::Again(why) => out(format!("Reading again: {why}.")),
            Swap::Busy => {
                return refuse(
                    "the table was in use at every try, by a long drain, a backup or a vacuum. \
                     Try again later",
                )
            }
        }
    }
    refuse("records changed during every one of the reads")
}

/// Borrower, owner, and the flag of every row whose borrower has a record. The
/// rows of others hold nothing.
fn rows_of_records(
    db: &mut PgConnection,
) -> BoxStream<'_, Result<(String, String, bool), sqlx::Error>> {
    sqlx::query_as(
        "SELECT b.borrower_fence, b.owner_fence, b.via_chain \
         FROM depot_fence_borrows b JOIN depot_drain_records r ON r.fence_key = b.borrower_fence",
    )
    .fetch(db)
}

/// Refuse a table that is not whole, whose rows somebody computes anew, or
/// that has a mark of a later version: the swap would drop it.
pub(crate) async fn check_marks(db: &mut PgConnection) -> Result<(), End> {
    let complete: bool = sqlx::query_scalar(&format!("SELECT {IS_COMPLETE_SQL}"))
        .fetch_one(&mut *db)
        .await?;
    if !complete {
        return Err(incomplete().into());
    }
    match other_mark(db).await?.as_deref() {
        None => Ok(()),
        Some(RECOMPUTING) => Err(End::Refused(
            "a later version of Scarab has begun to compute these rows anew, and this command \
             would drop what that needs"
                .to_string(),
        )),
        Some(mark) => Err(End::Refused(format!(
            "the table has the mark {mark:?}, which this version does not know. A later version \
             of Scarab wrote it: use the command of that version"
        ))),
    }
}

/// Take the lock that every pass of expiry and of the Depot's reclaimer takes.
async fn hold_off_expiry(db: &mut PgConnection, wait: Duration) -> Result<(), End> {
    let until = Instant::now() + wait;
    loop {
        let held: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(PACK_RECLAIM_ADVISORY_LOCK)
            .fetch_one(&mut *db)
            .await?;
        if held {
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(End::Refused(
                "a pass of the Depot's expiry or of its reclaimer, or another `depot repair-records`, \
                 did not end. Try again later"
                    .to_string(),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Who else is connected to the database.
#[derive(Default)]
pub(crate) struct Servers {
    /// Sessions of each version that names them, of whichever database user.
    versions: BTreeMap<String, i64>,
    /// Sessions of this database user that say nothing or something else, by
    /// their name. A server from before names looks like that.
    unnamed: BTreeMap<String, i64>,
    /// Sessions of other database users that say nothing.
    others_unnamed: i64,
    /// Those that say something else, by their name.
    others: BTreeMap<String, i64>,
}

impl Servers {
    pub async fn read(db: &mut PgConnection) -> Result<Self, sqlx::Error> {
        // Of another user's session a user without `pg_read_all_stats` sees the
        // name and the user, and NULL for its type. A worker has no user.
        let sessions: Vec<(String, bool, i64)> = sqlx::query_as(
            "SELECT COALESCE(application_name, ''), usename = current_user, count(*) \
             FROM pg_stat_activity \
             WHERE datname = current_database() AND usename IS NOT NULL \
               AND COALESCE(backend_type, 'client backend') = 'client backend' \
               AND pid <> pg_backend_pid() \
             GROUP BY 1, 2",
        )
        .fetch_all(db)
        .await?;
        let mut servers = Self::default();
        for (name, ours, sessions) in sessions {
            let sort = match session::version_in(&name) {
                Some(version) => servers.versions.entry(version.to_string()).or_default(),
                None if ours => servers.unnamed.entry(name).or_default(),
                None if name.is_empty() => &mut servers.others_unnamed,
                None => servers.others.entry(name).or_default(),
            };
            *sort += sessions;
        }
        Ok(servers)
    }

    /// Those that can be a server that does not look for `#complete`, in words.
    fn suspects(&self) -> Vec<String> {
        let mut suspects: Vec<String> = self
            .versions
            .iter()
            .filter(|(version, _)| session::is_older(version))
            .map(|(version, n)| format!("{n} of Scarab {version}"))
            .collect();
        suspects.extend(self.unnamed.iter().map(|(name, n)| match name.as_str() {
            "" => format!("{n} of this database user without a name"),
            name => format!("{n} of this database user named {name:?}"),
        }));
        if self.others_unnamed > 0 {
            suspects.push(format!(
                "{} of other database users without a name",
                self.others_unnamed
            ));
        }
        suspects
    }

    /// Whether there is one of [`Self::suspects`].
    pub fn unknown(&self) -> bool {
        !self.suspects().is_empty()
    }

    pub fn refusal(&self) -> String {
        format!(
            "an older Scarab may be connected. Sessions: {}. An older server can delete files \
             that are needed while the rows are replaced. If an upgrade is still rolling out, \
             run this again once it is over. Bring every server and Depot Pod to \
             this version; if they are, and these sessions are something else, pass \
             --servers-checked",
            self.suspects().join(", ")
        )
    }

    fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.versions.is_empty() {
            lines.push("Connected: no Scarab of a version that names its sessions.".to_string());
        } else {
            let versions: Vec<String> = self
                .versions
                .iter()
                .map(|(version, n)| format!("{version} ({n} sessions)"))
                .collect();
            lines.push(format!("Connected: Scarab {}.", versions.join(", ")));
        }
        if self.unknown() {
            lines.push(format!(
                "An older Scarab MAY BE CONNECTED. Sessions: {}. `trim` refuses unless you pass \
                 --servers-checked.",
                self.suspects().join(", ")
            ));
        } else {
            lines.push("No session looks like an older Scarab.".to_string());
        }
        if !self.others.is_empty() {
            let others: Vec<String> = self
                .others
                .iter()
                .map(|(name, n)| format!("{n} named {name:?}"))
                .collect();
            lines.push(format!(
                "Sessions of other database users, which do not stop `trim`: {}.",
                others.join(", ")
            ));
        }
        lines
    }
}

/// What the table takes, and what decides how much WAL a read of it can write.
#[derive(sqlx::FromRow)]
struct Facts {
    bytes: i64,
    pages: i32,
    visible_pages: i32,
    data_checksums: String,
    wal_log_hints: String,
    max_wal_size: String,
    archive_mode: String,
    slots: i64,
    /// Where the WAL was.
    wal_at: String,
}

impl Facts {
    async fn read(db: &mut PgConnection) -> Result<Self, sqlx::Error> {
        sqlx::query_as(
            "SELECT pg_total_relation_size(oid) AS bytes, relpages AS pages, \
                    relallvisible AS visible_pages, \
                    current_setting('data_checksums') AS data_checksums, \
                    current_setting('wal_log_hints') AS wal_log_hints, \
                    current_setting('max_wal_size') AS max_wal_size, \
                    current_setting('archive_mode') AS archive_mode, \
                    (SELECT count(*) FROM pg_replication_slots) AS slots, \
                    pg_current_wal_lsn()::text AS wal_at \
             FROM pg_class WHERE oid = 'depot_fence_borrows'::regclass",
        )
        .fetch_one(db)
        .await
    }

    /// Bytes of WAL since [`Self::read`], by everyone.
    async fn wal_since(&self, db: &mut PgConnection) -> Result<u64, sqlx::Error> {
        let written: i64 = sqlx::query_scalar(
            "SELECT pg_wal_lsn_diff(pg_current_wal_lsn(), $1::text::pg_lsn)::bigint",
        )
        .bind(&self.wal_at)
        .fetch_one(db)
        .await?;
        Ok(u64::try_from(written).unwrap_or(0))
    }

    /// [`Self::wal_since`], unless it is more than the operator allows.
    async fn wal_within(&self, db: &mut PgConnection, options: &Options) -> Result<u64, End> {
        let written = self.wal_since(db).await?;
        if written > options.max_wal_mb * MB {
            return Err(End::Refused(format!(
                "the database wrote {} of WAL during the read, more than --max-wal-mb {}. A \
                 VACUUM of the table first makes the read write less",
                megabytes(written),
                options.max_wal_mb
            )));
        }
        Ok(written)
    }

    fn lines(&self) -> Vec<String> {
        let hints = self.data_checksums == "on" || self.wal_log_hints == "on";
        vec![
            format!(
                "The table and its indexes take {}.",
                megabytes(u64::try_from(self.bytes).unwrap_or(0))
            ),
            format!(
                "WAL: data_checksums {}, wal_log_hints {}, max_wal_size {}, archive_mode {}, {} \
                 replication slots. {} of the table's {} pages are marked as visible to all. {}",
                self.data_checksums,
                self.wal_log_hints,
                self.max_wal_size,
                self.archive_mode,
                self.slots,
                self.visible_pages,
                self.pages,
                if hints {
                    "Reading the others can write each of them to the WAL once; a VACUUM of the \
                     table does the same."
                } else {
                    "Reading writes no WAL."
                }
            ),
        ]
    }

    fn result(&self, records: usize, read: usize, kept: usize, written: u64) -> Vec<String> {
        let now = u64::try_from(self.bytes).unwrap_or(0);
        let after = kept as u64 * ROW_BYTES;
        vec![
            format!(
                "{records} records with {read} rows. {} rows repeat others; {kept} stay.",
                read - kept
            ),
            "Proof passed: every record still holds every fence it holds now.".to_string(),
            format!(
                "Bytes: {} now, about {} after, so about {} go back to the file system.",
                megabytes(now),
                megabytes(after),
                megabytes(now.saturating_sub(after))
            ),
            format!(
                "The read took place while the whole database wrote {} of WAL. The swap needs up \
                 to {} of free disk on the volume with `pg_wal`.",
                megabytes(written),
                megabytes(swap_needs(kept))
            ),
        ]
    }

    /// Say what there is now. The swap is done, so nothing here can fail it.
    async fn after(&self, db: &mut PgConnection, rows: u64, out: &mut (dyn FnMut(String) + Send)) {
        let analyzed = sqlx::query("ANALYZE depot_fence_borrows")
            .execute(&mut *db)
            .await;
        if let Err(e) = analyzed {
            out(format!(
                "ANALYZE failed ({e}): run `ANALYZE depot_fence_borrows` yourself."
            ));
        }
        let size = "SELECT pg_total_relation_size('depot_fence_borrows')";
        let size: Result<i64, _> = sqlx::query_scalar(size).fetch_one(db).await;
        let size = size.ok().and_then(|bytes| u64::try_from(bytes).ok());
        out(format!(
            "The table has {rows} rows and takes {}. The disk shows it once every session has \
             closed the old files, which an idle one does at its next statement.",
            size.map_or("an unknown size".to_string(), megabytes)
        ));
    }
}

/// What the swap can take of the disk before it gives any back.
fn swap_needs(rows: usize) -> u64 {
    SWAP_ROOM + rows as u64 * ROW_BYTES * SWAP_COPIES
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / MB as f64)
}

/// The records and their rows.
struct Read {
    /// Fence key and `posted_at`: a key alone can be used again.
    records: Vec<(String, i64)>,
    graph: Graph,
}

/// Read the success records from after borrow tracking began, and their rows.
/// No others can be on the way between two records: error records and older ones
/// are deleted without a look at who borrows from them.
///
/// Each statement is a transaction of its own, so none holds back vacuum. The
/// rows of a success record never change, so it does not matter when they are
/// read.
async fn read(
    db: &mut PgConnection,
    options: &Options,
    facts: &Facts,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<Read, End> {
    let most = options.limits.fences;
    let records: Vec<(String, i64)> = sqlx::query_as(
        "SELECT fence_key, posted_at FROM depot_drain_records \
         WHERE record->>'error' IS NULL \
           AND posted_at >= (SELECT epoch FROM depot_borrow_tracking_epoch) \
         LIMIT $1",
    )
    .bind(most as i64 + 1)
    .fetch_all(&mut *db)
    .await?;
    let keys: Vec<String> = records.iter().map(|(key, _)| key.clone()).collect();
    let mut graph = Graph::of(keys.clone(), most)?;
    let mut said = Instant::now();
    for (n, some) in keys.chunks(RECORDS_AT_ONCE).enumerate() {
        let began = Instant::now();
        {
            let mut rows = sqlx::query_as::<_, (String, String)>(
                "SELECT borrower_fence, owner_fence FROM depot_fence_borrows \
                 WHERE borrower_fence = ANY($1)",
            )
            .bind(some)
            .fetch(&mut *db);
            while let Some((borrower, owner)) = rows.try_next().await? {
                graph.add(&borrower, owner)?;
            }
        }
        let written = facts.wal_within(db, options).await?;
        if said.elapsed() >= PROGRESS_EVERY {
            said = Instant::now();
            out(format!(
                "{} of {} records read, {} of WAL written meanwhile.",
                n * RECORDS_AT_ONCE + some.len(),
                keys.len(),
                megabytes(written)
            ));
        }
        tokio::time::sleep(began.elapsed()).await;
    }
    Ok(Read { records, graph })
}

/// [`swap`], as often as the table was in use.
async fn swap_when_free(
    db: &mut PgConnection,
    plan: &Plan,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<Swap, End> {
    for again in 1..=options.limits.tries {
        let answer = swap(db, plan, options).await?;
        if answer != Swap::Busy || again == options.limits.tries {
            return Ok(answer);
        }
        out("The table is in use; trying again soon.".to_string());
        tokio::time::sleep(options.limits.pause).await;
    }
    Ok(Swap::Busy)
}
