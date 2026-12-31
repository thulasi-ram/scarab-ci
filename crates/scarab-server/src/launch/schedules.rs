//! `on: cron:` fires (git-bug 5d5fc8a).
//!
//! The schedule index ([`ScheduleStore`]) decides only **when** to check.
//! What fires is read from the forge at fire time, every time:
//!
//! 1. the repo's default branch, as the forge reports it now (never a stored
//!    value), so a renamed or switched default branch is followed;
//! 2. that branch's head;
//! 3. when the head moved since the index was written, every Pipeline file at
//!    the new head, which rewrites the project's index (refresh on fire).
//!
//! A slot fires only if the Pipeline at the live head still declares that
//! schedule. A removed or edited schedule, or a deleted or renamed file, is
//! dropped from the index and starts nothing. So a lost webhook can cost a
//! missing Run (a new schedule nobody pushed to the default branch since),
//! never a Run of old config or on an old branch.
//!
//! Rate limits: the check starts up to [`CHECK_EARLY_MS`] before the slot so
//! the top of the hour is spread out; checks and fires for one owner (one
//! forge installation) run at most [`PER_OWNER_CHECKS`] at a time; the forge
//! GETs are conditional (the adapters keep `ETag`s); and an owner the forge
//! rate-limited is left alone until the forge's reset. A slot whose check did
//! not succeed by [`MISS_AFTER_MS`] after it is skipped and recorded as a
//! refused Run, so it is visible where the Run would have been.
//!
//! One leader runs the loop (the [`CRON_LEASE`] lease), and each slot is
//! claimed in the store before its Run is made, so two replicas, or two
//! schedules of one Pipeline naming the same minute, make one Run.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use scarab_engine::{Clock, ScheduleEntry, ScheduleFire, ScheduleStore, Timestamp};
use scarab_forge::{Event, ForgeError, ForgePort, RepoRef};
use scarab_pipeline::cron::Schedule;

use crate::base::forge::shown_words;
use crate::launch::admission::{
    admit_and_create_run, installed_libraries, prefetch_libs_and_compile, record_compile_failure,
    record_refusal, CompileErrorDto,
};
use crate::launch::given_inputs::GivenInputs;
use crate::launch::governance::Admission;
use crate::launch::origin::{is_pipeline_file, TriggerError, CONFIG_DIR};
use crate::launch::ports::LaunchPorts;
use crate::launch::repo_identity::{
    compare_repo_identity, recreated_refusal, IdentityPorts, RepoIdentity,
};

/// The lease that makes one replica the cron leader.
pub const CRON_LEASE: &str = "cron-scheduler";
const LEASE_TTL_MS: i64 = 30_000;
/// How often the leader looks for due slots.
pub const TICK_MS: u64 = 5_000;
/// How long before its slot a schedule's check may run.
pub const CHECK_EARLY_MS: i64 = 60_000;
/// How long after its slot a failed check may be retried before the slot is
/// skipped as missed.
pub const MISS_AFTER_MS: i64 = 60_000;
/// The wait before a project whose check failed is checked again.
pub const RETRY_AFTER_ERROR_MS: i64 = 10_000;
/// Checks and fires in flight at once for one owner.
pub const PER_OWNER_CHECKS: usize = 4;
/// The wait after a rate limit that named no reset time.
const DEFAULT_BACKOFF_MS: i64 = 60_000;
/// How old a check may be when a slot fires from it. A check runs at most
/// [`CHECK_EARLY_MS`] before the slot, and ticks are [`TICK_MS`] apart; a
/// check older than this (the leader stalled, or the database was down) is
/// made again, never reused.
const REUSE_MAX_AGE_MS: i64 = CHECK_EARLY_MS + 2 * TICK_MS as i64;
/// Due rows read per page; a tick reads every page.
pub const DUE_BATCH: u32 = 500;
/// How long fired slots are kept: the schedules list shows the last one.
const FIRES_KEPT_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// How often old fired slots are pruned.
const PRUNE_EVERY_MS: i64 = 60 * 60 * 1000;

/// The schedule rows `files` (each a `.scarab/` path and its YAML, read at
/// `sha`) declare, each with its next slot after `now`.
pub fn entries_from_files(
    repo: &RepoRef,
    sha: &str,
    files: &[(String, String)],
    now: Timestamp,
) -> Vec<ScheduleEntry> {
    let mut out = Vec::new();
    for (path, yaml) in files {
        for expr in scarab_pipeline::cron_schedules_of(yaml) {
            let Some(next) = Schedule::parse(&expr)
                .ok()
                .and_then(|s| s.next_after(now.0))
            else {
                continue;
            };
            out.push(ScheduleEntry {
                org: repo.owner.clone(),
                project: repo.name.clone(),
                pipeline: path.clone(),
                schedule: expr,
                next_fire_at: Timestamp(next),
                source_sha: sha.to_string(),
            });
        }
    }
    out
}

/// Every Pipeline file under `.scarab/` at `sha`, with its YAML. A failed
/// listing or read is an error, never a shorter list: a shorter list would
/// drop schedules from the project's index. Only a file the forge says is
/// not there ([`NotFound`](ForgeError::NotFound)), or that is not UTF-8, is
/// left out.
pub async fn read_pipeline_files(
    forge: &dyn ForgePort,
    repo: &RepoRef,
    sha: &str,
) -> Result<Vec<(String, String)>, ForgeError> {
    let mut paths: Vec<String> = forge
        .list_dir_at_ref(repo, sha, CONFIG_DIR)
        .await?
        .into_iter()
        .filter(|p| is_pipeline_file(p))
        .collect();
    paths.sort();
    let mut files = Vec::new();
    for path in paths {
        match forge.read_file_at_ref(repo, sha, &path).await {
            Ok(bytes) => {
                if let Ok(yaml) = String::from_utf8(bytes) {
                    files.push((path, yaml));
                }
            }
            Err(ForgeError::NotFound(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(files)
}

/// Rewrite the project's index from every Pipeline file at `sha`, the head
/// of its default branch. A failed read writes nothing
/// ([`read_pipeline_files`]).
async fn index_head(
    forge: &dyn ForgePort,
    store: &dyn ScheduleStore,
    repo: &RepoRef,
    sha: &str,
    now: Timestamp,
) -> Result<usize, ForgeError> {
    let files = read_pipeline_files(forge, repo, sha).await?;
    let entries = entries_from_files(repo, sha, &files, now);
    store
        .replace_project_schedules(&repo.owner, &repo.name, sha, &entries)
        .await
        .map_err(|e| ForgeError::Api(format!("database: {e}")))?;
    Ok(entries.len())
}

/// How many times enabling a repository reads its Pipeline files when its
/// default branch moves while they are read.
const ENABLE_HEAD_READS: usize = 3;

/// Index the schedules of a repository just enabled (flow audit 0.18.0
/// M3), or bound at a start from `scarab.connections`, from its default
/// branch's head read now, as a push there would. Without it a Pipeline's
/// `on: cron` starts nothing until the next push to the default branch,
/// and a repository disabled and enabled again loses its schedules the
/// same way. A repository the forge answers another id for than the one
/// its binding records is not read. A repository with no commit indexes
/// none. The count of schedules indexed, or why they could not be read,
/// for a person; logged either way, and the binding stands either way.
pub(crate) async fn index_enabled_repo(
    ports: IdentityPorts<'_>,
    forge: &dyn ForgePort,
    store: &dyn ScheduleStore,
    repo: &RepoRef,
) -> Result<usize, String> {
    let result = index_bound_head(ports, forge, store, repo).await;
    match &result {
        Ok(count) => tracing::info!(
            org = %repo.owner,
            project = %repo.name,
            schedules = count,
            "cron: indexed the schedules of an enabled repository"
        ),
        Err(e) => tracing::warn!(
            org = %repo.owner,
            project = %repo.name,
            "cron: the schedules of an enabled repository could not be read; the next push \
             to its default branch indexes them: {e}"
        ),
    }
    result
}

async fn index_bound_head(
    ports: IdentityPorts<'_>,
    forge: &dyn ForgePort,
    store: &dyn ScheduleStore,
    repo: &RepoRef,
) -> Result<usize, String> {
    let bound = ports
        .connections
        .resolve(repo)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "the repository is no longer enabled".to_string())?;
    match compare_repo_identity(ports, forge, &bound, repo).await {
        RepoIdentity::Same | RepoIdentity::NotCompared => {}
        RepoIdentity::Recreated {
            recorded,
            now,
            diagnosis,
        } => {
            return Err(recreated_refusal(
                repo,
                recorded,
                now,
                diagnosis.as_deref(),
                "its schedules were not read",
            ))
        }
        RepoIdentity::Gone => {
            return Err("the forge has no repository of that name for the connection".into())
        }
        RepoIdentity::Unread(e) => return Err(e.to_string()),
    }
    let now = ports.clock.now().await;
    let branch = forge
        .default_branch(repo)
        .await
        .map_err(|e| e.to_string())?;
    let mut head = default_head(forge, repo, &branch).await?;
    for _ in 0..ENABLE_HEAD_READS {
        let files = match &head {
            Some(sha) => read_pipeline_files(forge, repo, sha)
                .await
                .map_err(|e| e.to_string())?,
            None => Vec::new(),
        };
        // A push to the branch while the files were read is newer, and
        // may be indexed already: the index is written only while the
        // branch still points where the files were read, as a push's is
        // ([`index_push`]). Otherwise the files are read at the new head.
        let now_head = default_head(forge, repo, &branch).await?;
        if now_head != head {
            head = now_head;
            continue;
        }
        let sha = head.as_deref().unwrap_or("");
        let entries = entries_from_files(repo, sha, &files, now);
        store
            .replace_project_schedules(&repo.owner, &repo.name, sha, &entries)
            .await
            .map_err(|e| format!("database: {e}"))?;
        return Ok(entries.len());
    }
    Err("the default branch moved each time its Pipeline files were read".into())
}

/// The commit `branch` points at, `None` when it has none.
async fn default_head(
    forge: &dyn ForgePort,
    repo: &RepoRef,
    branch: &str,
) -> Result<Option<String>, String> {
    let head = match forge.latest_commit(repo, branch).await {
        Ok(head) => head,
        Err(ForgeError::NotFound(_)) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if !scarab_forge::is_commit_sha(&head.sha) {
        return Err(
            "the forge resolved the default branch to a value that is not a commit SHA".into(),
        );
    }
    Ok(Some(head.sha))
}

/// Index, one at a time, the schedules of `repos`: the repositories a
/// start bound from `scarab.connections` (review, flow audit 0.18.0).
/// They are bound at every start and never through the enable API, so
/// without this their `on: cron` starts nothing until a push to their
/// default branch. Each failure is logged and the next repository is
/// read; nothing here stops the start. How many were indexed.
pub async fn index_declared_repos(st: &LaunchPorts, repos: &[RepoRef]) -> usize {
    let (Some(forge), Some(store), Some(connections)) = (
        st.forge.as_deref(),
        st.schedules.as_deref(),
        st.connections.as_deref(),
    ) else {
        return 0;
    };
    let ports = IdentityPorts {
        connections,
        diagnoses: st.diagnoses.as_deref(),
        clock: st.clock.as_ref(),
    };
    let mut indexed = 0;
    for repo in repos {
        if index_enabled_repo(ports, forge, store, repo).await.is_ok() {
            indexed += 1;
        }
    }
    indexed
}

/// [`index_declared_repos`] in a task of its own, so the start does not
/// wait on the forge.
pub fn spawn_declared_repo_index(st: LaunchPorts, repos: Vec<RepoRef>) -> JoinHandle<()> {
    tokio::spawn(async move {
        index_declared_repos(&st, &repos).await;
    })
}

/// Rewrite the project's index from a push, when the push is the head of the
/// live default branch. `files` are the push's Pipeline files, already read
/// at its commit. A push to another branch, or one a newer push has already
/// passed, writes nothing. Best effort: a failure is logged, and the next
/// push or fire corrects the index.
pub async fn index_push(
    forge: &dyn ForgePort,
    store: &dyn ScheduleStore,
    clock: &dyn Clock,
    event: &Event,
    files: &[(String, String)],
) {
    let Event::Push {
        repo, r#ref, after, ..
    } = event
    else {
        return;
    };
    let Some(branch) = r#ref.strip_prefix("refs/heads/") else {
        return;
    };
    let declares = files
        .iter()
        .any(|(_, yaml)| !scarab_pipeline::cron_schedules_of(yaml).is_empty());
    let result: Result<(), String> = async {
        // Nothing to add and nothing to remove: no forge call.
        if !declares
            && store
                .project_schedules(&repo.owner, &repo.name)
                .await
                .map_err(|e| e.to_string())?
                .is_empty()
        {
            return Ok(());
        }
        let default = forge
            .default_branch(repo)
            .await
            .map_err(|e| e.to_string())?;
        if default != branch {
            return Ok(());
        }
        let head = forge
            .latest_commit(repo, branch)
            .await
            .map_err(|e| e.to_string())?;
        if head.sha != *after {
            return Ok(());
        }
        let entries = entries_from_files(repo, after, files, clock.now().await);
        store
            .replace_project_schedules(&repo.owner, &repo.name, after, &entries)
            .await
            .map_err(|e| e.to_string())
    }
    .await;
    if let Err(e) = result {
        tracing::warn!(
            org = %repo.owner,
            project = %repo.name,
            "cron: the schedule index was not updated from this push: {e}"
        );
    }
}

/// What a fire came to, as [`ScheduleFire::outcome`] names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FireOutcome {
    Run(String),
    Refused,
    Skipped,
}

impl FireOutcome {
    fn as_str(&self) -> &'static str {
        match self {
            FireOutcome::Run(_) => "run",
            FireOutcome::Refused => "refused",
            FireOutcome::Skipped => "skipped",
        }
    }
}

/// Start the Run of one Pipeline for one slot, at `sha` on `branch` (both
/// just read from the forge). `schedules` are the Pipeline's schedules due
/// at this slot, in order; the first whose `when:` matches and leaves a Step
/// to run is the one the Run is for, so a `when: event.schedule == …` on one
/// of two schedules naming the same minute still fires.
///
/// The shared read → compile → admission path, as a dispatch takes it: a
/// Pipeline that does not compile, a launch input with no default, or an
/// admission refusal is a refused Run; `when:` or step guards that leave
/// nothing to run start nothing. A forge or database error is returned for
/// the caller to record.
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_cron(
    st: &LaunchPorts,
    forge: &dyn ForgePort,
    repo: &RepoRef,
    branch: &str,
    sha: &str,
    pipeline: &str,
    schedules: &[String],
) -> Result<FireOutcome, TriggerError> {
    let db = st.db.as_ref();
    let clock = st.clock.as_ref();
    let ports = st.admission_ports();
    let Some(first) = schedules.first() else {
        return Ok(FireOutcome::Skipped);
    };
    let event_for = |schedule: &str| Event::Cron {
        repo: repo.clone(),
        r#ref: format!("refs/heads/{branch}"),
        sha: sha.to_string(),
        schedule: schedule.to_string(),
    };
    let event = event_for(first);
    let refuse = |message: String| {
        let errors = vec![CompileErrorDto::other(message.clone())];
        let event = event.clone();
        async move {
            record_refusal(db, clock, &event, pipeline, "schedule", message, &errors).await;
            Ok(FireOutcome::Refused)
        }
    };
    let yaml = match forge.read_file_at_ref(repo, sha, pipeline).await {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(yaml) => yaml,
            Err(_) => return refuse("the Pipeline file is not UTF-8".into()).await,
        },
        // Gone since the check listed it: the schedule went with it.
        Err(ForgeError::NotFound(_)) => return Ok(FireOutcome::Skipped),
        Err(e) => return Err(TriggerError::Forge(e)),
    };
    let installed = installed_libraries(ports.libraries, ports.plugins, &repo.owner).await?;
    let compiled = prefetch_libs_and_compile(forge, repo, sha, &yaml, &installed).await;
    let ir = match record_compile_failure(db, clock, &event, pipeline, compiled).await {
        Ok(ir) => ir,
        Err(TriggerError::Pipeline(_)) => return Ok(FireOutcome::Refused),
        Err(e) => return Err(e),
    };
    // The compiled Pipeline is the authority on what it declares.
    let declared: Vec<String> = scarab_pipeline::cron_schedules(&ir)
        .iter()
        .map(|s| s.trim().to_string())
        .collect();
    let due: Vec<&String> = schedules.iter().filter(|s| declared.contains(s)).collect();
    if due.is_empty() {
        return Ok(FireOutcome::Skipped);
    }
    let params = match scarab_pipeline::params::resolve_params(&ir.interface, &BTreeMap::new()) {
        Ok(p) => p,
        Err(e) => {
            return refuse(format!(
                "a cron Run takes no launch inputs, so every input needs a default: {e}"
            ))
            .await
        }
    };
    for schedule in due {
        let event = event_for(schedule);
        // The `when:` context, `event.changed_paths_known` (`false`: a cron
        // fire has no changed paths) included.
        let ctx = event.when_context();
        if !scarab_pipeline::matches_trigger(&ir, "cron", &ctx)
            .map_err(|e| TriggerError::Pipeline(e.to_string()))?
        {
            continue;
        }
        let guarded_off = scarab_pipeline::GuardedOff::by_when(&ir, &ctx, &params)
            .map_err(|e| TriggerError::Pipeline(e.to_string()))?;
        if guarded_off.covers(&ir) {
            continue;
        }
        return match admit_and_create_run(
            forge,
            db,
            clock,
            ports,
            &event,
            &ir,
            pipeline,
            crate::launch::persist::PipelineRead {
                yaml: &yaml,
                sha: Some(sha),
            },
            &guarded_off,
            Some(&params),
            crate::launch::persist::RunClaim::Nothing,
            GivenInputs::default(),
        )
        .await?
        {
            Admission::Created(run) => {
                crate::launch::admission::record_path_filter_note(
                    db,
                    clock,
                    &run,
                    &ir,
                    "cron",
                    &ctx,
                    &params,
                    &event.changed_paths(),
                )
                .await;
                Ok(FireOutcome::Run(run.0))
            }
            // Recorded by admission, except a branch-scoped Environment that
            // does not admit the default branch, which is the rule working.
            Admission::Refused(_) => Ok(FireOutcome::Refused),
            // A scheduled Run claims nothing.
            Admission::Claimed | Admission::Ended(_) => Ok(FireOutcome::Skipped),
        };
    }
    Ok(FireOutcome::Skipped)
}

type ProjectKey = (String, String);

/// The last successful check of a project's default branch.
#[derive(Debug, Clone)]
struct Checked {
    at: i64,
    branch: String,
    sha: String,
}

/// What a check of a project found.
enum Check {
    /// The default branch and its head, and the project's rows.
    Ready(Checked, Vec<ScheduleEntry>),
    /// The repository is no longer bound: its rows were dropped.
    Unbound,
    /// The forge answers another id for the name than the one recorded when
    /// the repository was enabled (flow audit B11): it was deleted and
    /// created again, and is not the Project. `diagnosis` is the open
    /// Diagnosis whose Repair makes it the Project, when one is stored.
    Recreated {
        recorded: u64,
        now: u64,
        diagnosis: Option<String>,
    },
}

#[derive(Default)]
struct LoopState {
    /// Projects with a task running.
    inflight: HashSet<ProjectKey>,
    /// The last successful check per project: reused for a slot it ran at
    /// most [`CHECK_EARLY_MS`] before.
    checked: HashMap<ProjectKey, Checked>,
    /// A project whose check failed is not checked again before this.
    retry_at: HashMap<ProjectKey, i64>,
    /// An owner the forge rate-limited is not called before this.
    backoff_until: HashMap<String, i64>,
    last_prune: i64,
    /// The lease term this replica last led in; a new term clears `checked`.
    term: Option<i64>,
}

/// The cron leader's loop state. One per replica; only the lease holder acts.
pub struct CronScheduler {
    st: LaunchPorts,
    owner: String,
    state: Mutex<LoopState>,
    owners: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl CronScheduler {
    pub fn new(st: LaunchPorts, owner: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            st,
            owner: owner.into(),
            state: Mutex::new(LoopState::default()),
            owners: Mutex::new(HashMap::new()),
        })
    }

    /// Run [`tick`](Self::tick) every [`TICK_MS`] until the task is dropped.
    pub fn spawn(self: Arc<Self>) -> JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                if let Err(e) = self.clone().tick().await {
                    tracing::warn!("cron: tick failed: {e}");
                }
                tokio::time::sleep(std::time::Duration::from_millis(TICK_MS)).await;
            }
        })
    }

    fn semaphore(&self, owner: &str) -> Arc<Semaphore> {
        self.owners
            .lock()
            .unwrap()
            .entry(owner.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(PER_OWNER_CHECKS)))
            .clone()
    }

    /// One pass: take or renew the lease, then start a task for each project
    /// with a slot due within [`CHECK_EARLY_MS`]. Returns the tasks, so a test
    /// can wait for them; the loop does not.
    pub async fn tick(self: Arc<Self>) -> Result<Vec<JoinHandle<()>>, String> {
        let (Some(store), Some(_)) = (self.st.schedules.clone(), self.st.forge.as_ref()) else {
            return Ok(Vec::new());
        };
        let lease = match self
            .st
            .db
            .lease(CRON_LEASE, &self.owner, LEASE_TTL_MS)
            .await
        {
            Ok(lease) => lease,
            Err(e) => {
                // The lease may be lost meanwhile; nothing checked is kept.
                self.state.lock().unwrap().checked.clear();
                return Err(e.to_string());
            }
        };
        {
            let mut s = self.state.lock().unwrap();
            if lease.owner != self.owner {
                // Another replica leads; what this one checked may go stale.
                s.checked.clear();
                s.term = None;
                return Ok(Vec::new());
            }
            if s.term != Some(lease.term) {
                // Led again after another replica did: start fresh.
                s.checked.clear();
                s.term = Some(lease.term);
            }
        }
        let now = self.st.clock.now().await.0;
        let prune = {
            let mut s = self.state.lock().unwrap();
            let due = now - s.last_prune >= PRUNE_EVERY_MS;
            if due {
                s.last_prune = now;
            }
            due
        };
        if prune {
            if let Err(e) = store.prune_fires(Timestamp(now - FIRES_KEPT_MS)).await {
                tracing::warn!("cron: pruning old fires failed: {e}");
            }
        }
        // Every due row, read a page at a time so no one query is unbounded,
        // before any is grouped: a project's rows can span pages (git-bug
        // 237ab13).
        let before = Timestamp(now + CHECK_EARLY_MS);
        let mut due: Vec<ScheduleEntry> = Vec::new();
        loop {
            let page = store
                .due_schedules(before, due.last(), DUE_BATCH)
                .await
                .map_err(|e| e.to_string())?;
            let last_page = page.len() < DUE_BATCH as usize;
            due.extend(page);
            if last_page {
                break;
            }
        }
        let mut groups: BTreeMap<ProjectKey, Vec<ScheduleEntry>> = BTreeMap::new();
        for row in due {
            groups
                .entry((row.org.clone(), row.project.clone()))
                .or_default()
                .push(row);
        }
        let mut tasks = Vec::new();
        for (key, rows) in groups {
            let backed_off = {
                let mut s = self.state.lock().unwrap();
                if s.inflight.contains(&key) || s.retry_at.get(&key).is_some_and(|t| *t > now) {
                    continue;
                }
                let backed_off = s.backoff_until.get(&key.0).is_some_and(|t| *t > now);
                s.inflight.insert(key.clone());
                backed_off
            };
            let me = self.clone();
            tasks.push(tokio::spawn(async move {
                if backed_off {
                    me.miss_overdue(&rows, now, "the forge rate-limited Scarab")
                        .await;
                } else {
                    me.run_project(&key, rows, now).await;
                }
                me.state.lock().unwrap().inflight.remove(&key);
            }));
        }
        Ok(tasks)
    }

    /// Check one project (or reuse a check made for this slot), then fire
    /// each of its rows that is due.
    async fn run_project(&self, key: &ProjectKey, rows: Vec<ScheduleEntry>, now: i64) {
        let repo = RepoRef {
            owner: key.0.clone(),
            name: key.1.clone(),
        };
        let earliest = rows.iter().map(|r| r.next_fire_at.0).min().unwrap_or(now);
        let current = self.st.clock.now().await.0;
        // A check is reused only when it was made for this slot, is still
        // recent, and every row was read from the head it saw.
        let reuse = self
            .state
            .lock()
            .unwrap()
            .checked
            .get(key)
            .filter(|c| {
                c.at >= earliest - CHECK_EARLY_MS
                    && current - c.at <= REUSE_MAX_AGE_MS
                    && rows.iter().all(|r| r.source_sha == c.sha)
            })
            .cloned();
        let sem = self.semaphore(&repo.owner);
        let (checked, rows) = match reuse {
            Some(c) => (c, rows),
            None => {
                let _permit = sem.acquire().await.expect("never closed");
                match self.check(&repo, &rows, now).await {
                    Ok(Check::Ready(c, rows)) => {
                        let mut s = self.state.lock().unwrap();
                        s.checked.insert(key.clone(), c.clone());
                        s.retry_at.remove(key);
                        (c, rows)
                    }
                    Ok(Check::Unbound) => return,
                    Ok(Check::Recreated {
                        recorded,
                        now: current,
                        diagnosis,
                    }) => {
                        self.refuse_recreated(key, &rows, now, recorded, current, diagnosis)
                            .await;
                        return;
                    }
                    Err(e) => {
                        self.check_failed(key, &rows, now, e).await;
                        return;
                    }
                }
            }
        };
        let now = self.st.clock.now().await.0;
        // One claim per Pipeline and slot: its schedules due then fire
        // together, so whichever one's `when:` matches makes the Run.
        let mut slots: BTreeMap<(String, i64), Vec<ScheduleEntry>> = BTreeMap::new();
        for row in rows.into_iter().filter(|r| r.next_fire_at.0 <= now) {
            slots
                .entry((row.pipeline.clone(), row.next_fire_at.0))
                .or_default()
                .push(row);
        }
        let mut ordered: Vec<_> = slots.into_values().collect();
        ordered.sort_by_key(|g| g[0].next_fire_at.0);
        for group in ordered {
            let _permit = sem.acquire().await.expect("never closed");
            self.fire(&repo, &checked, &group, now).await;
        }
    }

    /// Read the default branch and its head; when the head moved since the
    /// rows were written, re-read every Pipeline file there and rewrite the
    /// project's index. [`Check::Unbound`] when the repo is no longer bound
    /// (its rows are dropped), and [`Check::Recreated`] when the forge
    /// answers another id for it than the one recorded: then nothing of the
    /// new repository is read.
    async fn check(
        &self,
        repo: &RepoRef,
        rows: &[ScheduleEntry],
        now: i64,
    ) -> Result<Check, ForgeError> {
        let store = self.st.schedules.clone().expect("checked by tick");
        let forge = self.st.forge.clone().expect("checked by tick");
        let db_err = |e: scarab_engine::DbError| ForgeError::Api(format!("database: {e}"));
        if let Some(connections) = &self.st.connections {
            let bound = connections
                .resolve(repo)
                .await
                .map_err(|e| ForgeError::Api(format!("registry: {e}")))?;
            let Some(bound) = bound else {
                store
                    .replace_project_schedules(&repo.owner, &repo.name, "", &[])
                    .await
                    .map_err(db_err)?;
                return Ok(Check::Unbound);
            };
            // A binding with no id recorded fires as before; one whose id
            // the adapter cannot read is not compared. A read that fails
            // fails the check (its backoff, its rate-limit wait): nothing of
            // an unverified repository is read.
            let ports = IdentityPorts {
                connections: connections.as_ref(),
                diagnoses: self.st.diagnoses.as_deref(),
                clock: self.st.clock.as_ref(),
            };
            match compare_repo_identity(ports, forge.as_ref(), &bound, repo).await {
                RepoIdentity::Same | RepoIdentity::NotCompared => {}
                RepoIdentity::Recreated {
                    recorded,
                    now,
                    diagnosis,
                } => {
                    return Ok(Check::Recreated {
                        recorded,
                        now,
                        diagnosis,
                    })
                }
                RepoIdentity::Gone => {
                    return Err(ForgeError::NotFound(format!(
                        "repository {}/{} on the forge",
                        repo.owner, repo.name
                    )))
                }
                RepoIdentity::Unread(e) => return Err(e),
            }
        }
        let branch = forge.default_branch(repo).await?;
        let head = forge.latest_commit(repo, &branch).await?;
        if !scarab_forge::is_commit_sha(&head.sha) {
            return Err(ForgeError::Api(
                "the forge resolved the default branch to a value that is not a commit SHA".into(),
            ));
        }
        let moved = rows.is_empty() || rows.iter().any(|r| r.source_sha != head.sha);
        if moved {
            index_head(
                forge.as_ref(),
                store.as_ref(),
                repo,
                &head.sha,
                Timestamp(now),
            )
            .await?;
        }
        let rows = store
            .project_schedules(&repo.owner, &repo.name)
            .await
            .map_err(db_err)?;
        Ok(Check::Ready(
            Checked {
                at: now,
                branch,
                sha: head.sha,
            },
            rows,
        ))
    }

    /// The repository was deleted and created again on the forge: skip the
    /// slots due now, each recorded with the reason, and check again after
    /// [`RETRY_AFTER_ERROR_MS`] (the rows not due yet wait for theirs).
    async fn refuse_recreated(
        &self,
        key: &ProjectKey,
        rows: &[ScheduleEntry],
        now: i64,
        recorded: u64,
        current: u64,
        diagnosis: Option<String>,
    ) {
        tracing::warn!(
            org = %key.0,
            project = %key.1,
            recorded,
            now = current,
            diagnosis = ?diagnosis,
            "cron: the repository was deleted and created again on the forge; its slots are \
             skipped"
        );
        let checked_at = self.st.clock.now().await.0;
        self.state
            .lock()
            .unwrap()
            .retry_at
            .insert(key.clone(), checked_at + RETRY_AFTER_ERROR_MS);
        let repo = RepoRef {
            owner: key.0.clone(),
            name: key.1.clone(),
        };
        let message = format!(
            "the slot was skipped: {}",
            recreated_refusal(
                &repo,
                recorded,
                current,
                diagnosis.as_deref(),
                "its Pipelines were not read",
            )
        );
        let due: Vec<&ScheduleEntry> = rows.iter().filter(|r| r.next_fire_at.0 <= now).collect();
        self.record_skipped(&due, now, &message).await;
    }

    /// A check failed: try again after [`RETRY_AFTER_ERROR_MS`] (or the
    /// forge's reset, for a rate limit), and skip the slots already past
    /// [`MISS_AFTER_MS`].
    async fn check_failed(
        &self,
        key: &ProjectKey,
        rows: &[ScheduleEntry],
        now: i64,
        e: ForgeError,
    ) {
        tracing::warn!(org = %key.0, project = %key.1, "cron: checking the default branch failed: {e}");
        // Waits run from when the check gave up, not from the tick: the
        // adapter's own retries may have taken a while.
        let failed_at = self.st.clock.now().await.0;
        self.state
            .lock()
            .unwrap()
            .retry_at
            .insert(key.clone(), failed_at + RETRY_AFTER_ERROR_MS);
        self.back_off(&key.0, &e, failed_at);
        let why = shown_words(&e);
        self.miss_overdue(rows, now, &why).await;
    }

    /// After a rate limit, leave the owner alone until the forge's reset.
    fn back_off(&self, owner: &str, e: &ForgeError, at: i64) {
        if let ForgeError::RateLimited {
            retry_after_secs, ..
        } = e
        {
            let wait = retry_after_secs.map_or(DEFAULT_BACKOFF_MS, |s| s as i64 * 1000);
            self.state
                .lock()
                .unwrap()
                .backoff_until
                .insert(owner.to_string(), at + wait);
        }
    }

    /// Skip each row whose slot is more than [`MISS_AFTER_MS`] past: claim it
    /// as `missed`, record a refused Run saying why, and move the row on.
    async fn miss_overdue(&self, rows: &[ScheduleEntry], now: i64, why: &str) {
        let overdue: Vec<&ScheduleEntry> = rows
            .iter()
            .filter(|r| r.next_fire_at.0 + MISS_AFTER_MS < now)
            .collect();
        let message = format!("the slot was skipped, its default branch not read in time: {why}");
        self.record_skipped(&overdue, now, &message).await;
    }

    /// Record each of `rows` as a missed slot with `message` (a refused Run
    /// the project's page lists), and move it to its next slot.
    async fn record_skipped(&self, rows: &[&ScheduleEntry], now: i64, message: &str) {
        let store = self.st.schedules.clone().expect("checked by tick");
        for row in rows.iter().copied() {
            let fire = ScheduleFire {
                org: row.org.clone(),
                project: row.project.clone(),
                pipeline: row.pipeline.clone(),
                schedule: row.schedule.clone(),
                slot_at: row.next_fire_at,
                fired_at: Timestamp(now),
                outcome: "missed".into(),
                run_id: None,
            };
            match store.claim_fire(&fire).await {
                Ok(true) => {
                    let message = message.to_string();
                    let refused = scarab_engine::RefusedRun {
                        id: 0,
                        org: row.org.clone(),
                        project: row.project.clone(),
                        pipeline: row.pipeline.clone(),
                        trigger_kind: "cron".into(),
                        actor: None,
                        git_ref: None,
                        sha: None,
                        title: Some(row.schedule.clone()),
                        reason_kind: "schedule".into(),
                        errors: serde_json::to_value(vec![CompileErrorDto::other(message.clone())])
                            .unwrap_or_default(),
                        message,
                        created_at: Timestamp(now),
                    };
                    if let Err(e) = self.st.db.record_refused_run(&refused).await {
                        tracing::warn!("cron: recording a missed slot failed: {e}");
                    }
                }
                Ok(false) => {}
                Err(e) => tracing::warn!("cron: claiming a missed slot failed: {e}"),
            }
            self.advance(row, now).await;
        }
    }

    /// Claim one Pipeline's slot, make its Run from the schedules due then
    /// (`group`, all at the same slot), record the outcome, and move each row
    /// to its next slot after `now`.
    async fn fire(&self, repo: &RepoRef, checked: &Checked, group: &[ScheduleEntry], now: i64) {
        let store = self.st.schedules.clone().expect("checked by tick");
        let forge = self.st.forge.clone().expect("checked by tick");
        let first = &group[0];
        let fire = ScheduleFire {
            org: first.org.clone(),
            project: first.project.clone(),
            pipeline: first.pipeline.clone(),
            schedule: first.schedule.clone(),
            slot_at: first.next_fire_at,
            fired_at: Timestamp(now),
            outcome: "pending".into(),
            run_id: None,
        };
        match store.claim_fire(&fire).await {
            Ok(true) => {
                let schedules: Vec<String> = group.iter().map(|r| r.schedule.clone()).collect();
                let outcome = match dispatch_cron(
                    &self.st,
                    forge.as_ref(),
                    repo,
                    &checked.branch,
                    &checked.sha,
                    &first.pipeline,
                    &schedules,
                )
                .await
                {
                    Ok(o) => o,
                    Err(e) => {
                        tracing::warn!(
                            org = %first.org,
                            project = %first.project,
                            pipeline = %first.pipeline,
                            "cron: the fire failed: {e}"
                        );
                        if let TriggerError::Forge(fe) = &e {
                            self.back_off(&repo.owner, fe, self.st.clock.now().await.0);
                        }
                        let event = Event::Cron {
                            repo: repo.clone(),
                            r#ref: format!("refs/heads/{}", checked.branch),
                            sha: checked.sha.clone(),
                            schedule: first.schedule.clone(),
                        };
                        let why = match &e {
                            TriggerError::Forge(fe) => shown_words(fe),
                            TriggerError::Db(_) => {
                                "Scarab could not read or write its database. \
                                                    An operator finds the error in the server's log"
                                    .to_string()
                            }
                            own => own.to_string(),
                        };
                        let message = format!("the slot was skipped: {why}");
                        let errors = vec![CompileErrorDto::other(message.clone())];
                        record_refusal(
                            self.st.db.as_ref(),
                            self.st.clock.as_ref(),
                            &event,
                            &first.pipeline,
                            "schedule",
                            message,
                            &errors,
                        )
                        .await;
                        FireOutcome::Refused
                    }
                };
                let run = match &outcome {
                    FireOutcome::Run(id) => Some(id.as_str()),
                    _ => None,
                };
                if let Err(e) = store
                    .finish_fire(
                        &first.org,
                        &first.project,
                        &first.pipeline,
                        first.next_fire_at,
                        outcome.as_str(),
                        run,
                    )
                    .await
                {
                    tracing::warn!("cron: recording a fire failed: {e}");
                }
            }
            // Claimed already: another replica made this slot's Run.
            Ok(false) => {}
            Err(e) => {
                tracing::warn!("cron: claiming a slot failed: {e}");
                return;
            }
        }
        for row in group {
            self.advance(row, now).await;
        }
    }

    /// Move the row from its slot to the first slot after `now` (after a
    /// downtime the missed slots fire once, not once each).
    async fn advance(&self, row: &ScheduleEntry, now: i64) {
        let store = self.st.schedules.clone().expect("checked by tick");
        let next = Schedule::parse(&row.schedule)
            .ok()
            .and_then(|s| s.next_after(now.max(row.next_fire_at.0)))
            .unwrap_or(i64::MAX);
        if let Err(e) = store
            .advance_schedule(row, row.next_fire_at, Timestamp(next))
            .await
        {
            tracing::warn!("cron: moving a schedule to its next slot failed: {e}");
        }
    }
}
