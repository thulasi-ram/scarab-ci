//! The ledger sweep: revokes the forge tokens a unit was given and deletes
//! its value ledger ([`crate::exec::log_ledger`]) once its log needs the
//! values no more. A task of its own on one replica, apart from the log tail
//! that reads the ledger.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use scarab_engine::stores::LeaseStore;
use scarab_engine::{LogStreamId, Timestamp};

use crate::logs::LogService;

/// How long a unit's ledger may be kept, measured from its oldest
/// generation, once the unit is not running: the longest step timeout, the
/// provisioning deadline and an hour.
const LEDGER_HARD_CAP_MS: i64 = (scarab_pipeline::MAX_STEP_TIMEOUT_SECS as i64
    + scarab_engine::PROVISIONING_DEADLINE_SECS as i64
    + 3600)
    * 1000;

/// The lease one replica holds to run the ledger sweep.
pub const LEDGER_SWEEP_LEASE: &str = "ledger-sweep";

/// How often the ledger sweep runs.
pub const LEDGER_SWEEP_EVERY: Duration = Duration::from_secs(30);

/// The longest the ledger sweep waits on one unit's revocations.
pub const LEDGER_REVOKE_TIMEOUT: Duration = Duration::from_secs(20);

/// The longest one ledger sweep pass runs; the units it did not reach are
/// the next pass's.
pub const LEDGER_SWEEP_PASS_BOUND: Duration = Duration::from_secs(300);

/// The ledger sweep lease's TTL: longer than a pass, so a pass in progress
/// is never taken over.
const LEDGER_SWEEP_LEASE_TTL_MS: i64 = 360_000;

/// Units one page of a ledger sweep pass reads.
const LEDGER_SWEEP_PAGE: u32 = 100;

/// What one ledger sweep pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LedgerSweep {
    /// Ledgers purged.
    pub purged: usize,
    /// Units whose revocation failed or timed out: each waits out its
    /// backoff before it is tried again.
    pub failed: usize,
}

/// One ledger sweep pass (I7, I8): the due units, oldest first, skipping
/// units whose revocation is backing off, page after page. Each unit's
/// minted tokens not revoked yet are revoked under
/// [`LEDGER_REVOKE_TIMEOUT`]; a unit whose revocation succeeded is purged;
/// one that failed or timed out backs off (one minute, doubling to an
/// hour) and is purged anyway once past its hard cap (logging where, never
/// the tokens). A unit in backoff is left out of the next page, so units
/// that keep failing never hide the ones behind them. The pass ends when a
/// page brings no unit it has not seen, or at [`LEDGER_SWEEP_PASS_BOUND`].
pub async fn sweep_ledgers(
    logs: &LogService,
    forge: &dyn scarab_forge::ForgePort,
    now: Timestamp,
) -> LedgerSweep {
    let deadline = tokio::time::Instant::now() + LEDGER_SWEEP_PASS_BOUND;
    let mut out = LedgerSweep::default();
    let mut seen: HashSet<LogStreamId> = HashSet::new();
    while tokio::time::Instant::now() < deadline {
        let due = match logs
            .units_to_purge(now, LEDGER_HARD_CAP_MS, LEDGER_SWEEP_PAGE)
            .await
        {
            Ok(d) => d,
            Err(e) => {
                tracing::debug!(error = %e, "log ledger: the purge query failed");
                break;
            }
        };
        let full = due.len() >= LEDGER_SWEEP_PAGE as usize;
        let fresh: Vec<_> = due
            .into_iter()
            .filter(|c| seen.insert(c.unit.clone()))
            .collect();
        if fresh.is_empty() {
            break;
        }
        for c in fresh {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            sweep_unit(logs, forge, &c, now, &mut out).await;
        }
        if !full {
            break;
        }
    }
    out
}

/// Revoke and purge one due unit (see [`sweep_ledgers`]).
async fn sweep_unit(
    logs: &LogService,
    forge: &dyn scarab_forge::ForgePort,
    c: &scarab_engine::PurgeCandidate,
    now: Timestamp,
    out: &mut LedgerSweep,
) {
    if c.row.revoke_attempted_at.is_none() {
        let revoked = tokio::time::timeout(
            LEDGER_REVOKE_TIMEOUT,
            crate::exec::forge_token::revoke_ledger_generations(
                logs,
                forge,
                &c.unit,
                crate::exec::forge_token::RevokeScope::All,
                now,
            ),
        )
        .await
        .unwrap_or(false);
        if revoked {
            let _ = logs.mark_unit_revoked(&c.unit, now).await;
        } else if !c.past_cap {
            out.failed += 1;
            if let Err(e) = logs.record_revoke_failure(&c.unit, now).await {
                tracing::debug!(error = %e, "log ledger: recording a failed revocation failed");
            }
            return;
        } else {
            tracing::warn!(
                run = %c.unit.run.0, step = %c.unit.step.0, attempt = %c.unit.attempt.0,
                "log ledger: purging a unit whose forge tokens could not all be revoked; \
                 they expire on their own"
            );
        }
    }
    // At the generation the candidate was read at: one written since (a
    // late launch) holds a token this pass may not have revoked, and waits
    // for the next pass.
    match logs.purge_unit(&c.unit, c.row.gen).await {
        Ok(true) => out.purged += 1,
        Ok(false) => {}
        Err(e) => tracing::debug!(error = %e, "log ledger: purge failed; retried"),
    }
}

/// Run the ledger sweep every [`LEDGER_SWEEP_EVERY`] while this process
/// (`owner`) holds [`LEDGER_SWEEP_LEASE`] in `db`, the store `logs` writes
/// to: one replica sweeps. Its own task,
/// off the scheduler's tick, so a forge that does not answer delays
/// nothing else. When `stop` resolves, a pass under way is abandoned and
/// the lease let go, so another replica sweeps on its next turn rather
/// than after the lease's TTL (each revocation is idempotent).
pub fn spawn_ledger_sweeper(
    logs: Arc<LogService>,
    db: Arc<dyn LeaseStore>,
    forge: Arc<dyn scarab_forge::ForgePort>,
    owner: String,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::pin!(stop);
        loop {
            let pass = async {
                let held = matches!(
                    db.lease(LEDGER_SWEEP_LEASE, &owner, LEDGER_SWEEP_LEASE_TTL_MS).await,
                    Ok(l) if l.owner == owner
                );
                if held {
                    let pass = sweep_ledgers(&logs, forge.as_ref(), now()).await;
                    if pass.failed > 0 {
                        tracing::info!(
                            purged = pass.purged,
                            failed = pass.failed,
                            "log ledger sweep: some revocations failed; each is retried after its backoff"
                        );
                    }
                }
            };
            tokio::select! {
                _ = &mut stop => break,
                () = pass => {}
            }
            tokio::select! {
                _ = &mut stop => break,
                () = tokio::time::sleep(LEDGER_SWEEP_EVERY) => {}
            }
        }
        if let Err(e) = db.release_lease(LEDGER_SWEEP_LEASE, &owner).await {
            tracing::warn!(error = %e, "log ledger sweep: could not let the lease go; another replica sweeps after its TTL");
        }
    })
}

fn now() -> Timestamp {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    Timestamp(since.map_or(0, |d| d.as_millis() as i64))
}
