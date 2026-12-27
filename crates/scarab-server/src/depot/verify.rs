//! `scarab-server depot verify`: for everything a living record needs, does a
//! good copy stay when expiry deletes what it may? For the operator who runs
//! `SCARAB_DEPOT_EXPIRY=report` and wants `on`.
//!
//! For each success record it walks the published closure and asks, of each
//! member, for a good copy that **stays while the record lives**: in the
//! record's own packs, in those of a fence it has a borrow edge to, or, for a
//! record from before borrow tracking, in a pack from that time. That is the
//! rule the drain's `claim_closure` writes by. A record that lost edges to
//! `depot repair-records` ([`crate::depot::borrows`]) also stands on what its owners
//! lead to. A copy anywhere else can go, however good it is.
//!
//! It also reads the rest of each record's own packs, and the packs of the
//! records that expiry may delete now: nothing living needs those bytes, but
//! until they are deleted a new record can borrow them. A bad pack is named
//! once, and is damage only for a record that needs it.
//!
//! **Cost.** A pack is read whole, once, the first time it is wanted. So the
//! check reads no more than all packs together, the copies it looks at one by
//! one after a bad one, and directories whose entries were dropped from memory.
//! Those it reads again from the pack that was found good, many with one
//! statement: a directory can have thousands of copies, and only without a good
//! one are all of them looked up.
//!
//! **Memory.** Nothing is held whole but a directory's own listing. At most
//! [`PACKS_AT_ONCE`] packs are read at a time, each with one piece of
//! [`PIECE_BYTES`], about 60 bytes for each of its members, and one listing of
//! up to [`MAX_TREE_BYTES`] with its parsed form. Then there are
//! 192 MB of what directories name ([`trees`]), 128 MB of answers to where
//! members are ([`holders`]), 40 MB of [`BLOBS_SEEN`], and about 40 MB while
//! directories are read again. With [`TREE_ENTRIES_A_PACK`] for each pack that is
//! read these come to less than 500 MB; the Job's limit is 1 GiB, and `depot
//! repair-records --mode exact` has up to 240 MB of rows beside them. What grows
//! with the Depot is about 70 bytes for each directory of the one record in hand,
//! 100 for each member it stored itself, and 500 for each pack seen so far.
//!
//! **Read-only.** The session refuses writes ([`read_only_pool`]), every
//! statement is a transaction of its own, so none holds back vacuum, and the
//! bucket is only read.
//!
//! **While the server runs.** Records come and go. A member without a good copy
//! is a finding only if its record is still there afterwards: expiry deletes a
//! record together with its packs. A record made after the check passed its key
//! is not looked at, so the answer is about the records of that time.
//!
//! The order is that of the fence keys, so one key is all it takes to go on.

mod holders;
mod recent;
mod trees;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use futures::{StreamExt as _, TryStreamExt as _};
use scarab_storage::{
    parse_address, tagged_address, HashAlgo, StorageError, TreeEntry, TreeTarget,
};
use scarab_storage_s3::S3Storage;
use sha2::{Digest as _, Sha256};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use tokio::time::Instant;

use crate::base::config::{Cli, Config, DepotExpiry};
use crate::depot::bucket::open_bucket;
use crate::depot::depot_expiry::{ready_among, RetentionRegistry};
use crate::depot::edges::{
    incomplete, wait_for_migration, Migrated, MigrationWait, IS_COMPLETE_SQL, NOT_MIGRATED,
};
use crate::depot::workspaced::MAX_TREE_BYTES;
use holders::{Holder, Holders};
use trees::{places, read_again, Entries, Trees};

/// Records read from Postgres at once.
const RECORDS_PAGE: i64 = 100;

/// Members of a closure looked at together, and how many of them a statement
/// asks for that also sends what the record reaches.
const MEMBERS_PAGE: usize = 1000;
const LOOKUP_PAGE: usize = 200;

/// Copies of one member read from Postgres at once.
const COPIES_PAGE: i64 = 16;

/// Packs read at once, and the bytes of each in memory.
const PACKS_AT_ONCE: usize = 2;
pub(crate) const PIECE_BYTES: u64 = 4 * 1024 * 1024;

/// Directory entries kept while one pack is read, 33 bytes each. The trees after
/// that many are read again when they are wanted.
const TREE_ENTRIES_A_PACK: usize = 1_000_000;

/// Blobs of one record that are known to be looked at. When there are more, it
/// starts again empty, and a blob that comes up again is looked up again.
const BLOBS_SEEN: usize = 500_000;

/// Bad members remembered of all packs together. When there are more, a further
/// bad pack is not trusted for any member: each is read by itself.
const BAD_MEMBERS_KEPT: usize = 100_000;

/// After so many members without a good copy the rest of a record is not looked
/// at. As many bad copies are printed for a record; the others are counted.
const FINDINGS_MAX: usize = 20;

/// After so many records in a row that could not be checked the check ends:
/// it is not the records.
const UNCHECKED_IN_A_ROW: u64 = 3;

/// How often the check says how far it is.
const PROGRESS_EVERY: Duration = Duration::from_secs(10);

/// What the operator asked for.
#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    /// Go on after this record.
    pub after: Option<String>,
    /// Look at no more than this many records.
    pub limit: Option<u64>,
    /// Megabytes a second from the bucket.
    pub max_mbps: u32,
    pub migration: MigrationWait,
    /// Memory for what directories name, when it is not that of [`trees`].
    pub tree_bytes: Option<usize>,
    /// Expiry is `on` in the configuration: the last lines then do not tell the
    /// operator to set it.
    pub expiring: bool,
}

/// What a check saw.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Totals {
    /// Records looked at whole.
    pub checked: u64,
    /// Records expiry may delete now.
    pub leaving: u64,
    /// Records that expired while the check looked at them.
    pub expired: u64,
    /// Records that could not be checked.
    pub unchecked: u64,
    /// Packs that are missing or have a bad member, whoever needs it.
    pub bad_packs: u64,
    /// Members with no good copy anywhere.
    pub lost: u64,
    /// Members whose good copies are all where nothing keeps them for the
    /// record.
    pub at_risk: u64,
    /// Members with a bad copy in the record's own packs beside a good one that
    /// stays.
    pub bad_copies: u64,
}

/// How a check ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum End {
    /// There are no more records.
    Done,
    /// The limit was reached.
    Limit,
    /// Something did not answer.
    Stopped(String),
}

#[derive(Debug)]
pub(crate) struct Verified {
    pub totals: Totals,
    pub end: End,
    /// It started after a record, not at the first one.
    pub resumed: bool,
    /// [`Options::expiring`].
    pub expiring: bool,
    /// The last record up to which all are done, to go on after. It stays before
    /// the first one that could not be checked.
    pub last: Option<String>,
}

impl Verified {
    /// 0 all good, 1 damage, 2 something could not be checked, 3 nothing bad in
    /// what was read, and not everything was.
    pub fn exit_code(&self) -> i32 {
        if matches!(self.end, End::Stopped(_)) || self.totals.unchecked > 0 {
            2
        } else if self.damaged() {
            1
        } else if self.resumed || self.end == End::Limit {
            3
        } else {
            0
        }
    }

    fn damaged(&self) -> bool {
        self.totals.lost + self.totals.at_risk > 0
    }

    /// The last lines of the output.
    fn closing(&self) -> Vec<String> {
        let t = &self.totals;
        let mut lines = vec![format!(
            "Checked {} records. Of {} that expiry may delete now only the packs were read. {} \
             expired during the check.",
            t.checked, t.leaving, t.expired
        )];
        if t.bad_packs > 0 {
            lines.push(format!(
                "{} packs are missing or have bad content, each named above.",
                t.bad_packs
            ));
        }
        if t.bad_copies > 0 {
            lines.push(format!(
                "{} members have a bad copy in their record's own packs, and a good one that \
                 stays.",
                t.bad_copies
            ));
        }
        if self.damaged() {
            lines.push(format!(
                "DAMAGE: {} members have no good copy at all, and {} have one only where nothing \
                 keeps it.",
                t.lost, t.at_risk
            ));
            if self.expiring {
                lines.push(
                    "Expiry is `on` and can delete such a last good copy: set it to `report` \
                     until this is repaired."
                        .to_string(),
                );
            }
        }
        if t.unchecked > 0 {
            lines.push(format!(
                "NOT FINISHED: {} records could not be checked, each named above.",
                t.unchecked
            ));
        }
        if let End::Stopped(why) = &self.end {
            lines.push(format!("NOT FINISHED: {why}"));
        }
        if self.end == End::Limit {
            lines.push("NOT A FULL CHECK: --limit left records out.".to_string());
        }
        if self.end != End::Done || t.unchecked > 0 {
            lines.push(match &self.last {
                Some(key) => format!("To go on from here: --after {key}"),
                None => "No record is done: start again without --after.".to_string(),
            });
        }
        if self.resumed {
            lines.push(
                "NOT A FULL CHECK: it started at --after. What the earlier checks found is not \
                 repeated here: read their output too."
                    .to_string(),
            );
        }
        if self.resumed && self.end == End::Done && t.unchecked == 0 {
            lines.push("It reached the last record.".to_string());
        }
        if self.exit_code() == 0 {
            lines.push(
                "Everything the records needed has a good copy that stays. This is about the \
                 records that existed during the check."
                    .to_string(),
            );
            lines.push(
                match (t.bad_packs > 0, self.expiring) {
                    (true, false) => {
                        "Look at the bucket before you set `on`: a new Step can still share a \
                         file from a bad pack."
                    }
                    (true, true) => {
                        "Look at the bucket: a new Step can still share a file from a bad pack."
                    }
                    (false, false) => "Set `on` now, or check again before you do.",
                    (false, true) => "Expiry is `on` already: there is nothing to change.",
                }
                .to_string(),
            );
        }
        lines
    }
}

/// Run the check with the server's own configuration, print it, and return the
/// exit code.
pub async fn run(cli: &Cli, after: Option<String>, limit: Option<u64>, max_mbps: u32) -> i32 {
    let stores = match Stores::open(cli).await {
        Ok(stores) => stores,
        Err(why) => {
            println!("NOT FINISHED: {why}");
            return 2;
        }
    };
    let out = &mut |line: String| println!("{line}");
    let Stores {
        db,
        bucket,
        registry,
        expiring,
    } = &stores;
    let options = Options {
        after,
        limit,
        max_mbps,
        expiring: *expiring,
        ..Options::default()
    };
    verify(db, bucket, registry, &options, out)
        .await
        .exit_code()
}

/// What the server's own configuration says a check reads.
pub(crate) struct Stores {
    /// Its sessions refuse to write.
    pub db: PgPool,
    pub bucket: S3Storage,
    pub registry: RetentionRegistry,
    /// Expiry is `on`.
    pub expiring: bool,
}

impl Stores {
    pub async fn open(cli: &Cli) -> Result<Self, String> {
        let config = Config::resolve(cli).map_err(|e| e.to_string())?;
        Ok(Self {
            registry: RetentionRegistry::from_config(&config)?,
            expiring: matches!(config.depot_expiry, DepotExpiry::On),
            bucket: open_bucket(&config).map_err(|e| format!("the bucket: {e}"))?,
            db: read_only_pool(&config.database_url)
                .await
                .map_err(|e| format!("the database: {e}"))?,
        })
    }
}

/// A small pool whose sessions refuse to write. No statement runs longer than a
/// minute, because an open one holds back vacuum.
pub(crate) async fn read_only_pool(url: &str) -> Result<PgPool, sqlx::Error> {
    PgPoolOptions::new()
        .max_connections(2)
        .after_connect(|conn, _| {
            Box::pin(async move {
                for setting in [
                    "SET default_transaction_read_only = on",
                    "SET statement_timeout = '60s'",
                ] {
                    sqlx::query(setting).execute(&mut *conn).await?;
                }
                Ok(())
            })
        })
        .connect(url)
        .await
}

/// Check the records `options` names, and tell `out` about it line by line.
pub(crate) async fn verify(
    db: &PgPool,
    bucket: &S3Storage,
    registry: &RetentionRegistry,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> Verified {
    let mut verified = Verified {
        totals: Totals::default(),
        end: End::Done,
        resumed: options.after.is_some(),
        expiring: options.expiring,
        last: options.after.clone(),
    };
    match check_records(db, bucket, registry, options, &mut verified, out).await {
        Ok(end) => verified.end = end,
        Err(why) => verified.end = End::Stopped(why.to_string()),
    }
    for line in verified.closing() {
        out(line);
    }
    verified
}

async fn check_records(
    db: &PgPool,
    bucket: &S3Storage,
    registry: &RetentionRegistry,
    options: &Options,
    verified: &mut Verified,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<End, Halt> {
    let migrated = wait_for_migration(&mut *db.acquire().await?, &options.migration, out).await?;
    if migrated == Migrated::No {
        return Err(Halt::NoAnswer(NOT_MIGRATED.to_string()));
    }
    let (epoch,): (i64,) = sqlx::query_as("SELECT epoch FROM depot_borrow_tracking_epoch")
        .fetch_one(db)
        .await?;
    let size = Size::read(db, options).await?;
    for line in size.lines(options) {
        out(line);
    }

    let trees = Trees::within(options.tree_bytes);
    let mut check = Check::of(db, bucket, epoch, options.max_mbps, trees);
    let began = Instant::now();
    let mut left = options.limit.unwrap_or(u64::MAX);
    let mut seen = 0u64;
    let mut unchecked_in_a_row = 0u64;
    let mut cursor = options.after.clone().unwrap_or_default();
    let mut said = Instant::now();
    loop {
        let page = records_after(db, &cursor, epoch).await?;
        if page.is_empty() {
            return Ok(End::Done);
        }
        let keys: Vec<String> = page.iter().map(|r| r.fence_key.clone()).collect();
        let leaving = ready_among(db, registry, &keys).await?;
        for record in page {
            if left == 0 {
                return Ok(End::Limit);
            }
            left -= 1;
            seen += 1;
            let leaves = leaving.contains(&record.fence_key);
            let mut findings = Findings::default();
            let looked = check.record(&record, leaves, &mut findings).await;
            findings.report_packs(&mut verified.totals, out);
            match looked {
                Ok(false) => verified.totals.expired += 1,
                Ok(true) if leaves => verified.totals.leaving += 1,
                Ok(true) => {
                    verified.totals.checked += 1;
                    findings.report(&record, &mut verified.totals, out);
                }
                Err(why) => {
                    verified.totals.unchecked += 1;
                    unchecked_in_a_row += 1;
                    // What was found before that is damage all the same.
                    findings.report(&record, &mut verified.totals, out);
                    out(format!("NOT CHECKED. {record}: {why}"));
                    if unchecked_in_a_row == UNCHECKED_IN_A_ROW {
                        return Err(Halt::NoAnswer(format!(
                            "{UNCHECKED_IN_A_ROW} records in a row could not be checked, the \
                             last one because of {why}"
                        )));
                    }
                    cursor = record.fence_key;
                    continue;
                }
            }
            unchecked_in_a_row = 0;
            cursor = record.fence_key.clone();
            if verified.totals.unchecked == 0 {
                verified.last = Some(record.fence_key);
            }
            if said.elapsed() >= PROGRESS_EVERY {
                said = Instant::now();
                let go_on = match &verified.last {
                    Some(key) => format!("to go on from here: --after {key}"),
                    None => "a record before could not be checked".to_string(),
                };
                let wanted = size.wanted(options);
                out(format!(
                    "{seen} of {wanted} records, {} read, {}; {go_on}",
                    bytes_text(check.pace.read.load(Ordering::Relaxed)),
                    time_left(seen, wanted, began.elapsed()),
                ));
            }
        }
    }
}

/// The dropped trees of a page that were read again.
#[derive(Default)]
struct Again {
    trees: HashMap<Sha, Entries>,
    /// Up to there the page was read again.
    upto: usize,
    /// Not read again, because they were still in memory. What was read can push
    /// them out before their turn.
    there: HashSet<Sha>,
}

impl Again {
    /// Whether to read again the `n`th tree of the page, which was dropped.
    fn is_due(&self, n: usize, tree: &Sha) -> bool {
        !self.trees.contains_key(tree) && (n >= self.upto || self.there.contains(tree))
    }
}

/// Why the check cannot say more.
enum Halt {
    /// Something did not answer.
    NoAnswer(String),
    /// What the record names cannot be read, and never will be.
    Record(String),
}

impl fmt::Display for Halt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::NoAnswer(why) | Self::Record(why)) = self;
        f.write_str(why)
    }
}

impl From<sqlx::Error> for Halt {
    fn from(e: sqlx::Error) -> Self {
        Self::NoAnswer(format!("the database: {e}"))
    }
}

impl From<StorageError> for Halt {
    fn from(e: StorageError) -> Self {
        Self::NoAnswer(format!("the bucket: {e}"))
    }
}

/// The walk of a check for `depot repair-records --mode exact`
/// ([`crate::depot::borrows`]), which notes where each record has good copies.
pub(crate) struct Walk<'a>(Check<'a>);

/// What a [`Walk`] says of a record.
pub(crate) enum Walked {
    /// Each member has a good copy that stays: in the record's own packs or in
    /// one of these.
    Whole(BTreeSet<Stored>),
    /// Some member has none, or could not be read.
    Harmed,
    /// Expiry deleted it meanwhile.
    Expired,
}

impl<'a> Walk<'a> {
    pub fn new(db: &'a PgPool, bucket: &'a S3Storage, epoch: i64, max_mbps: u32) -> Self {
        Self(Check::of(db, bucket, epoch, max_mbps, Trees::within(None)))
    }

    /// Every success record from after borrow tracking began, in the order of
    /// their keys.
    pub async fn records(&self) -> Result<Vec<Record>, sqlx::Error> {
        let mut records: Vec<Record> = Vec::new();
        let mut after = String::new();
        loop {
            let page = records_after(self.0.db, &after, self.0.epoch).await?;
            let Some(last) = page.last() else {
                return Ok(records);
            };
            after = last.fence_key.clone();
            records.extend(page.into_iter().filter(|record| !record.before_edges));
        }
    }

    /// Walk what `record` published, past its retention or not, and tell `out`
    /// what is wrong. An error when the database or the bucket did not answer; the
    /// same record can then be walked again.
    pub async fn record(
        &mut self,
        record: &Record,
        out: &mut (dyn FnMut(String) + Send),
    ) -> Result<Walked, String> {
        let mut findings = Findings::default();
        let looked = self.0.closure(record, &mut findings).await;
        let mut totals = Totals::default();
        findings.report_packs(&mut totals, out);
        if let Err(Halt::NoAnswer(why)) = looked {
            return Err(format!("{why} ({record})"));
        }
        findings.report(record, &mut totals, out);
        match looked {
            Err(why) => {
                out(format!("NOT CHECKED. {record}: {why}"));
                Ok(Walked::Harmed)
            }
            Ok(None) => Ok(Walked::Expired),
            Ok(Some(_)) if findings.harmed > 0 => Ok(Walked::Harmed),
            Ok(Some(others)) => Ok(Walked::Whole(others)),
        }
    }

    /// Bytes read from the bucket so far.
    pub fn read(&self) -> u64 {
        self.0.pace.read.load(Ordering::Relaxed)
    }

    /// How long the database took so far to say where members are.
    pub fn asked(&self) -> Duration {
        self.0.asked
    }
}

/// How much there is, counted before anything is read from the bucket.
struct Size {
    records: i64,
    /// Those after `--after`.
    left: i64,
    without_run: i64,
    packs: i64,
    bytes: i64,
}

impl Size {
    async fn read(db: &PgPool, options: &Options) -> Result<Self, sqlx::Error> {
        let (records, left, without_run): (i64, i64, i64) = sqlx::query_as(
            "SELECT count(*), count(*) FILTER (WHERE r.fence_key > $1), \
                    count(*) FILTER (WHERE ru.id IS NULL) \
             FROM depot_drain_records r LEFT JOIN runs ru ON ru.id = r.run \
             WHERE r.record->>'error' IS NULL",
        )
        .bind(options.after.as_deref().unwrap_or(""))
        .fetch_one(db)
        .await?;
        let (packs, bytes): (i64, i64) = sqlx::query_as(
            "SELECT count(*), COALESCE(sum(bytes), 0)::bigint FROM depot_packs \
             WHERE committed AND kind = 'body'",
        )
        .fetch_one(db)
        .await?;
        Ok(Self {
            records,
            left,
            without_run,
            packs,
            bytes,
        })
    }

    /// The records this check looks at; with a limit of 0, those it would look at
    /// without one.
    fn wanted(&self, options: &Options) -> u64 {
        let left = u64::try_from(self.left).unwrap_or(0);
        match options.limit {
            None | Some(0) => left,
            Some(limit) => limit.min(left),
        }
    }

    fn lines(&self, options: &Options) -> Vec<String> {
        let all = u64::try_from(self.bytes).unwrap_or(0);
        let wanted = self.wanted(options);
        let mut lines = vec![format!(
            "The Depot has {} records and {} packs with {}.",
            self.records,
            self.packs,
            bytes_text(all)
        )];
        let share = wanted as f64 / self.records.max(1) as f64;
        let bytes = (all as f64 * share) as u64;
        let minutes = bytes as f64 / 1e6 / f64::from(options.max_mbps.max(1)) / 60.0;
        let what = match options.limit {
            Some(0) => "Without --limit this check",
            _ => "This check",
        };
        lines.push(format!(
            "{what} looks at {wanted} records and reads about {}, which takes at least {:.0} min \
             at {} MB/s. Looking up where their files are comes on top: once it runs, it says how \
             long the rest takes.",
            bytes_text(bytes),
            minutes.ceil(),
            options.max_mbps
        ));
        if self.without_run > 0 {
            lines.push(format!(
                "{} records belong to Runs that no longer exist. Expiry never deletes them.",
                self.without_run
            ));
        }
        lines
    }
}

fn bytes_text(bytes: u64) -> String {
    let bytes = bytes as f64;
    if bytes < 1e9 {
        format!("{:.1} MB", bytes / 1e6)
    } else {
        format!("{:.1} GB", bytes / 1e9)
    }
}

/// The speed so far, and how long the rest takes at that. The first records are
/// often the slow ones: they read the packs that later ones share.
pub(crate) fn time_left(done: u64, of: u64, took: Duration) -> String {
    let a_minute = done as f64 * 60.0 / took.as_secs_f64().max(0.001);
    let minutes = (of.saturating_sub(done) as f64 / a_minute.max(0.001)).ceil() as u64;
    let left = match minutes {
        0..120 => format!("{minutes} min"),
        _ => format!("{} h", minutes.div_ceil(60)),
    };
    format!("{a_minute:.1} records a minute, at that speed {left} left")
}

/// A success record.
#[derive(sqlx::FromRow)]
pub(crate) struct Record {
    pub fence_key: String,
    run: String,
    step: String,
    attempt: String,
    /// The root of what it published.
    root: String,
    pub posted_at: i64,
    /// It was posted before borrow edges were written.
    before_edges: bool,
    /// Its Run no longer exists, so expiry never deletes it.
    pub without_run: bool,
}

impl fmt::Display for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Run {}, Step {}, Attempt {}",
            self.run, self.step, self.attempt
        )
    }
}

async fn records_after(db: &PgPool, after: &str, epoch: i64) -> Result<Vec<Record>, sqlx::Error> {
    sqlx::query_as(
        "SELECT fence_key, run, step, attempt, \
                COALESCE(record->>'pruned_root', record->>'root', '') AS root, \
                posted_at, posted_at < $2 AS before_edges, \
                NOT EXISTS (SELECT 1 FROM runs WHERE id = depot_drain_records.run) \
                    AS without_run \
         FROM depot_drain_records \
         WHERE record->>'error' IS NULL AND fence_key > $1 \
         ORDER BY fence_key LIMIT $3",
    )
    .bind(after)
    .bind(epoch)
    .bind(RECORDS_PAGE)
    .fetch_all(db)
    .await
}

/// A SHA-256.
type Sha = [u8; 32];

fn sha_of(hex: &str) -> Option<Sha> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut sha = [0; 32];
    for (i, byte) in sha.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(sha)
}

fn hex_of(sha: &Sha) -> String {
    sha.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A tree or a blob of a closure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Member {
    tree: bool,
    sha: Sha,
}

impl Member {
    /// As in the rows.
    fn kind(&self) -> &'static str {
        if self.tree {
            "tree"
        } else {
            "blob"
        }
    }

    fn address(&self) -> String {
        tagged_address(HashAlgo::Sha256, &hex_of(&self.sha))
    }
}

impl fmt::Display for Member {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.kind(), hex_of(&self.sha))
    }
}

/// A pack that holds a member.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Stored {
    pub pack: String,
    pub fence: String,
}

/// Where the good copy of a member is. In the first two it stays while the
/// record lives.
enum Place {
    /// In the record's own packs.
    Own,
    Borrowed(Stored),
    /// In this object, and nothing keeps it for the record.
    Elsewhere(String),
    Nowhere,
}

/// How a record holds a copy. The numbers are those of [`Check::copies`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// In its own packs.
    Own = 0,
    /// In a pack of another fence that stays while the record lives.
    Borrowed = 1,
    Not = 2,
}

/// What reading the copies of one member one by one said.
struct Search {
    place: Place,
    /// The first bad copy of those that stay and why, and how many there are.
    /// The own ones come first, and all of those are read, so what is said does
    /// not depend on the names of the packs.
    first_bad: Option<String>,
    bad: u64,
    own_bad: u64,
    /// The entries of a tree whose good copy was found.
    entries: Option<Entries>,
}

/// What a look at a page of members said.
#[derive(Default)]
struct Looked {
    /// Those with no good copy.
    lost: HashSet<Sha>,
    /// For each tree a pack that has a good copy, unless some copy is bad.
    good: HashMap<Sha, String>,
}

struct Finding {
    member: Member,
    place: Place,
    first_bad: Option<String>,
    bad: u64,
}

/// What is wrong with a record's members, and with the packs read for it.
#[derive(Default)]
struct Findings {
    /// A line for each bad pack.
    bad_packs: Vec<String>,
    listed: Vec<Finding>,
    harmed: usize,
    bad_copies: usize,
}

impl Findings {
    fn add_pack(&mut self, pack: &str, why: &str) {
        self.bad_packs.push(format!("BAD PACK {pack}: {why}"));
    }

    fn add(&mut self, member: Member, search: Search) {
        let shown = match search.place {
            Place::Own | Place::Borrowed(_) if search.own_bad == 0 => return,
            Place::Own | Place::Borrowed(_) => {
                self.bad_copies += 1;
                self.bad_copies <= FINDINGS_MAX
            }
            Place::Elsewhere(_) | Place::Nowhere => {
                self.harmed += 1;
                true
            }
        };
        let bad = match search.place {
            Place::Own | Place::Borrowed(_) => search.own_bad,
            _ => search.bad,
        };
        if shown {
            self.listed.push(Finding {
                member,
                place: search.place,
                first_bad: search.first_bad,
                bad,
            });
        }
    }

    fn enough(&self) -> bool {
        self.harmed >= FINDINGS_MAX
    }

    /// Count and print the bad packs. Each is read once, so this is due whatever
    /// became of the record.
    fn report_packs(&self, totals: &mut Totals, out: &mut (dyn FnMut(String) + Send)) {
        totals.bad_packs += self.bad_packs.len() as u64;
        for line in &self.bad_packs {
            out(line.clone());
        }
    }

    /// Count and print what is wrong with the record's members.
    fn report(&self, record: &Record, totals: &mut Totals, out: &mut (dyn FnMut(String) + Send)) {
        totals.bad_copies += self.bad_copies as u64;
        for finding in &self.listed {
            let what = match &finding.place {
                Place::Nowhere => {
                    totals.lost += 1;
                    "LOST: no good copy".to_string()
                }
                Place::Elsewhere(object) => {
                    totals.at_risk += 1;
                    format!("AT RISK: the good copy in {object} is not kept for this record")
                }
                Place::Own | Place::Borrowed(_) => {
                    "BAD COPY of its own, another one stays".to_string()
                }
            };
            let bad = match (&finding.first_bad, finding.bad) {
                (None, _) => "no pack kept for this record holds it".to_string(),
                (Some(first), 1) => first.clone(),
                (Some(first), bad) => format!("{first}, and {} more", bad - 1),
            };
            out(format!("{what}. {record}: {} ({bad})", finding.member));
        }
        if self.enough() {
            out(format!(
                "{record}: stopped looking after {FINDINGS_MAX} members; there may be more."
            ));
        }
        if self.bad_copies > FINDINGS_MAX {
            out(format!(
                "{record}: {} members have a bad own copy and a good one that stays; the first \
                 {FINDINGS_MAX} are named.",
                self.bad_copies
            ));
        }
    }
}

/// What reading a pack whole said.
enum PackState {
    /// Look at each member by itself: the pack is missing, expired meanwhile,
    /// or bad when no more bad members are kept.
    Doubtful,
    /// It is there; these members of it are bad.
    Read { bad: HashSet<Sha> },
}

/// What the packs of one record hold.
#[derive(Default)]
struct Own {
    packs: Vec<String>,
    /// Per member the packs, by their place in `packs`.
    of: HashMap<Sha, Vec<usize>>,
}

struct Check<'a> {
    db: &'a PgPool,
    bucket: &'a S3Storage,
    epoch: i64,
    /// The other fences that stay while the record in hand lives.
    owners: HashSet<String>,
    /// What its own packs hold.
    own: Own,
    holders: Holders,
    /// Where the record in hand has a good copy of what its own packs lack.
    noted: BTreeSet<Stored>,
    pace: Pace,
    /// How long the lookups took so far.
    asked: Duration,
    /// Every pack looked at so far.
    packs: HashMap<String, PackState>,
    /// How many bad members `packs` remembers.
    bad_members: usize,
    trees: Trees,
}

impl<'a> Check<'a> {
    fn of(db: &'a PgPool, bucket: &'a S3Storage, epoch: i64, max_mbps: u32, trees: Trees) -> Self {
        Self {
            db,
            bucket,
            epoch,
            owners: HashSet::new(),
            own: Own::default(),
            holders: Holders::default(),
            noted: BTreeSet::new(),
            pace: Pace::new(max_mbps),
            asked: Duration::ZERO,
            packs: HashMap::new(),
            bad_members: 0,
            trees,
        }
    }

    /// Read the packs of `record`, and unless it `leaves` say what is wrong
    /// with its closure. `false` when the record expired meanwhile.
    async fn record(
        &mut self,
        record: &Record,
        leaves: bool,
        findings: &mut Findings,
    ) -> Result<bool, Halt> {
        if !leaves && self.closure(record, findings).await?.is_none() {
            return Ok(false);
        }
        // What is left: members that it does not need, or no record does.
        let own: Vec<String> = sqlx::query_scalar(
            "SELECT pack_key FROM depot_packs \
             WHERE fence_key = $1 AND committed AND kind = 'body'",
        )
        .bind(&record.fence_key)
        .fetch_all(self.db)
        .await?;
        self.read_packs(own, findings).await?;
        Ok(true)
    }

    /// Walk what `record` published. Answers where it found a good copy of what
    /// the record's own packs lack; `None` when the record expired meanwhile.
    async fn closure(
        &mut self,
        record: &Record,
        findings: &mut Findings,
    ) -> Result<Option<BTreeSet<Stored>>, Halt> {
        let root = parse_address(&record.root).map_or(record.root.as_str(), |(_, hex)| hex);
        let root = Member {
            tree: true,
            sha: sha_of(root)
                .ok_or_else(|| Halt::Record(format!("its root {root:?} is no address")))?,
        };
        let began = Instant::now();
        self.owners = self.owners_of(record).await?.into_iter().collect();
        self.own = self.own_of(record).await?;
        self.asked += began.elapsed();
        self.noted.clear();
        let mut trees_seen = HashSet::from([root.sha]);
        let mut blobs_seen = HashSet::new();
        let mut trees = vec![root];
        let mut blobs = Vec::new();
        while !trees.is_empty() {
            // From the end, so that few wait.
            let page = trees.split_off(trees.len().saturating_sub(MEMBERS_PAGE));
            let Some(looked) = self.members(record, &page, findings).await? else {
                return Ok(None);
            };
            let mut again = Again::default();
            for (n, &tree) in page.iter().enumerate() {
                if findings.enough() {
                    return Ok(Some(std::mem::take(&mut self.noted)));
                }
                // A tree that is lost has no entries to go on with.
                if looked.lost.contains(&tree.sha) {
                    continue;
                }
                // Dropped to save memory: read it again, and those after it.
                let mut kept = self.trees.get(&tree.sha);
                if kept.is_none() && again.is_due(n, &tree.sha) {
                    self.trees_again(&page, n, &looked.good, &mut again).await?;
                }
                kept = kept.or_else(|| again.trees.remove(&tree.sha));
                let entries = match kept {
                    Some(entries) => entries,
                    // Not good any more, or not found by its pack.
                    None => match self.search(record, &tree).await? {
                        None => return Ok(None),
                        Some(Search {
                            entries: Some(entries),
                            ..
                        }) => {
                            self.trees.keep(tree.sha, entries.clone());
                            entries
                        }
                        Some(search) => {
                            findings.add(tree, search);
                            continue;
                        }
                    },
                };
                for member in entries.iter() {
                    if member.tree {
                        if trees_seen.insert(member.sha) {
                            trees.push(*member);
                        }
                        continue;
                    }
                    if blobs_seen.len() >= BLOBS_SEEN {
                        blobs_seen.clear();
                    }
                    if blobs_seen.insert(member.sha) {
                        blobs.push(*member);
                    }
                    if blobs.len() >= MEMBERS_PAGE {
                        if self.members(record, &blobs, findings).await?.is_none() {
                            return Ok(None);
                        }
                        blobs.clear();
                    }
                }
            }
        }
        let done = self.members(record, &blobs, findings).await?;
        Ok(done.map(|_| std::mem::take(&mut self.noted)))
    }

    /// The fences that stay while `record` lives because of its edges. An edge
    /// protects its owner alone, unless `depot repair-records` dropped other edges of
    /// this record: they said what the owners' own edges say. Then every edge of
    /// every record on the way counts, marked or not.
    ///
    /// A record from before the epoch leads no further: it is deleted without a
    /// look at who borrows from it.
    async fn owners_of(&self, record: &Record) -> Result<Vec<String>, sqlx::Error> {
        let (owners, complete): (Vec<String>, bool) = sqlx::query_as(&format!(
            "WITH RECURSIVE kept (fence) AS ( \
                 SELECT owner_fence FROM depot_fence_borrows WHERE borrower_fence = $1 \
                 UNION \
                 SELECT b.owner_fence FROM kept \
                 JOIN depot_drain_records r ON r.fence_key = kept.fence AND r.posted_at >= $2 \
                 JOIN depot_fence_borrows b ON b.borrower_fence = r.fence_key \
                 WHERE (SELECT bool_or(via_chain) FROM depot_fence_borrows \
                        WHERE borrower_fence = $1)) \
             SELECT ARRAY(SELECT fence FROM kept), {IS_COMPLETE_SQL}"
        ))
        .bind(&record.fence_key)
        .bind(self.epoch)
        .fetch_one(self.db)
        .await?;
        if complete {
            Ok(owners)
        } else {
            Err(incomplete())
        }
    }

    /// Read the dropped trees of `page` again, `from` there on and as many as fit in
    /// one go, from the packs where they are `good`. What it could read goes into
    /// `again`.
    async fn trees_again(
        &mut self,
        page: &[Member],
        from: usize,
        good: &HashMap<Sha, String>,
        again: &mut Again,
    ) -> Result<(), Halt> {
        let mut at = Vec::new();
        let mut wanted = Vec::new();
        for (n, tree) in page.iter().enumerate().skip(from) {
            if again.trees.contains_key(&tree.sha) {
                continue;
            }
            if self.trees.get(&tree.sha).is_some() {
                again.there.insert(tree.sha);
            } else if let Some(pack) = good.get(&tree.sha) {
                at.push(n);
                wanted.push((*tree, pack.clone()));
            }
        }
        // Asked for once: when it is not found so, `search` looks for it.
        again.there.remove(&page[from].sha);
        let began = Instant::now();
        let (read, spans) = places(self.db, &wanted).await?;
        self.asked += began.elapsed();
        for (sha, entries) in read_again(self.bucket, &self.pace, spans).await {
            self.trees.keep(sha, entries.clone());
            again.trees.insert(sha, entries);
        }
        again.upto = again.upto.max(at.get(read).copied().unwrap_or(page.len()));
        Ok(())
    }

    /// Look for a good copy that stays of each of `members`, a page of them.
    /// `None` when the record expired meanwhile.
    async fn members(
        &mut self,
        record: &Record,
        members: &[Member],
        findings: &mut Findings,
    ) -> Result<Option<Looked>, Halt> {
        let packs_of = self.kept_packs(record, members).await?;
        let packs = packs_of.iter().flatten().map(|stored| stored.pack.clone());
        self.read_packs(packs, findings).await?;

        let mut looked = Looked::default();
        for (member, packs) in members.iter().zip(packs_of) {
            let good = |stored: &Stored| {
                matches!(self.packs.get(&stored.pack),
                         Some(PackState::Read { bad }) if !bad.contains(&member.sha))
            };
            if !packs.is_empty() && packs.iter().all(good) {
                if member.tree {
                    looked.good.insert(member.sha, packs[0].pack.clone());
                }
                let others = packs.into_iter().filter(|s| s.fence != record.fence_key);
                self.noted.extend(others);
                continue;
            }
            if findings.enough() {
                break;
            }
            let Some(mut search) = self.search(record, member).await? else {
                return Ok(None);
            };
            if let Some(entries) = search.entries.take() {
                self.trees.keep(member.sha, entries);
            }
            match &search.place {
                Place::Borrowed(stored) => {
                    self.noted.insert(stored.clone());
                }
                Place::Nowhere => {
                    looked.lost.insert(member.sha);
                }
                Place::Own | Place::Elsewhere(_) => {}
            }
            findings.add(*member, search);
        }
        Ok(Some(looked))
    }

    /// Read those of `packs` that were not read before.
    async fn read_packs(
        &mut self,
        packs: impl IntoIterator<Item = String>,
        findings: &mut Findings,
    ) -> Result<(), Halt> {
        let unread: BTreeSet<String> = packs
            .into_iter()
            .filter(|pack| !self.packs.contains_key(pack))
            .collect();
        let (db, bucket, pace) = (self.db, self.bucket, &self.pace);
        let mut reads = futures::stream::iter(unread)
            .map(|pack| async move {
                let read = read_pack(db, bucket, pace, &pack).await;
                (pack, read)
            })
            .buffer_unordered(PACKS_AT_ONCE);
        while let Some((pack, read)) = reads.next().await {
            let read = read?;
            if let Some(why) = read.bad {
                findings.add_pack(&pack, &why);
            }
            for (sha, entries) in read.trees {
                self.trees.keep(sha, entries);
            }
            let state = match read.state {
                PackState::Read { bad } if self.bad_members + bad.len() > BAD_MEMBERS_KEPT => {
                    PackState::Doubtful
                }
                state => state,
            };
            if let PackState::Read { bad } = &state {
                self.bad_members += bad.len();
            }
            self.packs.insert(pack, state);
        }
        Ok(())
    }

    /// For each member the own packs that have it, or without one another pack
    /// that has it and stays while the record lives. One of those is enough: a
    /// member may be in thousands. It is one of a fence the record needs
    /// anyway, or else the newest.
    async fn kept_packs(
        &mut self,
        record: &Record,
        members: &[Member],
    ) -> Result<Vec<Vec<Stored>>, Halt> {
        let began = Instant::now();
        let others = members.iter().filter(|m| !self.own.of.contains_key(&m.sha));
        self.holders.ask(self.db, others).await?;
        let mut needed: HashSet<String> = self.noted.iter().map(|s| s.fence.clone()).collect();
        let mut packs: Vec<Vec<Stored>> = Vec::with_capacity(members.len());
        let mut without = Vec::new();
        for (n, member) in members.iter().enumerate() {
            if let Some(own) = self.own.of.get(&member.sha) {
                let stored = |&pack: &usize| Stored {
                    pack: self.own.packs[pack].clone(),
                    fence: record.fence_key.clone(),
                };
                packs.push(own.iter().map(stored).collect());
                continue;
            }
            // As `kept_sql`.
            let stays = |holder: &&Holder| {
                self.owners.contains(&holder.stored.fence)
                    || (record.before_edges && holder.created_at < self.epoch)
            };
            let mut newest = None;
            let mut known = None;
            for holder in self.holders.of(member).filter(stays) {
                newest = newest.or(Some(&holder.stored));
                if needed.contains(&holder.stored.fence) {
                    known = Some(&holder.stored);
                    break;
                }
            }
            let stored = known.or(newest).cloned();
            match &stored {
                Some(stored) => {
                    needed.insert(stored.fence.clone());
                }
                None => without.push(n),
            }
            packs.push(stored.into_iter().collect());
        }
        // Not among the newest holders, or stored since they were asked for.
        for some in without.chunks(LOOKUP_PAGE) {
            let wanted: Vec<Member> = some.iter().map(|&n| members[n]).collect();
            for (at, stored) in self.others_in_reach(record, &wanted).await? {
                packs[some[at as usize]].push(stored);
            }
        }
        self.asked += began.elapsed();
        Ok(packs)
    }

    /// For each member the newest pack of another fence that has it and stays
    /// while the record lives. This sends all that the record reaches, which can
    /// be thousands of fences, so it is for the few that [`Holders`] leaves.
    async fn others_in_reach(
        &self,
        record: &Record,
        members: &[Member],
    ) -> Result<Vec<(i64, Stored)>, sqlx::Error> {
        let at: Vec<i64> = (0..members.len() as i64).collect();
        let addresses: Vec<String> = members.iter().map(Member::address).collect();
        let kinds: Vec<&str> = members.iter().map(Member::kind).collect();
        let owners: Vec<&String> = self.owners.iter().collect();
        let found: Vec<(i64, String, String)> = sqlx::query_as(&format!(
            "SELECT w.at, o.pack_key, o.fence_key \
             FROM unnest($4::bigint[], $5::text[], $6::text[]) AS w(at, address, kind) \
             CROSS JOIN LATERAL ( \
                 SELECT m.pack_key, p.fence_key FROM depot_pack_members m \
                 JOIN depot_packs p ON p.pack_key = m.pack_key \
                 WHERE m.address = w.address AND p.committed AND {} \
                 ORDER BY p.created_at DESC, p.pack_key LIMIT 1) o",
            kept_sql("w.kind", 7)
        ))
        .bind(&record.fence_key)
        .bind(record.before_edges)
        .bind(self.epoch)
        .bind(&at)
        .bind(&addresses)
        .bind(&kinds)
        .bind(&owners)
        .fetch_all(self.db)
        .await?;
        let stored = |(at, pack, fence)| (at, Stored { pack, fence });
        Ok(found.into_iter().map(stored).collect())
    }

    /// What the committed packs of `record` hold. An own pack has one row per
    /// address, so either kind counts.
    async fn own_of(&self, record: &Record) -> Result<Own, sqlx::Error> {
        let mut own = Own::default();
        let mut rows = sqlx::query_as::<_, (String, String)>(
            "SELECT p.pack_key, m.address FROM depot_packs p \
             JOIN depot_pack_members m ON m.pack_key = p.pack_key \
             WHERE p.fence_key = $1 AND p.committed ORDER BY p.pack_key",
        )
        .bind(&record.fence_key)
        .fetch(self.db);
        while let Some((pack, address)) = rows.try_next().await? {
            if own.packs.last() != Some(&pack) {
                own.packs.push(pack);
            }
            let hex = parse_address(&address).map_or(address.as_str(), |(_, hex)| hex);
            if let Some(sha) = sha_of(hex) {
                own.of.entry(sha).or_default().push(own.packs.len() - 1);
            }
        }
        Ok(own)
    }

    /// Read the copies of `member` one by one: all in the own packs, then until
    /// one is good the others that stay, those that nothing keeps, and last the loose object from before there
    /// were packs, as the Depot's reader does. `None` when the record expired
    /// meanwhile.
    async fn search(&self, record: &Record, member: &Member) -> Result<Option<Search>, Halt> {
        let mut search = Search {
            place: Place::Nowhere,
            first_bad: None,
            bad: 0,
            own_bad: 0,
            entries: None,
        };
        for held in [Held::Own, Held::Borrowed, Held::Not] {
            // Asked after the copies that stay turned out bad: a record that
            // is still here was here all the time.
            if held == Held::Not && !self.lives(record).await? {
                return Ok(None);
            }
            let mut found = false;
            let mut after = String::new();
            'copies: loop {
                let page = self.copies(record, member, held, &after).await?;
                let Some((last, ..)) = page.last() else {
                    break;
                };
                after = last.clone();
                for (pack, fence, offset, len) in page {
                    let range = u64::try_from(offset).ok().zip(u64::try_from(len).ok());
                    match self.read_copy(member, &pack, range).await? {
                        CopyRead::Good(entries) => {
                            found = true;
                            search.entries = entries;
                            search.place = match held {
                                Held::Own => Place::Own,
                                Held::Borrowed => Place::Borrowed(Stored { pack, fence }),
                                Held::Not => Place::Elsewhere(pack),
                            };
                            if held != Held::Own {
                                break 'copies;
                            }
                        }
                        CopyRead::Bad(why) if held != Held::Not => {
                            search.bad += 1;
                            search.first_bad.get_or_insert(format!("{pack}: {why}"));
                        }
                        CopyRead::Bad(_) => {}
                    }
                }
            }
            if held == Held::Own {
                search.own_bad = search.bad;
            }
            if found {
                return Ok(Some(search));
            }
        }
        // Nothing keeps it for the record: the server's garbage collection of
        // loose objects deletes it once no Run's snapshot reaches it.
        let loose = format!("{}s/{}", member.kind(), hex_of(&member.sha));
        match self.bucket.object_len(&loose).await {
            Ok(len) => {
                if let CopyRead::Good(entries) =
                    self.read_copy(member, &loose, Some((0, len))).await?
                {
                    search.entries = entries;
                    search.place = Place::Elsewhere(loose);
                }
            }
            Err(StorageError::NotFound) => {}
            Err(e) => return Err(e.into()),
        }
        Ok(Some(search))
    }

    /// Hash one copy, `(offset, length)` of `object`.
    async fn read_copy(
        &self,
        member: &Member,
        object: &str,
        range: Option<(u64, u64)>,
    ) -> Result<CopyRead, Halt> {
        let size = match self.bucket.object_len(object).await {
            Ok(size) => size,
            Err(StorageError::NotFound) => return Ok(CopyRead::Bad(MISSING)),
            Err(e) => return Err(e.into()),
        };
        let range = range.and_then(|(start, len)| Some((start, start.checked_add(len)?)));
        let Some((start, end)) = range.filter(|(_, end)| *end <= size) else {
            return Ok(CopyRead::Bad(CORRUPT));
        };
        let mut pieces = Pieces::of(self.bucket, &self.pace, object, end);
        let Some((sha, bytes)) = pieces.hash(start, end, member.tree).await? else {
            return Ok(CopyRead::Bad(MISSING));
        };
        if sha != member.sha {
            return Ok(CopyRead::Bad(CORRUPT));
        }
        if !member.tree {
            return Ok(CopyRead::Good(None));
        }
        let entries = bytes.as_deref().and_then(entries_of);
        match entries {
            Some(entries) => Ok(CopyRead::Good(Some(entries))),
            None => Err(Halt::Record(format!(
                "{member} has the right hash and is no tree"
            ))),
        }
    }

    /// The committed copies of `member` that are `held` so, a page of them after
    /// the pack `after`: pack, its fence, offset, length.
    async fn copies(
        &self,
        record: &Record,
        member: &Member,
        held: Held,
        after: &str,
    ) -> Result<Vec<(String, String, i64, i64)>, sqlx::Error> {
        // So that Postgres starts from the few packs of the record.
        let own = match held {
            Held::Own => "AND p.fence_key = $1",
            Held::Borrowed | Held::Not => "",
        };
        sqlx::query_as(&format!(
            "SELECT m.pack_key, p.fence_key, m.byte_offset, m.byte_len FROM depot_pack_members m \
             JOIN depot_packs p ON p.pack_key = m.pack_key \
             WHERE m.address = $4 AND p.committed AND m.pack_key > $7 {own} \
               AND CASE WHEN p.fence_key = $1 THEN 0 WHEN {} THEN 1 ELSE 2 END = $6 \
             ORDER BY m.pack_key LIMIT $8",
            kept_sql("$5::text", 9)
        ))
        .bind(&record.fence_key)
        .bind(record.before_edges)
        .bind(self.epoch)
        .bind(member.address())
        .bind(member.kind())
        .bind(held as i32)
        .bind(after)
        .bind(COPIES_PAGE)
        .bind(self.owners.iter().collect::<Vec<_>>())
        .fetch_all(self.db)
        .await
    }

    async fn lives(&self, record: &Record) -> Result<bool, sqlx::Error> {
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM depot_drain_records WHERE fence_key = $1)")
            .bind(&record.fence_key)
            .fetch_one(self.db)
            .await
    }
}

/// Whether the member row `m` in the pack `p` stays while the record lives
/// (module docs). `$1` is the record's fence, `$2` whether it is from before
/// borrow edges, `$3` when those began, and the parameter `owners` has
/// [`Check::owners`]. An own pack has one row per address, so
/// there either kind counts, as for `claim_closure`.
///
/// The last arm holds only as long as expiry's pre-epoch floor does. It does
/// while there is such a record in reach: the floor falls once nothing from
/// before the epoch is left to protect, and the Depot's residue sweep deletes
/// these records a day after the epoch.
fn kept_sql(kind: &str, owners: u32) -> String {
    format!(
        "(p.fence_key = $1 \
          OR (m.kind = {kind} AND p.fence_key = ANY(${owners}::text[])) \
          OR ($2 AND p.created_at < $3))"
    )
}

const MISSING: &str = "missing from the bucket";
const CORRUPT: &str = "corrupt";

/// What hashing one copy said.
enum CopyRead {
    /// With the entries of a tree.
    Good(Option<Entries>),
    Bad(&'static str),
}

/// Reads one object a piece at a time, so that no member is held whole.
struct Pieces<'a> {
    bucket: &'a S3Storage,
    pace: &'a Pace,
    object: &'a str,
    /// Nothing is wanted from here on.
    end: u64,
    piece: Vec<u8>,
    /// Where `piece` starts.
    at: u64,
}

impl<'a> Pieces<'a> {
    fn of(bucket: &'a S3Storage, pace: &'a Pace, object: &'a str, end: u64) -> Self {
        Self {
            bucket,
            pace,
            object,
            end,
            piece: Vec::new(),
            at: 0,
        }
    }

    /// The hash of `start..end`, and the bytes if they are to be kept and are
    /// no more than a tree can have. `None` when the object is gone.
    async fn hash(
        &mut self,
        start: u64,
        end: u64,
        keep: bool,
    ) -> Result<Option<(Sha, Option<Vec<u8>>)>, Halt> {
        let mut hasher = Sha256::new();
        let mut kept = (keep && end - start <= MAX_TREE_BYTES as u64).then(Vec::new);
        let mut at = start;
        while at < end {
            if at < self.at || at >= self.at + self.piece.len() as u64 {
                let len = PIECE_BYTES.min(self.end - at);
                self.pace.wait(len).await;
                self.piece = match self.bucket.get_range(self.object, at, len).await {
                    Ok(piece) if piece.is_empty() => {
                        return Err(Halt::NoAnswer(format!(
                            "the bucket: {} gave no bytes at {at}",
                            self.object
                        )))
                    }
                    Ok(piece) => piece,
                    Err(StorageError::NotFound) => return Ok(None),
                    Err(e) => return Err(e.into()),
                };
                self.at = at;
            }
            let from = (at - self.at) as usize;
            let to = (self.piece.len() as u64).min(end - self.at) as usize;
            hasher.update(&self.piece[from..to]);
            if let Some(kept) = &mut kept {
                kept.extend_from_slice(&self.piece[from..to]);
            }
            at = self.at + to as u64;
        }
        Ok(Some((hasher.finalize().into(), kept)))
    }
}

/// What reading one pack said.
struct PackRead {
    state: PackState,
    /// The entries of its good trees, so the walk does not read them again.
    trees: Vec<(Sha, Entries)>,
    /// What is wrong with it.
    bad: Option<String>,
}

impl PackRead {
    fn doubtful(bad: Option<String>) -> Self {
        Self {
            state: PackState::Doubtful,
            trees: Vec::new(),
            bad,
        }
    }
}

/// Read one pack from its first member to its last and hash each.
async fn read_pack(
    db: &PgPool,
    bucket: &S3Storage,
    pace: &Pace,
    pack: &str,
) -> Result<PackRead, Halt> {
    let mut members: Vec<(Member, i64, i64)> = Vec::new();
    {
        // Row by row: the addresses take three times the memory as text.
        let mut rows = sqlx::query_as::<_, (String, String, i64, i64)>(
            "SELECT address, kind, byte_offset, byte_len FROM depot_pack_members \
             WHERE pack_key = $1 ORDER BY byte_offset",
        )
        .bind(pack)
        .fetch(db);
        while let Some((address, kind, offset, len)) = rows.try_next().await? {
            let hex = parse_address(&address).map_or(address.as_str(), |(_, hex)| hex);
            // No closure can name another kind of address.
            if let Some(sha) = sha_of(hex) {
                let tree = kind == "tree";
                members.push((Member { tree, sha }, offset, len));
            }
        }
    }
    if members.is_empty() {
        return Ok(PackRead::doubtful(None));
    }
    let size = match bucket.object_len(pack).await {
        Ok(size) => size,
        Err(StorageError::NotFound) => return pack_is_gone(db, pack).await,
        Err(e) => return Err(e.into()),
    };

    let all = members.len();
    let mut bad = HashSet::new();
    let mut spans = Vec::with_capacity(all);
    for (member, offset, len) in members {
        let end = offset.checked_add(len).and_then(|n| u64::try_from(n).ok());
        match (u64::try_from(offset), end) {
            (Ok(start), Some(end)) if start <= end && end <= size => {
                spans.push((member, start, end));
            }
            _ => {
                bad.insert(member.sha);
            }
        }
    }
    let last = spans.iter().map(|span| span.2).max().unwrap_or(0);
    let mut pieces = Pieces::of(bucket, pace, pack, last);
    let mut trees = Vec::new();
    let mut entries_kept = 0;
    for (member, start, end) in spans {
        let keep = member.tree && entries_kept < TREE_ENTRIES_A_PACK;
        let Some((sha, bytes)) = pieces.hash(start, end, keep).await? else {
            return pack_is_gone(db, pack).await;
        };
        if sha != member.sha {
            bad.insert(member.sha);
        } else if let Some(entries) = bytes.as_deref().and_then(entries_of) {
            // One that does not parse is not kept: the walk of a record that
            // needs it says so.
            entries_kept += entries.len() + 1;
            trees.push((sha, entries));
        }
    }
    let why = (!bad.is_empty()).then(|| format!("{} of its {all} members are corrupt", bad.len()));
    Ok(PackRead {
        state: PackState::Read { bad },
        trees,
        bad: why,
    })
}

/// The bucket does not have the pack: is it damage, or did it expire?
async fn pack_is_gone(db: &PgPool, pack: &str) -> Result<PackRead, Halt> {
    let listed: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM depot_packs WHERE pack_key = $1)")
            .bind(pack)
            .fetch_one(db)
            .await?;
    Ok(PackRead::doubtful(listed.then(|| MISSING.to_string())))
}

/// What a tree names; `None` when these bytes are no tree.
fn entries_of(tree: &[u8]) -> Option<Entries> {
    let entries: Vec<TreeEntry> = serde_json::from_slice(tree).ok()?;
    entries
        .into_iter()
        .map(|entry| {
            let (tree, hex) = match entry.target {
                TreeTarget::Tree(tree) => (true, tree.0),
                TreeTarget::Blob(blob) => (false, blob.0),
            };
            let hex = parse_address(&hex).map_or(hex.as_str(), |(_, hex)| hex);
            sha_of(hex).map(|sha| Member { tree, sha })
        })
        .collect()
}

/// Keeps the reads below a rate, and counts them.
struct Pace {
    bytes_per_second: f64,
    /// When the next read may start.
    next: Mutex<Instant>,
    read: AtomicU64,
}

impl Pace {
    fn new(max_mbps: u32) -> Self {
        Self {
            bytes_per_second: f64::from(max_mbps.max(1)) * 1e6,
            next: Mutex::new(Instant::now()),
            read: AtomicU64::new(0),
        }
    }

    /// Wait until `bytes` more may be read.
    async fn wait(&self, bytes: u64) {
        self.read.fetch_add(bytes, Ordering::Relaxed);
        let start = {
            let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
            let start = (*next).max(Instant::now());
            *next = start + Duration::from_secs_f64(bytes as f64 / self.bytes_per_second);
            start
        };
        tokio::time::sleep_until(start).await;
    }
}
