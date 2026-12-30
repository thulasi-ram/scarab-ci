//! The daily report on old Runs: once a day for the whole install, one replica
//! logs how many Runs are past their period, how many of them could go and why
//! the others would stay, and how large the tables are. It deletes nothing.

use std::sync::Arc;
use std::time::Duration;

use scarab_db_postgres::run_expiry::{OldRuns, RunExpiryReport};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::LeaseStore;
use scarab_engine::{Clock, DbError};

use crate::base::metrics;
use crate::config::RunExpiry;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// How often a replica asks whether a report is due.
const TICK: Duration = Duration::from_secs(60 * 60);

/// How many tables a report names; it adds up the others.
const TABLES_NAMED: usize = 8;

/// Report on old Runs in a task of its own, so that a long count holds up no
/// other sweep. `None` in mode `off`, and then nothing runs.
pub fn spawn_run_expiry(
    pg: Arc<PostgresDb>,
    clock: Arc<dyn Clock>,
    mode: RunExpiry,
    days: u32,
) -> Option<tokio::task::JoinHandle<()>> {
    metrics::set_run_expiry_mode(mode.as_str());
    if mode == RunExpiry::Off {
        return None;
    }
    Some(tokio::spawn(async move {
        loop {
            match report_run_expiry(&pg, clock.as_ref(), days).await {
                Ok(None) => {}
                Ok(Some(report)) => {
                    for line in lines(&report, days) {
                        tracing::info!("{line}");
                    }
                    metrics::set_run_expiry_report(Some(report));
                }
                Err(e) => {
                    tracing::warn!(error = %e, "run expiry: no report could be made");
                    metrics::set_run_expiry_report(None);
                }
            }
            tokio::time::sleep(TICK).await;
        }
    }))
}

/// Count the old Runs if no replica did in the last 24 hours with this period.
/// `None` when one did. Another period is counted at once: an operator who
/// changes it wants to see what it changes. A count that failed used up its day,
/// so that a database too small for it is not asked every hour. The day goes by the
/// earlier of the two clocks: one report claimed far ahead would be the last for as
/// long.
pub async fn report_run_expiry(
    pg: &PostgresDb,
    clock: &dyn Clock,
    days: u32,
) -> Result<Option<RunExpiryReport>, DbError> {
    let now = pg.earlier_clock(clock.now().await).await?;
    let claim = format!("run-expiry-report:{days}");
    if !pg.claim_periodic(&claim, DAY_MS, now.0).await? {
        return Ok(None);
    }
    pg.run_expiry_report(now, i64::from(days) * DAY_MS)
        .await
        .map(Some)
}

/// The report as the log has it: the old Runs, then all that ended and the
/// tables.
fn lines(report: &RunExpiryReport, days: u32) -> [String; 2] {
    let RunExpiryReport {
        ended,
        first_ended_at,
        table_bytes,
        old,
    } = report;
    let old = match (first_ended_at, old) {
        (None, _) => "no Run has ended yet.".to_string(),
        (Some(_), None) => format!(
            "the Runs that ended more than {days} days ago could not be counted; the warning before \
             this line says why. The next try is in a day."
        ),
        (Some(first), Some(old)) if old.past == 0 => format!(
            "no Run ended more than {days} days ago; the first one will have on {}.",
            date(first + i64::from(days) * DAY_MS)
        ),
        (
            Some(_),
            Some(OldRuns {
                past,
                free,
                deploy,
                approved,
                fork_approved,
                pinned,
                logs,
                artifacts,
                outputs,
            }),
        ) => format!(
            "{past} Runs ended more than {days} days ago. {free} could go. {} would stay: {deploy} \
             Deploy Runs, {approved} with a Gate that somebody approved, {fork_approved} of a fork \
             that somebody approved, {pinned} pinned. {} wait until their files are deleted: \
             {logs} for logs, {artifacts} for artifacts, {outputs} for stored outputs.",
            deploy + approved + fork_approved + pinned,
            logs + artifacts + outputs,
        ),
    };
    let since = first_ended_at.map_or(String::new(), |at| format!(", the first on {}", date(at)));
    let (named, others) = table_bytes.split_at(table_bytes.len().min(TABLES_NAMED));
    let mut tables: Vec<String> = named
        .iter()
        .map(|(table, bytes)| format!("{table} {}", size(*bytes)))
        .collect();
    if !others.is_empty() {
        let bytes = others.iter().map(|(_, bytes)| bytes).sum();
        tables.push(format!("{} others {}", others.len(), size(bytes)));
    }
    [
        format!("run expiry (report): {old} Nothing was deleted."),
        format!(
            "run expiry (report): {ended} Runs ended so far{since}. Tables with rows of Runs: {}.",
            tables.join(", ")
        ),
    ]
}

/// The day `at` is in, in UTC.
fn date(at: i64) -> String {
    match chrono::DateTime::from_timestamp_millis(at) {
        Some(time) => time.format("%Y-%m-%d").to_string(),
        None => format!("{at} ms"),
    }
}

fn size(bytes: i64) -> String {
    const MB: i64 = 1024 * 1024;
    if bytes < MB {
        format!("{} kB", bytes / 1024)
    } else {
        format!("{} MB", bytes / MB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On a young install the report says when the first Run will be old, and
    /// on an older one the numbers of its parts add up to the first.
    /// Kills: a report of zeros on an install where no Run is old yet, or where the
    /// count failed; approvals of Gates and of fork Runs in one number.
    #[test]
    fn the_report_says_something_on_every_install() {
        let young = RunExpiryReport {
            ended: 12,
            // 2026-10-17, noon.
            first_ended_at: Some(1_792_238_400_000),
            table_bytes: (0..10)
                .map(|i| (format!("t{i}"), 5 * 1024 * 1024))
                .collect(),
            old: Some(OldRuns::default()),
        };
        let [old, all] = lines(&young, 400);
        assert_eq!(
            old,
            "run expiry (report): no Run ended more than 400 days ago; the first one will have on \
             2027-11-21. Nothing was deleted."
        );
        assert!(all.contains("12 Runs ended so far, the first on 2026-10-17."));
        assert!(all.ends_with("t7 5 MB, 2 others 10 MB."), "{all}");

        let failed = RunExpiryReport {
            old: None,
            ..young.clone()
        };
        let [old, same] = lines(&failed, 400);
        assert!(old.contains("could not be counted"), "{old}");
        assert_eq!(same, all);

        let older = RunExpiryReport {
            old: Some(OldRuns {
                past: 1412,
                free: 1160,
                deploy: 180,
                approved: 40,
                fork_approved: 4,
                pinned: 8,
                artifacts: 20,
                ..Default::default()
            }),
            ..young
        };
        let [old, _] = lines(&older, 30);
        for part in [
            "1412 Runs ended more than 30 days ago. 1160 could go. 232 would stay: ",
            "40 with a Gate that somebody approved, 4 of a fork that somebody approved",
            "20 wait until their files are deleted: 0 for logs, 20 for artifacts",
        ] {
            assert!(old.contains(part), "{part}: {old}");
        }
    }
}
