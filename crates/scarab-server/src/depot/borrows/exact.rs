//! `--mode exact`: give each record rows to the fences it needs, and to no
//! other, so that old outputs can expire.
//!
//! After `trim` a record leads to nearly every one before it, by way of others,
//! because the records from before 0.28.1 named all of them. What a record needs
//! only its files can say. So this walks what each published, as
//! [`crate::depot::verify`] does, and notes where a good copy is of what its own
//! packs lack. [`needs`](super::needs) decides, [`write`](super::write) changes
//! the rows in one transaction. Until then nothing is written, and a run that is
//! stopped leaves the rows as they were.
//!
//! **Every** success record from after borrow tracking began is walked, also one
//! that expiry may delete now. Left out, it would keep its rows and those of all
//! it leads to, and expiry would delete that chain one record a pass.
//!
//! **Cost.** Each pack is read once, at `--max-mbps`. The database is asked for
//! what each record stored and, once, for the packs of each member; after a
//! record it rests as long as that took. Memory: that of a check, and about 40
//! bytes for each row, before and after.

use std::collections::{BTreeSet, HashMap, HashSet};

use futures::TryStreamExt as _;
use scarab_storage_s3::S3Storage;
use sqlx::{PgConnection, PgPool};
use tokio::time::Instant;

use super::needs::{Forecast, Found, Needs, Rows, Sum};
use super::write::{needs_of, write, Basis};
use super::{
    check_disk, check_marks, close, free_disk, hold_off_expiry, megabytes, rows_of_records,
    wait_until_ready, End, Facts, Options, PROGRESS_EVERY,
};
use crate::depot::depot_expiry::{past_retention, RetentionRegistry};
use crate::depot::verify::{time_left, Record, Stored, Walk, Walked};

/// What the walk reads. The sessions of `db` need not be able to write.
pub(crate) struct Reads<'a> {
    pub db: &'a PgPool,
    pub bucket: &'a S3Storage,
    pub registry: &'a RetentionRegistry,
}

/// Do what `options` say on `db`, and tell `out` about it line by line. The
/// session ends with it, and its lock too.
pub(crate) async fn exact(
    mut db: PgConnection,
    reads: &Reads<'_>,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> End {
    let end = work(&mut db, reads, options, out).await;
    close(db, end, out).await
}

async fn work(
    db: &mut PgConnection,
    reads: &Reads<'_>,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<End, End> {
    wait_until_ready(db, options, out).await?;
    check_marks(db).await?;
    let mut free = 0;
    if options.on {
        free = free_disk(options)?;
        hold_off_expiry(db, options.limits.pass_wait).await?;
    }
    let facts = Facts::read(db).await?;
    for line in facts.lines() {
        out(line);
    }

    let (epoch,): (i64,) = sqlx::query_as("SELECT epoch FROM depot_borrow_tracking_epoch")
        .fetch_one(&mut *db)
        .await?;
    let mut walk = Walk::new(reads.db, reads.bucket, epoch, options.max_mbps);
    let records = walk.records().await?;
    check_size(db, options, records.len() as u64).await?;
    // After the records: a record and its rows come together.
    let mut rows = Rows::default();
    {
        let mut read = rows_of_records(db);
        while let Some((borrower, owner, flagged)) = read.try_next().await? {
            rows.add(&borrower, &owner, flagged);
        }
    }

    let work = Work {
        records: &records,
        facts: &facts,
        options,
    };
    let (found, packs) = walk_all(db, &mut walk, &mut rows, &work, out).await?;
    let past = past_retention(reads.db, reads.registry).await?;
    let without_run = records.iter().filter(|record| record.without_run);
    let without_run: HashSet<String> = without_run.map(|r| r.fence_key.clone()).collect();
    // Seconds of work at the limit.
    let computed = tokio::task::spawn_blocking(move || {
        let needs = Needs::of(&rows, found)?;
        let without_run: HashSet<&str> = without_run.iter().map(String::as_str).collect();
        let now = Forecast::of(&rows, &needs, &past, &without_run);
        let after = needs.applied(&rows);
        let then = Forecast::of(&after, &needs, &past, &without_run);
        Ok::<_, String>((rows, needs, after.len(), now, then))
    });
    let (rows, needs, rows_after, now, then) = computed
        .await
        .map_err(|e| End::Refused(format!("the computation ended: {e}")))?
        .map_err(|why| {
            End::Refused(format!(
                "PROOF FAILED: {why}. This is a fault in Scarab: please report it"
            ))
        })?;

    let named: HashMap<&str, &Record> = records.iter().map(|r| (r.fence_key.as_str(), r)).collect();
    for (record, others) in needs.holding_back(&rows) {
        out(format!(
            "NOT CONVERTED. {}: it keeps its rows, and so do {others} records it leans on.",
            named[record]
        ));
    }
    let change = needs.change(&rows);
    let written = facts.wal_since(db).await?;
    let takes = needs_of(&change);
    out(format!(
        "{} records with {} rows, {rows_after} after. To write: {} new rows, and {} go. It needs \
         up to {} of free disk.",
        records.len(),
        rows.len(),
        change.insert.len(),
        change.delete.len(),
        megabytes(takes),
    ));
    let gone = records.iter().filter(|record| record.without_run).count();
    for line in forecast_lines(&now, &then, &named, needs.unconverted(), gone) {
        out(line);
    }
    if rows_after as u64 > options.limits.exact_rows {
        return Err(End::Refused(format!(
            "{rows_after} rows are more than this command writes at once, {}",
            options.limits.exact_rows
        )));
    }

    if !options.on {
        return Ok(End::Reported);
    }
    if !change.insert.is_empty() || !change.delete.is_empty() {
        check_disk(free, written + takes)?;
        #[cfg(test)]
        if let Some(sql) = &options.faults.after_walk {
            super::swap::run(db, sql).await?;
        }
        let basis = Basis {
            records: &records,
            rows: &rows,
            packs: &packs,
        };
        write(db, &basis, &change, options).await?;
        out(format!(
            "Written: {} new rows, {} deleted.",
            change.insert.len(),
            change.delete.len()
        ));
    } else if needs.unconverted() == 0 {
        return Ok(End::Nothing);
    }
    match needs.unconverted() {
        0 => Ok(End::Exact),
        kept => Ok(End::Partly(kept)),
    }
}

/// Refuse a table on which `trim` is still due, and one that is too large.
async fn check_size(db: &mut PgConnection, options: &Options, records: u64) -> Result<(), End> {
    let limits = &options.limits;
    let due = limits.exact_rows_each.saturating_mul(records.max(1));
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM (SELECT 1 FROM depot_fence_borrows LIMIT $1) b")
            .bind(i64::try_from(due.max(limits.exact_rows).saturating_add(2)).unwrap_or(i64::MAX))
            .fetch_one(&mut *db)
            .await?;
    // Without the mark.
    let rows = u64::try_from(rows - 1).unwrap_or(0);
    if rows > due {
        return Err(End::Refused(format!(
            "{records} records have more than {due} rows, so most of those only repeat others. \
             Run --mode trim first: it removes them and gives the disk back"
        )));
    }
    if rows > limits.exact_rows {
        return Err(End::Refused(format!(
            "the table has more than {} rows, which is the most this command handles",
            limits.exact_rows
        )));
    }
    Ok(())
}

/// What [`walk_all`] goes by.
struct Work<'a> {
    records: &'a [Record],
    facts: &'a Facts,
    options: &'a Options,
}

/// [`Walk::record`], as often as it gets no answer: an hour of reading is not to
/// be lost for one bucket error.
async fn walk_one(
    walk: &mut Walk<'_>,
    record: &Record,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<Walked, End> {
    let mut again = 1;
    loop {
        match walk.record(record, out).await {
            Ok(walked) => return Ok(walked),
            Err(why) if again >= options.limits.tries => return Err(End::Refused(why)),
            Err(why) => out(format!("No answer: {why}. Trying this record again soon.")),
        }
        again += 1;
        tokio::time::sleep(options.limits.pause).await;
    }
}

/// Walk every record. The packs are those that the records found whole need of
/// others.
async fn walk_all(
    db: &mut PgConnection,
    walk: &mut Walk<'_>,
    rows: &mut Rows,
    work: &Work<'_>,
    out: &mut (dyn FnMut(String) + Send),
) -> Result<(Found, BTreeSet<Stored>), End> {
    let Work {
        records,
        facts,
        options,
    } = *work;
    let mut found = Found::default();
    let mut packs = BTreeSet::new();
    let mut noted = 0;
    let began = Instant::now();
    let mut said = began;
    for (n, record) in records.iter().enumerate() {
        let asked = walk.asked();
        match walk_one(walk, record, options, out).await? {
            Walked::Whole(stored) => {
                let owners = stored.iter().map(|stored| stored.fence.as_str());
                noted += found.whole(rows, &record.fence_key, owners) as u64;
                packs.extend(stored);
            }
            Walked::Harmed => found.harmed(rows, &record.fence_key),
            Walked::Expired if options.on => {
                return Err(End::Refused(format!(
                    "{record} was deleted during the read, although expiry is held off"
                )));
            }
            Walked::Expired => out(format!("{record} expired meanwhile.")),
        }
        if noted > options.limits.exact_rows {
            return Err(End::Refused(format!(
                "the first {} records need {noted} rows, more than this command writes at once, {}",
                n + 1,
                options.limits.exact_rows
            )));
        }
        // It also keeps the session with the lock from being idle.
        let written = facts.wal_within(db, options).await?;
        if said.elapsed() >= PROGRESS_EVERY {
            said = Instant::now();
            let (done, of) = (n as u64 + 1, records.len() as u64);
            out(format!(
                "{done} of {of} records, {} read, {}. {} of WAL written meanwhile.",
                megabytes(walk.read()),
                time_left(done, of, began.elapsed()),
                megabytes(written)
            ));
        }
        tokio::time::sleep(walk.asked().saturating_sub(asked)).await;
    }
    Ok((found, packs))
}

/// The numbers a person decides on.
fn forecast_lines(
    now: &Forecast,
    then: &Forecast,
    named: &HashMap<&str, &Record>,
    unconverted: usize,
    without_run: usize,
) -> Vec<String> {
    let size = |sum: &Sum| {
        format!(
            "{} outputs with {} packs, {} in the bucket and {} rows of depot_pack_members",
            sum.outputs,
            sum.packs,
            megabytes(u64::try_from(sum.bytes).unwrap_or(0)),
            sum.members
        )
    };
    let mut lines = vec![
        format!("Past their retention: {}.", size(&then.past)),
        format!(
            "Can go with the rows as they are: {}.",
            size(&now.in_the_end)
        ),
        format!(
            "Can go with exact rows: {}. {} of them at once, the others after those.",
            size(&then.in_the_end),
            then.at_once.outputs
        ),
    ];
    lines.push(
        "The database's files do not get smaller by it: it uses the space of those rows for new \
         ones."
            .to_string(),
    );
    let stays: Vec<String> = [
        (
            &then.needed,
            "an output within its retention needs a file of them",
        ),
        (
            &then.without_run,
            "an output of a Run that no longer exists needs a file of them",
        ),
        (
            &then.floor,
            "a Run from before Scarab recorded which output needs which can still need them",
        ),
        (&then.by_floor, "one of those needs a file of them"),
        (
            &then.unconverted,
            "a record that was not converted has a row to them",
        ),
    ]
    .iter()
    .filter(|(sum, _)| sum.outputs > 0)
    .map(|(sum, why)| format!("  {}: {why}.", size(sum)))
    .collect();
    if !stays.is_empty() {
        lines.push("These stay:".to_string());
        lines.extend(stays);
    }
    if !then.holders.is_empty() {
        lines.push(
            "Who holds the most of them directly. One output can count for several:".to_string(),
        );
        lines.extend(then.holders.iter().map(|(fence, held)| {
            let holder = named.get(fence.as_str());
            let holder = holder.map_or_else(|| fence.clone(), |record| record.to_string());
            format!("  {holder}: {}.", size(held))
        }));
    }
    if without_run > 0 {
        lines.push(format!(
            "{without_run} records belong to Runs that no longer exist. Expiry never deletes them."
        ));
    }
    if unconverted > 0 {
        lines.push(format!(
            "{unconverted} records cannot be converted, and `exact` ends with 1. Do not set \
             SCARAB_DEPOT_EXPIRY to `on` then."
        ));
    }
    lines
}
