//! Committed-fence retention expiry (git-bug 6499fb1; ADR-0065, ADR-0067).
//!
//! The CONTROL PLANE selects and executes: victim selection needs `runs.status`,
//! `runs.updated_at`, `runs.snapshots_pinned_at` — all control-plane-owned
//! policy — while the deletion itself is pure SQL over the `depot_*` tables in
//! the same Postgres. This pass deletes **POINTERS ONLY** (the four row
//! families of a fence: `depot_pack_members`, `depot_packs`,
//! `depot_drain_records`, and the fence's *outbound* `depot_fence_borrows`);
//! the bytes go rowless and the Depot's shipped orphan reclaimer
//! (`reclaim_orphan_packs_once`, git-bug ad79c90) collects them behind its
//! two-observation grace, at least one cadence later. This module is the ONE
//! licensed deleter of committed pack rows — see the STOP LINE above
//! `pack_reclaim_pass` in `workspaced`.
//!
//! **The deletion contract** (defined by git-bug ec294b7): fence F is
//! deletable when its run is terminal and past the pack-retention TTL and not
//! pinned, AND no borrow edge on F has a borrower whose drain record still
//! lives (borrower-record lifetime = borrower-fence lifetime; the fence
//! residue sweep exempts post-epoch success records for exactly this reason).
//! A record has an edge only for what its own packs lack, and only to ONE
//! holder of each such member, not to every holder. So "no living borrower"
//! says that no record needs F, not that no other fence stores the same
//! content: a fence may go while others that hold its members stay.
//! Deletion is one transaction PER VICTIM FENCE (audit A7 — never batch
//! fences), in this order: `FOR UPDATE` F's `depot_packs` rows FIRST (the
//! drain path's `claim_closure` takes `FOR SHARE OF p` on the pack rows of
//! the owners it chooses — that lock order is what serializes the two passes
//! in both directions, pinned by `the_share_lock_serializes_record_and_expiry_
//! in_both_orders`), then re-read the FULL candidate predicate, then the
//! borrower check, then the deletes. A deadlock (SQLSTATE `40P01`) anywhere
//! aborts the WHOLE pass — the next cadence retries. Another error of one
//! victim leaves that victim alone and the pass goes on.
//!
//! **The pre-epoch reachability floor** (the ec294b7 backfill floor, as
//! amended 2026-08-26): drains that predate `depot_borrow_tracking_epoch`
//! recorded no borrow edges, so a pre-epoch borrower may silently depend on
//! anything. The saving lemma: a pre-epoch borrower's owners are necessarily
//! pre-epoch too (an owner's packs committed before the borrower's POST,
//! which predates the epoch), so unrecorded borrows only ever target packs
//! with `created_at < epoch`. Therefore the floor SCOPES to pre-epoch victims
//! only — a fence whose packs predate the epoch, and the committed-recordless
//! arm below — while post-epoch fences expire on borrow edges alone, from day
//! one. The floor itself is control-plane REACHABILITY, not record-existence:
//! pre-epoch committed content is deletable only when NO pre-epoch run
//! (`runs.created_at < epoch`) is still reachable — non-terminal, or within
//! the workspace TTL, or pinned. Records stay on their 24h-scale residue
//! sweep; the floor is not keyed on them, so it drains on the workspace TTL
//! rather than deadlocking on an exemption.
//!
//! **The committed-recordless arm** (audit A3, folded into the same floor):
//! committed packs with NO drain record and `created_at < epoch` are pre-epoch
//! debris whose record was residue-swept before fence expiry existed. They are
//! deletable ONLY once that same reachability floor has drained — one arm, one
//! predicate, never a standalone rule — and still only through the per-victim
//! transaction's borrower check.
//!
//! **The early arm** (ADR 0113): an admin asked to delete the outputs of one Run
//! before their retention ends. Its fences are victims like any other, with every
//! check above except the age. Instead, the Run ended so long ago that no
//! workspace token of it is good any more ([`FENCE_RESIDUE_TTL_SECS`]): a drain
//! that came after the deletion would store the output again. A fence that
//! another Run borrows from stays, whole, until a pass after that one's goes.
//! What a Run whose creation failed had stored of its file inputs goes the same
//! way: nothing names those bytes, and they can be a copy of a file that an admin
//! has had deleted.
//!
//! **Units** (audit f4): `runs.updated_at`/`runs.created_at` are epoch
//! MILLIS; `depot_packs.created_at`, `depot_drain_records.posted_at` and the
//! epoch are epoch SECONDS. Every cutoff is derived from Postgres `now()` —
//! one clock authority — and converted through [`cutoff_ms`], which has its
//! own named test.
//!
//! A rerun can flip a terminal run back to non-terminal, so candidacy read
//! outside the victim transaction is advisory: the transaction re-reads the
//! full predicate before deleting (audit A2), under a share lock on the Run's
//! row, so a pin that has answered is never followed by the deletion. A Rerun
//! that planned just before the deletion still fails loudly at its inputs, and
//! the next one widens (the ADR-0061 widened-rerun contract).

use std::collections::{HashMap, HashSet};

use scarab_engine::ports::RetentionPeriods;
use sqlx::postgres::PgArguments;
use sqlx::{Arguments, PgPool};

use crate::base::config::{Config, DepotExpiry};
use crate::depot::edges::{incomplete, IS_COMPLETE_SQL};
use crate::depot::workspaced::{is_deadlock, FENCE_RESIDUE_TTL_SECS, PACK_RECLAIM_ADVISORY_LOCK};

/// Victim fences processed per arm per pass — bounds one pass's work; the
/// loop catches up. Same figure as the retention sweeper's `SWEEP_BATCH`.
/// `pub(crate)` so the starvation test seeds its blocker population FROM
/// this figure — a retune must retune the test with it.
///
/// What a pass deletes has a limit of its own, `SCARAB_DEPOT_EXPIRY_BATCH`. With
/// a lower one a pass still nominates so many: a victim that is declined each
/// time would otherwise keep all those behind it.
pub(crate) const EXPIRY_BATCH: u32 = 100;

/// The DB spellings of the terminal run states, as one SQL `IN` list. The
/// same literal set every retention query in `scarab-db-postgres` uses
/// (`prunable_log_runs` et al.); `terminal_set_matches_the_domain` below
/// verifies it against `RunStatus::is_terminal` so a new run state cannot
/// silently widen or narrow expiry.
const TERMINAL_RUN_STATUSES_SQL: &str = "('succeeded', 'failed', 'cancelled', 'dead_lettered')";

/// The Rust-side twin of [`TERMINAL_RUN_STATUSES_SQL`], for the in-transaction
/// re-read (which fetches the row and evaluates the predicate in code so the
/// S2 per-profile cutoffs slot in without another query shape).
fn is_terminal_status(status: &str) -> bool {
    matches!(
        status,
        "succeeded" | "failed" | "cancelled" | "dead_lettered"
    )
}

/// The flat class TTLs, in seconds — the env knobs, and the fallback for any
/// class a [`RetentionProfile`](scarab_pipeline::RetentionProfile) leaves
/// unset.
#[derive(Debug, Clone, Copy)]
pub struct ExpiryTtls {
    /// How long a terminal run's PACKS are kept (`SCARAB_RETENTION_PACK_DAYS`).
    /// Boot-validated ≥ the workspace TTL: packs back workspace snapshots, so
    /// a shorter pack TTL would unback durable materialization while roots
    /// are still reachable.
    pub pack_ttl_secs: i64,
    /// The workspace-CAS reachability TTL (`SCARAB_RETENTION_WORKSPACE_DAYS`)
    /// — the "still reachable" window of the pre-epoch floor.
    pub workspace_ttl_secs: i64,
}

/// The operator retention config file (`SCARAB_RETENTION_CONFIG_FILE`,
/// ADR-0065 s2): the named [`RetentionProfile`](scarab_pipeline::
/// RetentionProfile) registry, YAML/JSON, gitops-managed — the
/// `SCARAB_PLACEMENT_CONFIG_FILE` shape exactly. A bad path/parse/validation
/// is a boot failure (ADR-0048).
#[derive(Debug, Clone, Default, serde::Deserialize)]
pub struct RetentionConfigFile {
    #[serde(default)]
    pub profiles: Vec<scarab_pipeline::RetentionProfile>,
}

/// The per-run TTL source (ADR-0065 s2): the operator's named profiles over
/// the flat env fallbacks. A run names a profile through its IR
/// (`runs.ir->>'retention_profile'`), and the name is resolved against the
/// CURRENT registry at sweep time — an operator retune applies retroactively,
/// which is the point. Resolution: named profile; unknown name → warn + the
/// `default`-flagged profile; no name → the `default` profile; no default →
/// the flat env TTLs. A profile field left unset falls back per-class to the
/// flat value. Logs and artifacts go by it too: the retention sweep gets their
/// periods from [`Self::log_periods`] and [`Self::artifact_periods`].
#[derive(Debug, Clone)]
pub struct RetentionRegistry {
    profiles: Vec<scarab_pipeline::RetentionProfile>,
    flat: ExpiryTtls,
}

/// Days → seconds, for the profile fields (the env knobs arrive pre-scaled).
fn days_secs(days: u32) -> i64 {
    i64::from(days) * 24 * 60 * 60
}

impl RetentionRegistry {
    /// The operator's profiles (`SCARAB_RETENTION_CONFIG_FILE`) over the flat
    /// days of `config`. A bad path, parse or validation is an error, and with
    /// it a boot failure (ADR-0048), as for the placement config.
    pub fn from_config(config: &Config) -> Result<Self, String> {
        let flat = ExpiryTtls {
            pack_ttl_secs: days_secs(config.retention_pack_days),
            workspace_ttl_secs: days_secs(config.retention_workspace_days),
        };
        let Some(path) = &config.retention_config_file else {
            return Ok(Self::flat(flat));
        };
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read SCARAB_RETENTION_CONFIG_FILE {path}: {e}"))?;
        let file: RetentionConfigFile = scarab_yaml::from_str(&raw)
            .map_err(|e| format!("invalid retention config {path}: {e}"))?;
        Self::new(file.profiles, flat).map_err(|e| format!("invalid retention config {path}: {e}"))
    }

    /// No profiles configured: every run ages under the flat env TTLs.
    pub fn flat(flat: ExpiryTtls) -> Self {
        Self {
            profiles: Vec::new(),
            flat,
        }
    }

    /// A validated registry: unique non-empty names, at most one `default`
    /// (the shared [`scarab_pipeline::validate_profile_registry`] machinery),
    /// and per profile what the env knobs obey — resolved pack TTL ≥ resolved
    /// workspace TTL, because packs back Workspace Snapshots, and at least one
    /// day for logs and artifacts, as a log is still stored after its Run ends.
    pub fn new(
        profiles: Vec<scarab_pipeline::RetentionProfile>,
        flat: ExpiryTtls,
    ) -> Result<Self, String> {
        scarab_pipeline::validate_profile_registry(&profiles, "retention")?;
        let registry = Self { profiles, flat };
        for p in &registry.profiles {
            for (field, days) in [
                ("log_ttl_days", p.log_ttl_days),
                ("artifact_ttl_days", p.artifact_ttl_days),
            ] {
                if days == Some(0) {
                    return Err(format!(
                        "retention profile `{}` has `{field}: 0`; it must be at least 1. Without \
                         the field the server's own period applies",
                        p.name
                    ));
                }
            }
            let ttls = registry.ttls_of_profile(Some(p));
            if ttls.pack_ttl_secs < ttls.workspace_ttl_secs {
                return Err(format!(
                    "retention profile `{}` resolves pack TTL below the workspace TTL \
                     ({}s < {}s) — packs back Workspace Snapshots, so the pack TTL \
                     must be >= it (ADR-0065/0067)",
                    p.name, ttls.pack_ttl_secs, ttls.workspace_ttl_secs
                ));
            }
        }
        Ok(registry)
    }

    /// How long each Run keeps its logs. `server_days` is for a profile that
    /// does not say.
    pub fn log_periods(&self, server_days: u32) -> RetentionPeriods {
        self.periods(server_days, |p| p.log_ttl_days)
    }

    /// How long each Run keeps its artifacts, as [`Self::log_periods`].
    pub fn artifact_periods(&self, server_days: u32) -> RetentionPeriods {
        self.periods(server_days, |p| p.artifact_ttl_days)
    }

    fn periods(
        &self,
        server_days: u32,
        days: impl Fn(&scarab_pipeline::RetentionProfile) -> Option<u32>,
    ) -> RetentionPeriods {
        let ms = |p: Option<&scarab_pipeline::RetentionProfile>| {
            days_secs(p.and_then(&days).unwrap_or(server_days)) * 1000
        };
        RetentionPeriods {
            default_ms: ms(scarab_pipeline::default_profile(&self.profiles)),
            by_profile: self
                .profiles
                .iter()
                .map(|p| (p.name.clone(), ms(Some(p))))
                .collect(),
        }
    }

    /// One line for the log at start per profile that deletes logs or
    /// artifacts sooner than the server's own periods do.
    pub fn sooner_than_the_server(&self, log_days: u32, artifact_days: u32) -> Vec<String> {
        let mut lines = Vec::new();
        for p in &self.profiles {
            let sooner: Vec<String> = [
                ("logs", "log_ttl_days", p.log_ttl_days, log_days),
                (
                    "artifacts",
                    "artifact_ttl_days",
                    p.artifact_ttl_days,
                    artifact_days,
                ),
            ]
            .into_iter()
            .filter_map(|(files, field, days, server)| {
                let days = days.filter(|days| *days < server)?;
                Some(format!(
                    "{files} {days}d after the Run ended instead of {server}d ({field})"
                ))
            })
            .collect();
            if sooner.is_empty() {
                continue;
            }
            let default = if p.default {
                ", and all that name no profile or one that is not in the file"
            } else {
                ""
            };
            lines.push(format!(
                "retention profile `{}` deletes sooner than the server's own period: {}. This \
                 applies to all Runs that name it{default}, old ones too.",
                p.name,
                sooner.join(", ")
            ));
        }
        lines
    }

    /// The TTLs one run ages under, from its (possibly absent) profile name.
    fn ttls_of(&self, name: Option<&str>) -> ExpiryTtls {
        let profile = match name {
            Some(n) => match scarab_pipeline::profile_named(&self.profiles, n) {
                Some(p) => Some(p),
                None => {
                    tracing::warn!(
                        profile = %n,
                        "depot expiry: run names a retention profile absent from the \
                         current registry — falling back to the default profile / flat \
                         TTLs (the registry is the operator's; renames apply \
                         retroactively)"
                    );
                    scarab_pipeline::default_profile(&self.profiles)
                }
            },
            None => scarab_pipeline::default_profile(&self.profiles),
        };
        self.ttls_of_profile(profile)
    }

    fn ttls_of_profile(&self, profile: Option<&scarab_pipeline::RetentionProfile>) -> ExpiryTtls {
        match profile {
            Some(p) => ExpiryTtls {
                pack_ttl_secs: p
                    .pack_ttl_days
                    .map(days_secs)
                    .unwrap_or(self.flat.pack_ttl_secs),
                workspace_ttl_secs: p
                    .workspace_ttl_days
                    .map(days_secs)
                    .unwrap_or(self.flat.workspace_ttl_secs),
            },
            None => self.flat,
        }
    }

    /// The pack TTL a run with this profile name ages under, in seconds.
    pub fn pack_ttl_secs(&self, name: Option<&str>) -> i64 {
        self.ttls_of(name).pack_ttl_secs
    }

    /// Every profile's (name, resolved pack TTL) pair — the nomination
    /// query's CASE arms, rebuilt at every pass start so each pass is
    /// self-contained. The registry itself is boot-loaded: an ADR-0065 s2
    /// operator retune lands on the next reboot, and from there applies to
    /// every run, old ones included. The registry is small; the CASE is
    /// bounded by it.
    fn profile_pack_ttls(&self) -> Vec<(&str, i64)> {
        self.profiles
            .iter()
            .map(|p| (p.name.as_str(), self.ttls_of_profile(Some(p)).pack_ttl_secs))
            .collect()
    }

    /// How long each Run keeps the secrets typed for it: its pack TTL, whether
    /// or not packs are deleted here.
    pub fn pack_periods(&self) -> RetentionPeriods {
        let ttls = self.profile_pack_ttls().into_iter();
        RetentionPeriods {
            default_ms: self.pack_ttl_secs(None) * 1000,
            by_profile: ttls.map(|(p, s)| (p.to_string(), s * 1000)).collect(),
        }
    }

    /// The SHORTEST pack TTL any Run can age under: of the default (a Run that
    /// names no profile, or an unknown one) and of every profile. The
    /// nomination query passes over records posted within it; a longer TTL
    /// here would hold back the records of a shorter profile.
    fn min_pack_ttl_secs(&self) -> i64 {
        self.profile_pack_ttls()
            .into_iter()
            .map(|(_, ttl)| ttl)
            .fold(self.pack_ttl_secs(None), i64::min)
    }

    /// The LONGEST workspace TTL any resolution can produce — the pre-epoch
    /// reachability floor must hold while a pre-epoch run is reachable under
    /// ANY profile, so the floor uses the conservative maximum.
    fn max_workspace_ttl_secs(&self) -> i64 {
        self.profiles
            .iter()
            .map(|p| self.ttls_of_profile(Some(p)).workspace_ttl_secs)
            .fold(self.flat.workspace_ttl_secs, i64::max)
    }
}

/// MILLIS cutoff from a SECONDS clock and TTL — the one place the units meet
/// (`runs.updated_at` is millis; `now()` and the TTLs are seconds). Named and
/// tested on its own because a seconds-vs-millis slip here silently makes
/// every run a victim (cutoff ~1970) or none (cutoff ~year 52000).
fn cutoff_ms(now_secs: i64, ttl_secs: i64) -> i64 {
    now_secs.saturating_sub(ttl_secs).saturating_mul(1000)
}

/// Test-only injection point: SQL executed on the victim transaction's own
/// connection right after the `FOR UPDATE`, when the victim's fence key
/// matches — how the tests construct the interleavings this pass must survive
/// (a rerun flipping the run mid-pass; a raised `40P01`) instead of trying to
/// schedule them.
#[cfg(test)]
pub(crate) static TEST_INJECT_IN_VICTIM_TXN: std::sync::Mutex<Option<(String, String)>> =
    std::sync::Mutex::new(None);

/// How often [`DepotExpiry::Report`] counts and logs.
const REPORT_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Start expiry in the mode the operator chose. The database pool is its own
/// small one (a composition-root concern: an expiry pass holds one connection
/// for the advisory lock plus one per victim transaction).
///
/// This is the only place that looks at the mode, so [`DepotExpiry::Report`]
/// and [`DepotExpiry::Off`] never reach a statement that writes.
pub fn spawn_expiry(
    db: PgPool,
    registry: RetentionRegistry,
    mode: DepotExpiry,
    batch: u32,
    interval: std::time::Duration,
) -> Option<tokio::task::JoinHandle<()>> {
    crate::base::metrics::set_depot_expiry_mode(mode.as_str());
    match mode {
        DepotExpiry::On => Some(spawn_passes(db, registry, batch, interval)),
        DepotExpiry::Report => Some(spawn_reports(db, registry)),
        DepotExpiry::Off => None,
    }
}

/// One [`report_pass`] at start and then every [`REPORT_EVERY`], logged. Each
/// server replica logs its own.
fn spawn_reports(db: PgPool, registry: RetentionRegistry) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match report_pass(&db, &registry).await {
                Ok(report) => {
                    crate::base::metrics::set_depot_expiry_report(report.past_ttl, report.ready);
                    tracing::info!("{report}");
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    "depot expiry (report): could not count what is past its retention; \
                     the next count is in an hour"
                ),
            }
            tokio::time::sleep(REPORT_EVERY).await;
        }
    })
}

/// After how many passes in a row that found the pass lock held the loop warns:
/// an hour of them.
const LOCK_BUSY_WARN_EVERY: u32 = 12;

/// One [`expire_committed_fences_once`] pass every `interval`, forever.
fn spawn_passes(
    db: PgPool,
    registry: RetentionRegistry,
    batch: u32,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut busy_in_a_row = 0u32;
        loop {
            let pass = expire_committed_fences_once(&db, &registry, batch).await;
            if matches!(pass, Ok(ExpiryPass::LockBusy)) {
                busy_in_a_row += 1;
                crate::base::metrics::record_depot_expiry_lock_busy();
                if busy_in_a_row.is_multiple_of(LOCK_BUSY_WARN_EVERY) {
                    tracing::warn!(
                        passes = busy_in_a_row,
                        "depot expiry: another database session has held the pass lock at \
                         every one of the last passes, so this server expires nothing. That \
                         is right while another server, the Depot or `depot repair-records` is at \
                         work; if \
                         scarab_depot_expired_fences_total stands still on every server, \
                         look for the holder in pg_locks (locktype advisory)"
                    );
                }
            } else {
                busy_in_a_row = 0;
            }
            match pass {
                Ok(ExpiryPass::LockBusy) | Ok(ExpiryPass::Ran { expired: 0 }) => {}
                Ok(ExpiryPass::Ran { expired }) => tracing::info!(
                    fences = expired,
                    "depot expiry: expired committed fences — pointers deleted, bytes \
                     left for the rowless reclaimer (git-bug 6499fb1)"
                ),
                Err(e) => {
                    crate::base::metrics::record_depot_expiry_pass_skipped();
                    tracing::error!(
                        error = %e,
                        "depot expiry: the pass met an error; what it could not expire \
                         keeps its rows, and the next pass tries again"
                    );
                }
            }
            tokio::time::sleep(interval).await;
        }
    })
}

/// One expiry pass. Serialized across replicas AND against the Depot's own
/// reclaimer by [`PACK_RECLAIM_ADVISORY_LOCK`], taken on one held connection
/// for the whole pass (economy against the reclaimer — every delete is
/// row-guarded — and hygiene against a second expiry replica). Not acquired =
/// another pass is running: debug, not a skip. Returns the number of fences
/// expired: at most `batch` with a record, and as many without.
pub async fn expire_committed_fences_once(
    db: &PgPool,
    registry: &RetentionRegistry,
    batch: u32,
) -> Result<ExpiryPass, sqlx::Error> {
    // The advisory lock lives on ONE dedicated pooled connection — session
    // scoped, so the connection is held for the pass; if the explicit unlock
    // fails the connection is closed rather than returned to the pool still
    // holding the lock (the `pack_reclaim_pass` discipline).
    let mut conn = db.acquire().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(PACK_RECLAIM_ADVISORY_LOCK)
        .fetch_one(&mut *conn)
        .await?;
    if !locked {
        tracing::debug!(
            "depot expiry: another session holds the pass lock (a replica's pass, or \
             the Depot reclaimer) — not a skip, the work is happening elsewhere"
        );
        return Ok(ExpiryPass::LockBusy);
    }

    let result = expire_pass(db, registry, batch).await;

    match sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(PACK_RECLAIM_ADVISORY_LOCK)
        .execute(&mut *conn)
        .await
    {
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(
                error = %e,
                "depot expiry: advisory unlock failed — closing the connection so the \
                 pool never re-serves a session that still holds the pass lock"
            );
            let _ = sqlx::Connection::close(conn.detach()).await;
        }
    }
    result.map(|expired| ExpiryPass::Ran { expired })
}

/// What one call to [`expire_committed_fences_once`] did. `LockBusy` is a
/// DISTINCT outcome, never folded into "ran and found nothing": the two mean
/// different things to an operator (work happening elsewhere vs nothing
/// eligible) and to a test (retry vs a real verdict).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiryPass {
    /// The pass held the lock and ran. `expired` counts the fences whose
    /// victim transactions committed — including a pass a 40P01 aborted
    /// early, which counts what committed before the abort.
    Ran { expired: u32 },
    /// Another session held [`PACK_RECLAIM_ADVISORY_LOCK`]; nothing was
    /// examined and nothing was deleted.
    LockBusy,
}

/// One pass's declined-candidate accumulator, recorded into
/// [`crate::base::metrics::record_depot_expiry_candidates_skipped`] on DROP — so
/// EVERY exit from the pass records it: the normal return, the 40P01 aborts,
/// and the hard-error `?`/`return Err` paths alike. A decline that happened
/// is evidence regardless of how the pass ended.
#[derive(Default)]
struct SkippedCandidates(u32);

impl SkippedCandidates {
    fn bump(&mut self) {
        self.0 += 1;
    }
}

impl Drop for SkippedCandidates {
    fn drop(&mut self) {
        crate::base::metrics::record_depot_expiry_candidates_skipped(self.0);
    }
}

/// What one pass measures records against, read from Postgres at its start.
/// `on` and `report` use the same, so what `report` counts is what `on` would
/// look at.
struct Window {
    now_secs: i64,
    /// When borrow tracking began (module docs), in seconds.
    epoch: i64,
    /// The pre-epoch reachability floor (module docs).
    floor_held: bool,
    /// `(name, cutoff)` per retention profile, in ms.
    profile_cutoffs: Vec<(String, i64)>,
    /// The cutoff of a Run that names no profile, in ms.
    default_cutoff: i64,
    /// No record posted at or after this, in seconds, is past any retention.
    posted_before: i64,
}

impl Window {
    async fn read(db: &PgPool, registry: &RetentionRegistry) -> Result<Self, sqlx::Error> {
        // One clock authority: Postgres `now()`, read beside the epoch (stamped
        // once, from that same clock, when migration 0048 ran).
        let (now_secs, epoch): (i64, i64) = sqlx::query_as(
            "SELECT EXTRACT(EPOCH FROM now())::bigint, epoch FROM depot_borrow_tracking_epoch",
        )
        .fetch_one(db)
        .await?;

        // The pre-epoch reachability floor (module docs): held while ANY
        // pre-epoch run is still reachable — non-terminal, within the workspace
        // TTL, or pinned. Pre-epoch runs are a fixed, shrinking set, so this
        // drains with time and then costs one indexed EXISTS forever.
        let floor_held: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS ( \
                 SELECT 1 FROM runs ru \
                 WHERE ru.created_at < $1 \
                   AND (ru.status NOT IN {TERMINAL_RUN_STATUSES_SQL} \
                        OR ru.updated_at >= $2 \
                        OR ru.snapshots_pinned_at IS NOT NULL))"
        ))
        .bind(epoch.saturating_mul(1000))
        .bind(cutoff_ms(now_secs, registry.max_workspace_ttl_secs()))
        .fetch_one(db)
        .await?;
        let profile_cutoffs = registry
            .profile_pack_ttls()
            .into_iter()
            .map(|(name, ttl)| (name.to_string(), cutoff_ms(now_secs, ttl)))
            .collect();
        // No name and an unknown name both resolve to the default profile /
        // flat TTLs — CASE's ELSE (a NULL scrutinee never matches a WHEN); the
        // unknown-name warn still fires in the victim transaction's re-read.
        let default_cutoff = cutoff_ms(now_secs, registry.pack_ttl_secs(None));
        // Only records posted before the shortest pack TTL are looked at, through
        // the index on `posted_at` (git-bug 06f4c08). Without this bound a pass
        // with nothing to expire reads the JSON of every record: Run rows are
        // kept for good, so the planner cannot start from the old Runs. A record
        // is posted while its Run is open, so the Run's `updated_at` is the later
        // of the two. Where it is not (a drain that lands after a cancel, a Depot
        // clock ahead of Postgres's), the record waits for `posted_at` to pass
        // the bound: later by that gap, never earlier. The Run's own cutoff
        // still decides.
        let posted_before = now_secs.saturating_sub(registry.min_pack_ttl_secs());
        crate::base::metrics::set_depot_expiry_floor_held(floor_held);
        Ok(Self {
            now_secs,
            epoch,
            floor_held,
            profile_cutoffs,
            default_cutoff,
            posted_before,
        })
    }

    fn profiles(&self) -> usize {
        self.profile_cutoffs.len()
    }

    /// The parameters of [`nomination_sql`] and [`report_sql`]. A `batch` of
    /// `None` is no limit.
    ///
    /// Run both without a prepared statement: Postgres then plans each pass
    /// with its real cutoffs, and sees when no record is old enough.
    fn binds(&self, batch: Option<u32>) -> Result<PgArguments, sqlx::Error> {
        let mut args = PgArguments::default();
        let mut bind = || -> Result<(), sqlx::error::BoxDynError> {
            args.add(batch.map(i64::from))?;
            args.add(self.floor_held)?;
            args.add(self.epoch)?;
            args.add(self.default_cutoff)?;
            args.add(self.posted_before)?;
            for (name, cutoff) in &self.profile_cutoffs {
                args.add(name)?;
                args.add(cutoff)?;
            }
            Ok(())
        };
        bind().map_err(sqlx::Error::Encode)?;
        Ok(args)
    }
}

/// What `on` could delete, counted by a [`DepotExpiry::Report`] pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct ExpiryReport {
    /// Step records past their retention, and committed packs from before
    /// borrow tracking that have no record.
    pub past_ttl: i64,
    /// Those that a pass in mode `on` would delete now.
    pub ready: i64,
    pub ready_packs: i64,
    pub ready_bytes: i64,
    /// Those a living record borrows from.
    pub borrowed: i64,
}

impl std::fmt::Display for ExpiryReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            past_ttl,
            ready,
            ready_packs,
            ready_bytes,
            borrowed,
        } = self;
        let held = past_ttl - ready;
        write!(
            f,
            "depot expiry (report): {past_ttl} stored outputs are past their retention; {ready} could \
             go now ({ready_packs} packs, {ready_bytes} bytes); {held} are held, {borrowed} of \
             them by a newer output. Nothing was deleted."
        )?;
        if *ready > 0 {
            f.write_str(" More can go after these: what only they needed.")?;
        }
        Ok(())
    }
}

/// Count what `on` could delete. One `SELECT`: no transaction, no advisory
/// lock and no row lock, so it holds up neither a drain nor another replica's
/// pass.
pub(crate) async fn report_pass(
    db: &PgPool,
    registry: &RetentionRegistry,
) -> Result<ExpiryReport, sqlx::Error> {
    #[derive(sqlx::FromRow)]
    struct Seen {
        #[sqlx(flatten)]
        report: ExpiryReport,
        complete: bool,
    }
    let window = Window::read(db, registry).await?;
    let seen: Seen = sqlx::query_as_with(&report_sql(window.profiles()), window.binds(None)?)
        .persistent(false)
        .fetch_one(db)
        .await?;
    if !seen.complete {
        return Err(incomplete());
    }
    Ok(seen.report)
}

/// A stored output past its retention, held by something or not.
#[derive(Debug, Clone, sqlx::FromRow)]
pub(crate) struct Past {
    pub fence_key: String,
    /// The pre-epoch floor does not hold it.
    pub off_floor: bool,
    pub packs: i64,
    pub bytes: i64,
    /// Rows of `depot_pack_members`, which take most of the database.
    #[sqlx(skip)]
    pub members: i64,
}

/// Fences whose member rows one statement counts.
const COUNTED_AT_ONCE: usize = 50;

/// Those that a [`report_pass`] counts as past their retention, one by one.
pub(crate) async fn past_retention(
    db: &PgPool,
    registry: &RetentionRegistry,
) -> Result<Vec<Past>, sqlx::Error> {
    let window = Window::read(db, registry).await?;
    let sql = format!(
        "{} SELECT past.fence_key, past.off_floor, count(p.pack_key) AS packs, \
                COALESCE(sum(p.bytes), 0)::bigint AS bytes \
         FROM past LEFT JOIN depot_packs p USING (fence_key) GROUP BY 1, 2",
        past_cte_sql(window.profiles())
    );
    let mut outputs: Vec<Past> = sqlx::query_as_with(&sql, window.binds(None)?)
        .persistent(false)
        .fetch_all(db)
        .await?;
    for some in outputs.chunks_mut(COUNTED_AT_ONCE) {
        let fences: Vec<&str> = some.iter().map(|past| past.fence_key.as_str()).collect();
        let counted: Vec<(String, i64)> = sqlx::query_as(
            "SELECT p.fence_key, count(*) FROM depot_packs p \
             JOIN depot_pack_members m USING (pack_key) \
             WHERE p.fence_key = ANY($1) GROUP BY 1",
        )
        .bind(&fences)
        .fetch_all(db)
        .await?;
        let counted: HashMap<String, i64> = counted.into_iter().collect();
        for past in some {
            past.members = counted.get(&past.fence_key).copied().unwrap_or(0);
        }
    }
    Ok(outputs)
}

/// The pass body, under the advisory lock: the floor, then the recorded arm,
/// then (floor permitting) the recordless arm, then the early arm.
async fn expire_pass(
    db: &PgPool,
    registry: &RetentionRegistry,
    batch: u32,
) -> Result<u32, sqlx::Error> {
    let window = Window::read(db, registry).await?;

    let mut tally = Tally::default();
    let nominate = batch.max(EXPIRY_BATCH);

    // --- The recorded arm: success records whose run is terminal, past ITS
    // OWN profile's pack TTL and unpinned. The per-run cutoff is resolved
    // INTO the query (git-bug a543fef): one CASE arm per registry profile,
    // built at pass start. The pre-s2 shape — nominate under the loosest
    // cutoff, `continue` in code — starved the window: >= `batch` old
    // long-TTL runs sat first in posted_at order, every pass re-fetched
    // exactly them, and genuinely-expired victims behind them were never
    // nominated until the blockers aged out. The pre-epoch floor gate is a
    // WHERE clause ($2/$3) for the same reason: a floor-held backlog must
    // not occupy the window either. A post-epoch fence (no pack older than
    // the epoch) expires on its recorded edges alone even while the floor
    // is up. The borrower prefilter (git-bug 5cde838) is the same
    // move for the dominant in-txn decliner: >= `batch` past-TTL fences
    // pinned by live borrowers would otherwise own the window forever, each
    // nominated and declined every pass. It is ADVISORY — lock-free,
    // mirroring the victim transaction's authoritative check (same join
    // keys, same borrower-record liveness, minus the locks) purely to keep
    // the window useful: a borrower appearing between here and the
    // transaction is caught by the in-lock re-check, and one disappearing
    // merely delays that fence to the next pass. Only the in-txn check ever
    // permits a deletion.
    let candidates: Vec<String> = sqlx::query_as_with(
        &nomination_sql(window.profiles()),
        window.binds(Some(nominate))?,
    )
    .persistent(false)
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|(fence,)| fence)
    .collect();
    let recorded = Victim::Recorded {
        now_secs: window.now_secs,
    };
    if !expire_candidates(db, registry, candidates, recorded, batch, &mut tally).await? {
        return tally.outcome();
    }

    // --- The committed-recordless arm (audit A3): pre-epoch debris whose
    // record was residue-swept before this pass existed. Gated on the SAME
    // floor — never a standalone rule — and `HAVING max(created_at) < epoch`
    // so a fence with any post-epoch pack (whose record should exist) never
    // qualifies. The same advisory borrower prefilter as the recorded arm
    // (git-bug 5cde838): this window is `LIMIT batch` too, and a recordless
    // fence can carry live post-epoch borrowers just as a recorded one can.
    if !window.floor_held {
        let recordless: Vec<String> = sqlx::query_scalar(&recordless_sql())
            .bind(window.epoch)
            .bind(i64::from(nominate))
            .fetch_all(db)
            .await?;
        let recordless_arm = Victim::Recordless {
            epoch: window.epoch,
        };
        if !expire_candidates(db, registry, recordless, recordless_arm, batch, &mut tally).await? {
            return tally.outcome();
        }
    }
    expire_early(db, registry, &window, batch, &mut tally).await?;
    tally.outcome()
}

/// The early arm (module docs): at most `most` fences. A Step's output borrows from
/// those of the Steps before it, so each round frees the next ones, and it goes on
/// until a round frees none.
async fn expire_early(
    db: &PgPool,
    registry: &RetentionRegistry,
    window: &Window,
    most: u32,
    tally: &mut Tally,
) -> Result<(), sqlx::Error> {
    let now_secs = window.now_secs;
    let enough = tally.expired + most;
    let mut tried: HashSet<String> = HashSet::new();
    while tally.expired < enough {
        let found: Vec<String> = sqlx::query_scalar(&early_sql())
            .bind(i64::from(most.max(EXPIRY_BATCH)))
            .bind(window.floor_held)
            .bind(window.epoch)
            .bind(cutoff_ms(now_secs, FENCE_RESIDUE_TTL_SECS))
            .persistent(false)
            .fetch_all(db)
            .await?;
        let next: Vec<String> = found
            .into_iter()
            .filter(|fence| tried.insert(fence.clone()))
            .collect();
        let before = tally.expired;
        let (arm, left) = (Victim::Early { now_secs }, enough - before);
        if !expire_candidates(db, registry, next, arm, left, tally).await?
            || tally.expired == before
        {
            break;
        }
    }
    Ok(())
}

/// What a pass has done so far, over both arms.
#[derive(Default)]
struct Tally {
    expired: u32,
    /// Nominated candidates the pass declined without expiring (the victim
    /// transaction's re-read said no: a rerun flip, a vanished record, or a
    /// borrower that arrived after the advisory prefilter). Counted per pass so
    /// a starved window — skips climbing while `expired` stays flat — is
    /// VISIBLE, never silent (git-bug a543fef). The drop-guard records on every
    /// exit path.
    skipped: SkippedCandidates,
    /// The first error of a victim that Postgres refused.
    failed: Option<sqlx::Error>,
    /// How many victims it refused.
    refused: u32,
}

impl Tally {
    /// How many fences went, or the first victim's error.
    fn outcome(self) -> Result<u32, sqlx::Error> {
        match self.failed {
            Some(e) => Err(e),
            None => Ok(self.expired),
        }
    }
}

/// How many victims Postgres may refuse in one pass, over both arms, before the
/// pass ends. So many are not each victim's own fault but one of the database
/// (a full disk, a read-only standby), which every further one would meet too.
const REFUSED_VICTIMS_MAX: u32 = 5;

/// Expire `candidates` one after another, at most `most` of them. `false` = the
/// pass is over: a deadlock, or [`REFUSED_VICTIMS_MAX`].
///
/// A victim whose transaction Postgres refuses is logged and passed over: the
/// next pass nominates it first again, and stopping there would keep every
/// fence behind it for good. Any other error (no connection) ends the pass; the
/// next victim would meet it too.
async fn expire_candidates(
    db: &PgPool,
    registry: &RetentionRegistry,
    candidates: Vec<String>,
    victim: Victim,
    most: u32,
    tally: &mut Tally,
) -> Result<bool, sqlx::Error> {
    let enough = tally.expired + most;
    for fence in candidates {
        if tally.expired == enough {
            break;
        }
        match expire_one_fence(db, &fence, victim, registry).await {
            Ok(true) => tally.expired += 1,
            Ok(false) => tally.skipped.bump(),
            Err(e) if is_deadlock(&e) => {
                crate::base::metrics::record_depot_expiry_pass_skipped();
                tracing::warn!(
                    fence_key = %fence,
                    "depot expiry: deadlock (40P01) in a victim transaction — pass \
                     ABORTED, nothing further deleted; the next cadence retries"
                );
                return Ok(false);
            }
            Err(e) if e.as_database_error().is_some() => {
                tracing::error!(
                    fence_key = %fence,
                    error = %e,
                    "depot expiry: this fence could not be expired and keeps its rows"
                );
                tally.failed.get_or_insert(e);
                tally.refused += 1;
                if tally.refused >= REFUSED_VICTIMS_MAX {
                    tracing::error!(
                        refused = tally.refused,
                        expired = tally.expired,
                        "depot expiry: Postgres refused this many fences in one pass, so \
                         the pass ends here; the next cadence retries"
                    );
                    return Ok(false);
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// No borrow edge on `owner` has a borrower whose drain record still lives:
/// the advisory borrower prefilter of both nomination queries.
///
/// A scalar subquery that stops at the first row, not `NOT EXISTS` (git-bug
/// 06f4c08). Postgres plans `NOT EXISTS` over this join as a join, and then
/// reads all of an owner's borrowers, or all of `depot_fence_borrows`, to find
/// one. It cannot turn a scalar subquery into a join.
fn no_live_borrower_sql(owner: &str) -> String {
    format!(
        "(SELECT TRUE FROM depot_fence_borrows b \
          JOIN depot_drain_records dr ON dr.fence_key = b.borrower_fence \
          WHERE b.owner_fence = {owner} \
          LIMIT 1) IS NULL"
    )
}

/// The recorded arm's nomination query for a registry with `profiles` named
/// profiles. `$1` batch, `$2` floor held, `$3` epoch, `$4` default cutoff,
/// `$5` posted-before, then a (name, cutoff) pair per profile.
pub(crate) fn nomination_sql(profiles: usize) -> String {
    let past = past_ttl_sql(profiles);
    let unborrowed = no_live_borrower_sql("r.fence_key");
    format!(
        "SELECT r.fence_key {past} AND {OFF_FLOOR_SQL} AND {unborrowed} \
         ORDER BY r.posted_at \
         LIMIT $1"
    )
}

/// Those of the recorded `fences` that a pass in mode `on` would delete now.
/// Locks nothing.
pub(crate) async fn ready_among(
    db: &PgPool,
    registry: &RetentionRegistry,
    fences: &[String],
) -> Result<HashSet<String>, sqlx::Error> {
    let window = Window::read(db, registry).await?;
    let mut binds = window.binds(None)?;
    binds.add(fences).map_err(sqlx::Error::Encode)?;
    let sql = format!(
        "SELECT r.fence_key, {IS_COMPLETE_SQL} {} AND {OFF_FLOOR_SQL} AND {} \
         AND r.fence_key = ANY(${}) LIMIT $1",
        past_ttl_sql(window.profiles()),
        no_live_borrower_sql("r.fence_key"),
        6 + 2 * window.profiles(),
    );
    let ready: Vec<(String, bool)> = sqlx::query_as_with(&sql, binds)
        .persistent(false)
        .fetch_all(db)
        .await?;
    if ready.iter().any(|(_, complete)| !complete) {
        return Err(incomplete());
    }
    Ok(ready.into_iter().map(|(fence, _)| fence).collect())
}

/// Whether the recorded fence `r` is free of the pre-epoch floor.
const OFF_FLOOR_SQL: &str = "(NOT $2 OR NOT EXISTS \
     (SELECT 1 FROM depot_packs p WHERE p.fence_key = r.fence_key AND p.created_at < $3))";

/// `FROM … WHERE`: the success records `r` past their Run's own retention, held
/// by something or not.
fn past_ttl_sql(profiles: usize) -> String {
    let cutoff_expr = if profiles == 0 {
        // `CASE x ELSE y END` with zero WHEN arms is not SQL.
        "$4".to_string()
    } else {
        let mut expr = String::from("CASE ru.ir->>'retention_profile' ");
        let mut n = 6;
        for _ in 0..profiles {
            expr.push_str(&format!("WHEN ${n} THEN ${} ", n + 1));
            n += 2;
        }
        expr.push_str("ELSE $4 END");
        expr
    };
    format!(
        "FROM depot_drain_records r \
         JOIN runs ru ON ru.id = r.run \
         WHERE r.record->>'error' IS NULL \
           AND r.posted_at < $5 \
           AND ru.status IN {TERMINAL_RUN_STATUSES_SQL} \
           AND ru.snapshots_pinned_at IS NULL \
           AND ru.updated_at < {cutoff_expr}"
    )
}

/// Whether an admin's unfinished deletion asks for the record `r`. The fence of a file
/// that the Run was given has no Attempt.
///
/// For an hour after the request nothing goes: a Step of another Run can have begun to
/// restore a Cache just before the request made Scarab forget it.
const ASKED_SQL: &str = "EXISTS (SELECT 1 FROM run_file_deletions d \
     JOIN run_file_deletion_kinds k ON k.deletion_id = d.id \
     WHERE d.run_id = r.run AND d.finished_at IS NULL AND k.finished_at IS NULL \
       AND d.requested_at < extract(epoch FROM now()) * 1000 - 3600000 \
       AND k.kind = CASE WHEN r.attempt = '' THEN 'uploaded_files' ELSE 'outputs' END)";

/// Whether the record `r` is a file that the Run `ru` was given and never took, as its
/// creation failed: no row names it, so nobody can read it.
const NEVER_TAKEN_SQL: &str = "(r.attempt = '' AND ru.creating \
     AND NOT EXISTS (SELECT 1 FROM run_file_inputs i WHERE i.run_id = ru.id))";

/// How long before the cutoff of the early arm a failed creation can have begun for
/// that arm to look at it. What it misses, as every server was off for so long, goes
/// with the Run's own period.
const NEVER_TAKEN_WINDOW_MS: i64 = 3 * 24 * 60 * 60 * 1000;

/// The early arm's nomination query: `$1` batch, `$2` floor held, `$3` epoch, `$4`
/// the cutoff for the end of the Run.
pub(crate) fn early_sql() -> String {
    let unborrowed = no_live_borrower_sql("r.fence_key");
    let due = format!(
        "r.record->>'error' IS NULL AND ru.status IN {TERMINAL_RUN_STATUSES_SQL} \
         AND ru.snapshots_pinned_at IS NULL AND ru.updated_at < $4 \
         AND {OFF_FLOOR_SQL} AND {unborrowed}"
    );
    format!(
        "SELECT fence_key FROM ( \
             SELECT r.fence_key, r.posted_at FROM run_file_deletions asked \
             JOIN depot_drain_records r ON r.run = asked.run_id \
             JOIN runs ru ON ru.id = r.run \
             WHERE asked.finished_at IS NULL AND {ASKED_SQL} AND {due} \
             UNION \
             SELECT r.fence_key, r.posted_at FROM runs ru \
             JOIN depot_drain_records r ON r.run = ru.id \
             WHERE ru.created_at BETWEEN $4 - {NEVER_TAKEN_WINDOW_MS} AND $4 \
               AND {NEVER_TAKEN_SQL} AND {due}) early \
         ORDER BY posted_at LIMIT $1"
    )
}

/// The recordless arm's nomination query: `$1` epoch, `$2` batch.
pub(crate) fn recordless_sql() -> String {
    let unborrowed = no_live_borrower_sql("p.fence_key");
    format!(
        "SELECT p.fence_key {RECORDLESS_SQL} AND {unborrowed} \
         GROUP BY p.fence_key \
         HAVING max(p.created_at) < $1 \
         ORDER BY max(p.created_at) \
         LIMIT $2"
    )
}

/// `FROM … WHERE`: the committed packs `p` of fences without a drain record.
/// Not of a fence that has staged packs as well: the victim transaction refuses
/// it until the Depot's reclaimer has taken those.
const RECORDLESS_SQL: &str = "FROM depot_packs p \
     WHERE p.committed \
       AND NOT EXISTS (SELECT 1 FROM depot_drain_records r WHERE r.fence_key = p.fence_key) \
       AND NOT EXISTS (SELECT 1 FROM depot_packs s \
                       WHERE s.fence_key = p.fence_key AND NOT s.committed)";

/// What a [`report_pass`] asks: the candidates of both nomination queries,
/// held ones included, and what holds them. The parameters are those of
/// [`nomination_sql`]; `$1` is NULL, no limit.
fn report_sql(profiles: usize) -> String {
    let past = past_cte_sql(profiles);
    format!(
        "{past}, \
         ready AS (SELECT p.bytes FROM past JOIN depot_packs p USING (fence_key) \
                   WHERE off_floor AND unborrowed) \
         SELECT count(*) AS past_ttl, \
                count(*) FILTER (WHERE off_floor AND unborrowed) AS ready, \
                (SELECT count(*) FROM ready) AS ready_packs, \
                (SELECT COALESCE(sum(bytes), 0)::bigint FROM ready) AS ready_bytes, \
                count(*) FILTER (WHERE NOT unborrowed) AS borrowed, \
                {IS_COMPLETE_SQL} AS complete \
         FROM past"
    )
}

/// `WITH past AS …`: every candidate, held or not.
fn past_cte_sql(profiles: usize) -> String {
    let past = past_ttl_sql(profiles);
    let unborrowed = no_live_borrower_sql("r.fence_key");
    let unborrowed_packs = no_live_borrower_sql("p.fence_key");
    format!(
        "WITH past AS MATERIALIZED ( \
             (SELECT r.fence_key, {OFF_FLOOR_SQL} AS off_floor, {unborrowed} AS unborrowed \
              {past} LIMIT $1) \
             UNION ALL \
             SELECT p.fence_key, NOT $2, {unborrowed_packs} {RECORDLESS_SQL} \
             GROUP BY p.fence_key HAVING max(p.created_at) < $3)"
    )
}

/// Which arm nominated a victim — and therefore which predicate the victim
/// transaction re-reads before deleting.
#[derive(Clone, Copy)]
enum Victim {
    /// A live success record whose run answered the candidate query. Carries
    /// the pass clock; the cutoff is re-resolved per run INSIDE the victim
    /// transaction (the profile name is re-read with the row).
    Recorded { now_secs: i64 },
    /// Committed packs with no record, all older than the epoch.
    Recordless { epoch: i64 },
    /// A live success record that an admin asked to delete before its period is
    /// over, or that nothing names.
    Early { now_secs: i64 },
}

/// What the victim transaction re-reads of a recorded fence and its Run.
#[derive(sqlx::FromRow)]
struct RecordedVictim {
    status: String,
    updated_at: i64,
    snapshots_pinned_at: Option<i64>,
    profile: Option<String>,
    run: String,
    step: String,
    attempt: String,
    early: bool,
}

/// Forget the snapshot that Attempt `$3` of Step `$2` of Run `$1` made: on the
/// Step, when it shows that Attempt's root, and then on the Attempt.
///
/// The Step is matched by the root and not by `evidence_attempt`, which a later
/// Attempt's results move while the root stays. It keeps a root that another
/// Attempt has on record too: that one's packs are still there, and its own
/// expiry clears it.
///
/// Only a row that keeps an identity: it then reads as "made a workspace that
/// is gone". A row with neither (written before identities) reads as "made no
/// workspace", and a Step that needs it would start on an empty directory.
const FORGET_SNAPSHOT_SQL: [&str; 2] = [
    "UPDATE step_runs s SET output_snapshot = NULL \
     WHERE s.run_id = $1 AND s.step_id = $2 AND s.output_identity IS NOT NULL \
       AND s.output_snapshot = (SELECT a.output_snapshot FROM attempts a \
            WHERE a.run_id = $1 AND a.step_id = $2 AND a.attempt_id = $3) \
       AND NOT EXISTS (SELECT 1 FROM attempts o \
            WHERE o.run_id = $1 AND o.step_id = $2 AND o.attempt_id <> $3 \
              AND o.output_snapshot = s.output_snapshot)",
    "UPDATE attempts SET output_snapshot = NULL \
     WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 \
       AND output_identity IS NOT NULL",
];

/// Whether a living record borrows from `fence_key`. An error, which ends the
/// pass, when this statement does not see `depot_fence_borrows` whole: an empty
/// table would say that nothing is borrowed. The pass lock alone does not
/// exclude that, because it is held by another session than the victims'.
pub(crate) async fn is_borrowed(
    db: &mut sqlx::PgConnection,
    fence_key: &str,
) -> Result<bool, sqlx::Error> {
    let (borrowed, complete): (bool, bool) = sqlx::query_as(&format!(
        "SELECT EXISTS ( \
             SELECT 1 FROM depot_fence_borrows b \
             JOIN depot_drain_records dr ON dr.fence_key = b.borrower_fence \
             WHERE b.owner_fence = $1), \
         {IS_COMPLETE_SQL}"
    ))
    .bind(fence_key)
    .fetch_one(db)
    .await?;
    if complete {
        Ok(borrowed)
    } else {
        Err(incomplete())
    }
}

/// [`expire_one_fence`] of a recorded fence, as a pass does it whose session
/// with the pass lock is gone.
#[cfg(test)]
pub(crate) async fn expire_without_the_pass_lock(
    db: &PgPool,
    fence_key: &str,
    registry: &RetentionRegistry,
) -> Result<bool, sqlx::Error> {
    let window = Window::read(db, registry).await?;
    let now_secs = window.now_secs;
    expire_one_fence(db, fence_key, Victim::Recorded { now_secs }, registry).await
}

/// One victim fence, one transaction (audit A7): `FOR UPDATE` the fence's
/// packs FIRST, re-read the full candidate predicate (audit A2 — a rerun may
/// have flipped the run non-terminal since nomination), the borrower check,
/// then mark the Attempt's snapshot gone and delete the four row families.
/// Answers whether the fence was expired; any verdict short of that rolls back
/// and leaves every row in place.
async fn expire_one_fence(
    db: &PgPool,
    fence_key: &str,
    victim: Victim,
    registry: &RetentionRegistry,
) -> Result<bool, sqlx::Error> {
    let mut tx = db.begin().await?;

    // 1 — LOCK the victim's pack rows before reading anything else. The drain
    // path's `claim_closure` holds `FOR SHARE OF p` on them when it chose this
    // fence as an owner, so record-first blocks this statement until the
    // record AND its borrow edges are committed (the borrower check below then
    // sees the edge), and expiry-first blocks the claim until our deletion
    // commits (it then takes another holder, or the drain is answered 422).
    let locked: Vec<(String, bool, i64)> = sqlx::query_as(
        "SELECT pack_key, committed, created_at FROM depot_packs \
         WHERE fence_key = $1 FOR UPDATE",
    )
    .bind(fence_key)
    .fetch_all(&mut *tx)
    .await?;

    #[cfg(test)]
    {
        let inject = TEST_INJECT_IN_VICTIM_TXN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some((fence, sql)) = inject {
            if fence == fence_key {
                sqlx::query(&sql).execute(&mut *tx).await?;
            }
        }
    }

    // 2 — re-read the FULL candidate predicate inside the transaction.
    // Evaluated in code (fetch, then test) rather than as one EXISTS so the
    // S2 per-profile cutoff can be resolved per run without reshaping this.
    //
    // The Run row stays share-locked, so a pin or a Rerun that comes now waits
    // for this deletion, and finds the snapshot marked gone. `SKIP LOCKED`: a
    // Run that a pin or a Rerun is writing has no row here and is left for a
    // later pass. So this transaction never waits for a Run while it holds pack
    // rows that a drain waits for. The engine's writers lock the Run before its
    // Steps, and so does this.

    // A fence without a record names no Step: its key is a hash.
    let mut recorded_step: Option<(String, String, String)> = None;
    let still_a_victim = match victim {
        Victim::Recorded { now_secs } | Victim::Early { now_secs } => {
            let run_row: Option<RecordedVictim> = sqlx::query_as(&format!(
                "SELECT ru.status, ru.updated_at, ru.snapshots_pinned_at, \
                        ru.ir->>'retention_profile' AS profile, r.run, r.step, r.attempt, \
                        {ASKED_SQL} OR {NEVER_TAKEN_SQL} AS early \
                 FROM depot_drain_records r \
                 JOIN runs ru ON ru.id = r.run \
                 WHERE r.fence_key = $1 AND r.record->>'error' IS NULL \
                 FOR SHARE OF ru SKIP LOCKED"
            ))
            .bind(fence_key)
            .fetch_optional(&mut *tx)
            .await?;
            match run_row {
                Some(row) => {
                    let (due, ttl) = match victim {
                        Victim::Early { .. } => (row.early, FENCE_RESIDUE_TTL_SECS),
                        _ => (true, registry.pack_ttl_secs(row.profile.as_deref())),
                    };
                    recorded_step = Some((row.run, row.step, row.attempt));
                    due && is_terminal_status(&row.status)
                        && row.updated_at < cutoff_ms(now_secs, ttl)
                        && row.snapshots_pinned_at.is_none()
                }
                // Record or run gone since nomination, or the Run is being
                // written — not ours to judge.
                None => false,
            }
        }
        Victim::Recordless { epoch } => {
            let has_record: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM depot_drain_records WHERE fence_key = $1)",
            )
            .bind(fence_key)
            .fetch_one(&mut *tx)
            .await?;
            // A record appeared (a re-driven drain): the fence is a recorded
            // fence now, re-nominated through the recorded arm or not at all.
            !has_record
                && !locked.is_empty()
                && locked
                    .iter()
                    .all(|(_, committed, created_at)| *committed && *created_at < epoch)
        }
    };
    if !still_a_victim {
        tx.rollback().await?;
        return Ok(false);
    }

    // 3 — the borrower check, under the locks: no borrow edge on F may have a
    // borrower whose drain record still lives. F's own outbound edges do not
    // pin F — they die with F below, transitively freeing F's owners on a
    // later pass.
    if is_borrowed(&mut tx, fence_key).await? {
        tx.rollback().await?;
        return Ok(false);
    }

    // 4 — the Attempt's snapshot is gone with its packs (git-bug 12831fc).
    // Without this a Rerun trusts a root tree that a warm tier still has, the
    // Step cannot fetch the files, and every further Rerun fails the same way;
    // with it the Rerun runs the producer again.
    if let Some((run, step, attempt)) = &recorded_step {
        for sql in FORGET_SNAPSHOT_SQL {
            sqlx::query(sql)
                .bind(run)
                .bind(step)
                .bind(attempt)
                .execute(&mut *tx)
                .await?;
        }
    }

    // 5 — POINTERS ONLY, members first, packs keyed by the exact locked set.
    let pack_keys: Vec<String> = locked.into_iter().map(|(k, _, _)| k).collect();
    sqlx::query("DELETE FROM depot_pack_members WHERE pack_key = ANY($1)")
        .bind(&pack_keys)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM depot_packs WHERE fence_key = $1")
        .bind(fence_key)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM depot_drain_records WHERE fence_key = $1")
        .bind(fence_key)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM depot_fence_borrows WHERE borrower_fence = $1")
        .bind(fence_key)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    crate::base::metrics::record_depot_fence_expired();
    tracing::info!(
        fence_key = %fence_key,
        packs = pack_keys.len(),
        "depot expiry: expired a committed fence — rows gone, bytes rowless for \
         the orphan reclaimer (git-bug 6499fb1)"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_pipeline::RetentionProfile;

    fn profile(
        name: &str,
        default: bool,
        pack_ttl_days: Option<u32>,
        workspace_ttl_days: Option<u32>,
    ) -> scarab_pipeline::RetentionProfile {
        scarab_pipeline::RetentionProfile {
            name: name.into(),
            default,
            pack_ttl_days,
            log_ttl_days: None,
            artifact_ttl_days: None,
            workspace_ttl_days,
        }
    }

    fn flat() -> ExpiryTtls {
        ExpiryTtls {
            pack_ttl_secs: days_secs(14),
            workspace_ttl_secs: days_secs(7),
        }
    }

    /// The shared registry validation, exercised through this consumer:
    /// duplicate names, two defaults and empty names each refuse the
    /// registry (= refuse the boot; the file is the operator's to fix).
    #[test]
    fn an_invalid_registry_refuses_the_boot() {
        for (profiles, why) in [
            (
                vec![
                    profile("a", true, None, None),
                    profile("a", false, None, None),
                ],
                "duplicate name",
            ),
            (
                vec![
                    profile("a", true, None, None),
                    profile("b", true, None, None),
                ],
                "two defaults",
            ),
            (vec![profile("", false, None, None)], "empty name"),
        ] {
            assert!(
                RetentionRegistry::new(profiles, flat()).is_err(),
                "{why} must be refused"
            );
        }
        // And the per-profile floor: a pack TTL below the resolved workspace
        // TTL would unback durable materialization while roots are reachable.
        let err = RetentionRegistry::new(vec![profile("thin", false, Some(2), Some(9))], flat())
            .expect_err("pack < workspace must refuse");
        assert!(err.contains("thin"), "the refusal names the profile: {err}");
    }

    /// Resolution: named profile wins; an UNKNOWN name falls to the default
    /// profile (warn — the registry is current truth, renames apply
    /// retroactively); no name falls to the default profile; absent fields
    /// and an empty registry fall to the flat env TTLs.
    #[test]
    fn resolution_falls_back_unknown_and_absent_to_default_then_flat() {
        let reg = RetentionRegistry::new(
            vec![
                profile("short", false, Some(9), None),
                profile("keep", true, Some(90), Some(30)),
            ],
            flat(),
        )
        .expect("valid registry");
        assert_eq!(reg.pack_ttl_secs(Some("short")), days_secs(9));
        assert_eq!(reg.pack_ttl_secs(Some("keep")), days_secs(90));
        assert_eq!(
            reg.pack_ttl_secs(Some("nope")),
            days_secs(90),
            "unknown → default"
        );
        assert_eq!(reg.pack_ttl_secs(None), days_secs(90), "unnamed → default");
        // `short` leaves workspace unset → flat 7d backs its floor check.
        assert_eq!(reg.ttls_of(Some("short")).workspace_ttl_secs, days_secs(7));
        // The nomination CASE arms: every profile with its resolved pack TTL
        // (`short` leaves it to itself, `keep` to itself) — and the floor's
        // bound stays the most conservative workspace TTL.
        assert_eq!(
            reg.profile_pack_ttls(),
            vec![("short", days_secs(9)), ("keep", days_secs(90))]
        );
        assert_eq!(reg.max_workspace_ttl_secs(), days_secs(30));

        let bare = RetentionRegistry::flat(flat());
        assert_eq!(bare.pack_ttl_secs(Some("anything")), days_secs(14));
        assert_eq!(bare.pack_ttl_secs(None), days_secs(14));
    }

    fn with_days(name: &str, logs: Option<u32>, artifacts: Option<u32>) -> RetentionProfile {
        RetentionProfile {
            log_ttl_days: logs,
            artifact_ttl_days: artifacts,
            ..profile(name, false, None, None)
        }
    }

    /// Logs and artifacts have the period of their own field. Without it, the
    /// server's applies, also for the default profile.
    /// Kills: the two fields exchanged; the default profile's days for a profile that
    /// does not say.
    #[test]
    fn logs_and_artifacts_go_by_their_own_field() {
        let default = RetentionProfile {
            default: true,
            ..with_days("keep", Some(60), None)
        };
        let audit = with_days("audit", None, Some(200));
        let reg = RetentionRegistry::new(vec![default, audit], flat()).unwrap();
        let days = |n: i64| n * 24 * 60 * 60 * 1000;
        let (logs, artifacts) = (reg.log_periods(30), reg.artifact_periods(90));
        for (name, log_days, artifact_days) in [
            (Some("keep"), 60, 90),
            (Some("audit"), 30, 200),
            (Some("gone"), 60, 90),
            (None, 60, 90),
        ] {
            assert_eq!(logs.of(name), days(log_days), "{name:?}");
            assert_eq!(artifacts.of(name), days(artifact_days), "{name:?}");
        }
    }

    /// A value that the server cannot use names the profile and the field.
    /// Kills: 0 days taken, which deletes a log while its last lines are stored.
    #[test]
    fn a_period_of_zero_days_or_less_is_refused() {
        for (bad, field) in [
            (with_days("ci", Some(0), None), "log_ttl_days"),
            (with_days("ci", None, Some(0)), "artifact_ttl_days"),
        ] {
            let err = RetentionRegistry::new(vec![bad], flat()).unwrap_err();
            assert!(err.contains("`ci`") && err.contains(field), "{err}");
        }
        let text = "profiles:\n  - name: ci\n    log_ttl_days: -1\n";
        let err = scarab_yaml::from_str::<RetentionConfigFile>(text).unwrap_err();
        assert!(
            err.to_string().contains("profiles[0].log_ttl_days"),
            "{err}"
        );
    }

    /// The log at start names each profile that deletes sooner than the server,
    /// and only those.
    /// Kills: a line for a longer or an equal period; one that does not say that
    /// the default profile applies to Runs that name none.
    #[test]
    fn a_profile_that_deletes_sooner_is_in_the_log_at_start() {
        let ci = RetentionProfile {
            default: true,
            ..with_days("ci", Some(7), Some(14))
        };
        let same = with_days("same", Some(30), Some(365));
        let short = with_days("short", None, Some(1));
        let reg = RetentionRegistry::new(vec![ci, same, short], flat()).unwrap();
        assert_eq!(
            reg.sooner_than_the_server(30, 90),
            [
                "retention profile `ci` deletes sooner than the server's own period: logs 7d after \
                 the Run ended instead of 30d (log_ttl_days), artifacts 14d after the Run ended \
                 instead of 90d (artifact_ttl_days). This applies to all Runs that name it, and \
                 all that name no profile or one that is not in the file, old ones too.",
                "retention profile `short` deletes sooner than the server's own period: artifacts \
                 1d after the Run ended instead of 90d (artifact_ttl_days). This applies to all \
                 Runs that name it, old ones too.",
            ]
        );
    }

    /// [`TERMINAL_RUN_STATUSES_SQL`] and [`is_terminal_status`] against the
    /// domain's own `RunStatus::is_terminal`, exhaustively — a new run state
    /// added to the enum fails the match below at compile time, and a
    /// spelling drift fails the assertions.
    #[test]
    fn terminal_set_matches_the_domain() {
        use scarab_engine::RunStatus;
        // The `run_status_str` spellings (scarab-db-postgres) — the strings
        // the `runs.status` column actually holds.
        let all = [
            (RunStatus::Pending, "pending"),
            (RunStatus::Running, "running"),
            (RunStatus::Suspended, "suspended"),
            (RunStatus::Succeeded, "succeeded"),
            (RunStatus::Failed, "failed"),
            (RunStatus::Cancelled, "cancelled"),
            (RunStatus::DeadLettered, "dead_lettered"),
        ];
        for (status, spelling) in all {
            // Exhaustiveness: adding a RunStatus variant breaks this match.
            match status {
                RunStatus::Pending
                | RunStatus::Running
                | RunStatus::Suspended
                | RunStatus::Succeeded
                | RunStatus::Failed
                | RunStatus::Cancelled
                | RunStatus::DeadLettered => {}
            }
            assert_eq!(
                is_terminal_status(spelling),
                status.is_terminal(),
                "{spelling} disagrees with RunStatus::is_terminal"
            );
            assert_eq!(
                TERMINAL_RUN_STATUSES_SQL.contains(&format!("'{spelling}'")),
                status.is_terminal(),
                "the SQL IN-list disagrees with RunStatus::is_terminal on {spelling}"
            );
        }
    }

    /// The units guard (audit f4): `runs.updated_at` is MILLIS while the
    /// clock and TTLs are SECONDS — [`cutoff_ms`] is the one conversion, and
    /// a seconds-for-millis slip makes the cutoff land in 1970 (everything a
    /// victim) or year ~52000 (nothing ever expires).
    #[test]
    fn the_cutoff_converts_a_seconds_clock_and_ttl_into_millis() {
        let now_secs = 1_700_000_000; // one clock: Postgres now(), seconds
        let ttl_secs = 14 * 24 * 60 * 60;
        let cutoff = cutoff_ms(now_secs, ttl_secs);
        assert_eq!(cutoff, (now_secs - ttl_secs) * 1000);
        // A run that went terminal one hour before the TTL boundary (stored
        // in millis, like every `runs` timestamp) is past the cutoff; one an
        // hour after is not.
        let older_ms = (now_secs - ttl_secs - 3600) * 1000;
        let newer_ms = (now_secs - ttl_secs + 3600) * 1000;
        assert!(older_ms < cutoff, "past-TTL run must be a candidate");
        assert!(newer_ms >= cutoff, "within-TTL run must not be");
        // The failure modes the conversion exists to prevent: comparing the
        // millis column against a bare seconds cutoff would classify EVERY
        // terminal run as past-TTL.
        assert!(
            older_ms > now_secs - ttl_secs,
            "a millis timestamp dwarfs a seconds cutoff — the slip this guards"
        );
    }
}
