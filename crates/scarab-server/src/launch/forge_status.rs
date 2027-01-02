//! Commit statuses on the forge: the outbox drain that posts a Run's status,
//! its Check lanes' and a refusal's, and what each post says.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use scarab_engine::{
    CheckLane, CheckLaneChanged, Clock, Db, DbError, LaneVerdict, OutboxMessage, ProjectCommit,
    RunGuard, RunId, RunStatus, StatusClaim, StepRun, StepStatus, Timestamp, CHECK_LANE_CHANGED,
    MAX_DELIVERY_ATTEMPTS, REFUSAL_STATUS, RUN_STATUS_CHANGED,
};
use scarab_forge::ForgeError;

use crate::base::run_facts::{root_trigger_is_fork_code, run_trigger, trigger_chain_root};
use crate::launch::origin::{origin_sha, run_id_for};

/// How long one `set_status` may take, token mint included, before the drain
/// counts it as failed. Shorter than the shortest stall cutoff an operator may
/// give the driver (30 s), so a forge that does not answer costs its post and
/// not the pass.
const POST_TIMEOUT: Duration = Duration::from_secs(20);

/// A post that fails after this long counts as one the forge did not answer:
/// below the adapters' connect timeout (10 s), above what a forge needs to
/// refuse. The time is that of the whole `set_status`, with the lookup of the
/// connection, the token mint and the adapter's retries. So a rate limit that
/// outlasts the retries counts too, and holds for the connection as well.
const UNANSWERED_AFTER: Duration = Duration::from_secs(5);

/// How long a message stays claimed from just before its post: longer than
/// [`POST_TIMEOUT`] and the reads around it, so no other replica takes the
/// message while its post is on the way. It is also how long the status waits
/// when this replica dies during the post, so it is not much longer.
const POST_CLAIM_MS: i64 = 45_000;

/// How often one delivery posts a status that keeps changing under it. Then
/// the message waits for its next delivery, and the drain goes on.
const POSTS_PER_DELIVERY: usize = 3;

/// How many Runs of a commit are read at a time to find the one that owns a
/// status name ([`Drain::standing`]).
const CLAIMS_PAGE: u32 = 32;

/// Queue a `failure` commit status on the event's commit for a pipeline
/// that `event` did not start, under the context a Run of the pipeline
/// posts under, so the check line the Run would have used resolves.
/// `description` says why (capped to what a forge accepts); `target_path`
/// is the UI page that shows it.
///
/// The idempotency key is the repository, commit, context, description and
/// the id `event` gives a Run of the pipeline ([`run_id_for`]). A
/// redelivered `run_finished` derives the same id and queues nothing new (a
/// redelivered webhook is stopped earlier, by the replay guard). Every other
/// event gets a new id, so a refusal on a commit where a later Run of the
/// pipeline has since posted its own status is posted again, and the check
/// does not keep that Run's status (git-bug e5089fd). From this message's
/// time on the refusal owns the status name, as a Run started then would
/// ([`drain_forge_statuses`]). An event with no
/// commit has nothing to post on. A failed enqueue is logged and the
/// delivery goes on.
pub(crate) async fn enqueue_refusal_status(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    path: &str,
    pipeline_name: &str,
    description: &str,
    target_path: &str,
) {
    let now = clock.now().await;
    // A chain that cannot be read is one with no known root.
    let root = trigger_chain_root(db, &event.context()["event"]).await;
    let Some(msg) = refusal_status_message(
        event,
        root.ok().flatten().as_ref(),
        path,
        pipeline_name,
        description,
        target_path,
        now,
    ) else {
        return;
    };
    if let Err(e) = db.enqueue_outbox(&msg).await {
        let (org, project) = event.repo().map_or((String::new(), String::new()), |r| {
            (r.owner.clone(), r.name.clone())
        });
        tracing::warn!(
            org = %org,
            project = %project,
            pipeline = %path,
            error = %e,
            "queueing the refusal's commit status failed; the commit shows no status"
        );
    }
}

/// The commit a refusal's status is posted to: a push's pushed head
/// (`after`), a pull request's head, the commit of a manual, API, cron or
/// upstream Run, the commit a tag or release was resolved to. `None` for an
/// event with no commit (a comment, a tag not resolved).
pub(crate) fn status_sha(event: &scarab_forge::Event) -> Option<String> {
    origin_sha(event)
}

/// The outbox row of [`enqueue_refusal_status`]: `None` for an event with no
/// commit to post on. `root` is the trigger its chain started from
/// ([`trigger_chain_root`]): it picks the context ([`status_context`]), and
/// says whether the refusal is of a fork's code, as it does for a Run.
pub(crate) fn refusal_status_message(
    event: &scarab_forge::Event,
    root: Option<&serde_json::Value>,
    path: &str,
    pipeline_name: &str,
    description: &str,
    target_path: &str,
    now: Timestamp,
) -> Option<scarab_engine::OutboxMessage> {
    use sha2::{Digest, Sha256};
    let repo = event.repo()?;
    let sha = status_sha(event)?;
    let (org, project) = (&repo.owner, &repo.name);
    let origin = origin_kind(&event.context()["event"], root);
    let context = status_context(Some(pipeline_name), &origin);
    let description = scarab_forge::cap_status_description(description);
    let run = run_id_for(event, path);
    let digest = Sha256::digest(format!(
        "{org}/{project}\n{sha}\n{context}\n{description}\n{}",
        run.0
    ));
    let key: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    Some(scarab_engine::OutboxMessage {
        id: scarab_engine::OutboxId(0),
        run,
        kind: REFUSAL_STATUS.to_string(),
        payload: serde_json::json!({
            "repo": { "owner": org, "name": project },
            "sha": sha,
            "context": context,
            "description": description,
            "target_path": target_path,
            "fork": root.is_none_or(root_trigger_is_fork_code),
        }),
        idempotency_key: format!("{REFUSAL_STATUS}:{key}"),
        at: now,
    })
}

/// Drain "run status changed" outbox notifications and post the matching commit
/// status back to the forge (ADR-0010, 0013). Every replica runs this. A
/// message says that the status under one name may have changed; the post says
/// what stands there when it is made, so a redelivered message never posts an
/// old one. Returns how many statuses were posted.
///
/// **A name shows the status of one Run, its owner.** Several Runs can post
/// under one name on one commit: a push and a pull request start the same
/// pipeline, or a person starts it again. The owner is the Run that was
/// created, rerun or retried last. A message of any Run of the name posts the
/// owner's status ([`Drain::standing`]). A Check lane's name belongs to the
/// last of those Runs that has the lane, so a lane only an older Run has keeps
/// its verdict.
///
/// **A Run of a fork's code never owns a name beside one of the repository's
/// own code** ([`NameKind`]). Anyone may open a pull request on a commit of
/// the repository, and its Run must not hide a failure. Beside an own-code Run
/// of the pipeline, with or without the lane in question, the fork Runs post
/// under `scarab/<pipeline> (fork)`, and the last of them owns that name. With
/// only fork Runs on the commit they post under the plain name, which is the
/// one a fork's pull request has to answer. A message of a fork Run brings the
/// plain name up to date first: a post that its Run made there while it was
/// alone can land after the own-code Run's, when no other message is left to
/// correct it. A fork Run that ended before the own-code Run started has no
/// message left, and is not posted again under its new name.
///
/// A Run that waits to start (in a concurrency group, for a free slot) owns
/// its name from its creation, but writes no message until it starts: the
/// status before it stays until then, or until another message of the name.
///
/// **The last status on the forge is the current one.** The status can change
/// while its post is on the way, and another replica can post the new one
/// first; the old one then lands last. So a message is retired
/// (`mark_dispatched`) only once the owner and its status, read again after
/// the post for the name posted under, are the ones posted. If either changed,
/// the drain posts again, at most [`POSTS_PER_DELIVERY`] times a name, and then
/// leaves the message for redelivery. It converges: each further post needs a
/// further change of a Run of the name, and every change of an owner that has
/// started writes a message of its own (a Rerun or Retry also of a Run that is
/// still running). The drain renews its claim before each message and each
/// post ([`POST_CLAIM_MS`]) and leaves a message another replica has claimed.
/// Not covered: a request whose answer the drain gave up on and that the
/// forge applies later still, after the redelivery.
///
/// Of several messages for one status in a batch, only the newest is posted.
///
/// **A connection that does not answer costs a batch one post**, not one for
/// each status, so those of another connection wait one post behind it. Once a
/// post fails after [`UNANSWERED_AFTER`], the batch sends nothing more through
/// its connection. What was not sent did not fail: only posts the forge did
/// not take dead-letter a message.
///
/// A message that is not sent is not overtaken for ever. A batch goes by id,
/// so each time it is passed over, an older message of its connection was
/// tried and failed, and that one is dead-lettered after
/// [`MAX_DELIVERY_ATTEMPTS`]: with `k` older ones it is passed over at most
/// `k * MAX_DELIVERY_ATTEMPTS` times. It is also claimable again after half the
/// pause of the one that failed. So when a single repository times out on a
/// connection that works, the next batch posts the others without it.
///
/// Cost, beyond what a post needs to say: one update by primary key per
/// message for the claim, and before and after each post one read of the
/// commit's refusals and one of its Runs, each by an index, of the trigger of each Run of the pipeline down
/// to the owner, and of the owner's row, for a Check lane also its Steps. Down
/// to the owner is every Run of the pipeline when all are fork code.
///
/// A store error on the way ends the pass and leaves the message for
/// redelivery: a guess at the owner could post the wrong Run's verdict.
///
/// A post that fails is left for redelivery (at-least-once, and `set_status`
/// is idempotent on the forge).
///
/// It posts the [`REFUSAL_STATUS`] messages the same way: the `failure` on a
/// commit whose pipeline the event did not start (it did not compile, or was
/// refused). **A refusal owns the name as a Run started at that moment
/// would** (git-bug d993241): a Run that was on the commit before it and
/// passes later does not hide it, and a Run started, rerun or retried after it
/// takes the name over. Of a Run and a refusal at one time the refusal has it.
/// The times are those of the replicas' clocks, as between two Runs: of two
/// starts closer together than the clocks are apart, either can be the later.
/// A refused fork event is to an own-code Run what a fork's Run is, and an
/// own-code refusal keeps a fork's Run off the plain name. A refusal posts no
/// lane's name: no Run started, so a Check lane a branch protection rule
/// requires stays absent, which keeps the merge blocked.
///
/// And the [`CHECK_LANE_CHANGED`] messages: the verdict of each Check lane
/// under its own context. The scheduler writes them as lanes settle; each
/// Run status message drained here writes them too ([`tell_check_lanes`]),
/// so the lanes are told of a Run's start and of every way it can end.
///
/// `public_url` is Scarab's public base URL: every status carries the
/// **required** deep-link back to its run (`{public_url}/<org>/<repo>/runs/{id}`,
/// ADR-0046) — a status without a way back to its run is a dead end. A
/// refusal has no Run; its link opens the repository page, or the org's
/// Environment settings for an Environment refusal.
///
/// `identities` names, by handle, the person whose rejection at a gate
/// failed a Run (its description, `Rejected by <handle>: <reason>`). It is
/// required, so no caller can post a principal's id in that place.
pub async fn drain_forge_statuses(
    forge: &dyn scarab_forge::ForgePort,
    identities: &dyn scarab_identity::IdentityStore,
    db: &dyn Db,
    owner: &str,
    limit: u32,
    visibility_ms: i64,
    public_url: &str,
) -> Result<usize, DbError> {
    drain_forge_statuses_telling(
        forge,
        identities,
        db,
        owner,
        limit,
        visibility_ms,
        public_url,
        &|| {},
    )
    .await
}

/// [`drain_forge_statuses`], calling `progress` before each post, of which
/// one message may take [`POSTS_PER_DELIVERY`] for each of its names. A batch
/// against a slow forge can take longer than the driver's stall cutoff, and
/// each post is progress.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn drain_forge_statuses_telling(
    forge: &dyn scarab_forge::ForgePort,
    identities: &dyn scarab_identity::IdentityStore,
    db: &dyn Db,
    owner: &str,
    limit: u32,
    visibility_ms: i64,
    public_url: &str,
    progress: &(dyn Fn() + Sync),
) -> Result<usize, DbError> {
    let mut msgs = db
        .claim_outbox(owner, Some(RUN_STATUS_CHANGED), limit, visibility_ms)
        .await?;
    for msg in &msgs {
        tell_check_lanes(db, msg).await?;
    }
    for kind in [REFUSAL_STATUS, CHECK_LANE_CHANGED] {
        msgs.extend(
            db.claim_outbox(owner, Some(kind), limit, visibility_ms)
                .await?,
        );
    }
    // Across the kinds too: what is passed over is behind older ones only.
    msgs.sort_by_key(|msg| msg.id.0);
    let newest = newest_of_each(&msgs);
    let drain = Drain {
        forge,
        identities,
        db,
        public_url,
        progress,
    };
    let mut posted = 0;
    // Connections that left a post of this batch without an answer.
    let mut unanswered = HashSet::new();
    for msg in &msgs {
        // The claim was taken for the whole batch; the posts before this one
        // may have outlasted it.
        if !db.renew_outbox_claim(msg.id, owner, POST_CLAIM_MS).await? {
            continue;
        }
        let subject = Subject::of(msg);
        if newest.get(&(&msg.run, subject.clone())) != Some(&msg.id.0) {
            db.mark_dispatched(msg.id).await?;
            continue;
        }
        let delivery = match drain.deliver(msg, &subject, owner, &unanswered).await {
            Ok(delivery) => delivery,
            Err(e) => {
                db.renew_outbox_claim(msg.id, owner, visibility_ms).await?;
                return Err(e);
            }
        };
        posted += delivery.posted;
        match delivery.end {
            End::Retired => db.mark_dispatched(msg.id).await?,
            // Back to the pause every redelivery has.
            End::StillChanging => {
                db.renew_outbox_claim(msg.id, owner, visibility_ms).await?;
            }
            // Before the one that failed, so the next batch tries this one.
            End::NotSent => {
                db.renew_outbox_claim(msg.id, owner, visibility_ms / 2)
                    .await?;
            }
            End::Failed(failed) => {
                count_failed_post(db, msg, &failed).await?;
                db.renew_outbox_claim(msg.id, owner, visibility_ms).await?;
                if failed.after >= UNANSWERED_AFTER {
                    unanswered.extend(forge.connection_of(&failed.repo).await);
                }
            }
        }
    }
    Ok(posted)
}

/// Count a post the forge did not take. It stays on the outbox for
/// redelivery but is no longer SILENT: log it, count the failed delivery, and
/// dead-letter the MESSAGE after MAX_DELIVERY_ATTEMPTS so a
/// permanently-rejected post — e.g. HTTP 403 "Resource not accessible by
/// integration" when the App lacks statuses:write — surfaces instead of
/// retrying forever. Mirrors scheduler::reconcile poison handling (ADR-0047),
/// but never dead-letters the run: the run's verdict is independent of the
/// forge accepting it.
async fn count_failed_post(
    db: &dyn Db,
    msg: &OutboxMessage,
    failed: &FailedPost,
) -> Result<(), DbError> {
    let FailedPost {
        repo, sha, error, ..
    } = failed;
    let failures = db.record_outbox_failure(msg.id).await?;
    crate::base::metrics::record_forge_status_failure();
    tracing::warn!(
        run = %msg.run.0,
        kind = %msg.kind,
        repo = %format!("{}/{}", repo.owner, repo.name),
        sha = %sha,
        failures,
        error = %error,
        "forge set_status failed; left on outbox for redelivery"
    );
    if failures >= MAX_DELIVERY_ATTEMPTS {
        db.dead_letter_outbox(msg.id).await?;
        crate::base::metrics::record_forge_status_dead_lettered();
        tracing::error!(
            run = %msg.run.0,
            kind = %msg.kind,
            repo = %format!("{}/{}", repo.owner, repo.name),
            sha = %sha,
            failures,
            error = %error,
            "forge set_status dead-lettered as poison — status will NOT be \
             posted; check the forge App's statuses:write permission"
        );
    }
    Ok(())
}

/// Whose status a message is about, within its Run.
#[derive(Clone, PartialEq, Eq, Hash)]
enum Subject {
    /// The Run's own status.
    Run,
    /// The verdict of the Check lane of this name.
    Lane(String),
    /// A refusal, by its idempotency key: it never changes.
    Refusal(String),
    /// A lane message with a payload that does not parse: retired.
    Malformed,
}

impl Subject {
    fn of(msg: &OutboxMessage) -> Self {
        match msg.kind.as_str() {
            REFUSAL_STATUS => Self::Refusal(msg.idempotency_key.clone()),
            CHECK_LANE_CHANGED => {
                match serde_json::from_value::<CheckLaneChanged>(msg.payload.clone()) {
                    Ok(changed) => Self::Lane(changed.lane),
                    Err(_) => Self::Malformed,
                }
            }
            _ => Self::Run,
        }
    }
}

/// The id of the newest message of each subject in `msgs`. Its post says what
/// every older one would.
fn newest_of_each(msgs: &[OutboxMessage]) -> HashMap<(&RunId, Subject), i64> {
    let mut newest = HashMap::new();
    for msg in msgs {
        let id = newest
            .entry((&msg.run, Subject::of(msg)))
            .or_insert(msg.id.0);
        *id = msg.id.0.max(*id);
    }
    newest
}

/// A commit status name a message may change: the one of `kind` for the Runs
/// and refusals named as `of` is, or for their Check lane `lane`.
struct StatusName {
    of: Named,
    lane: Option<String>,
    kind: NameKind,
}

/// The Run or the refusal a message is of, and the plain name it posts under.
#[derive(Clone)]
struct Named {
    run: RunId,
    repo: scarab_forge::RepoRef,
    sha: String,
    /// Its context of [`NameKind::Plain`], not that of a lane.
    plain: String,
    fork_code: bool,
}

/// The two names the Runs of one pipeline on one commit can post under.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NameKind {
    /// `scarab/<pipeline>`, which a branch protection rule requires: of the
    /// Runs of the repository's own code, and of fork Runs while there is no
    /// other.
    Plain,
    /// `scarab/<pipeline> (fork)`: of the fork Runs beside an own-code Run.
    Fork,
}

impl NameKind {
    fn of_plain(self, plain: String) -> String {
        match self {
            Self::Plain => plain,
            Self::Fork => format!("{plain} (fork)"),
        }
    }
}

/// A Run that posts commit statuses, with what decides the names it posts
/// under and which Run owns them. Fixed when the Run is created.
#[derive(Clone)]
struct NamedRun {
    run: RunId,
    repo: scarab_forge::RepoRef,
    sha: String,
    pipeline: Option<String>,
    /// The trigger kind its chain started from ([`origin_kind`]).
    origin: String,
    fork_code: bool,
}

impl NamedRun {
    /// `None` for a Run whose recorded trigger names no repository or commit,
    /// or that recorded none (its creation failed before that): it posts
    /// nothing, so it owns no name.
    async fn read(
        db: &dyn Db,
        run: &RunId,
        pipeline: Option<String>,
    ) -> Result<Option<Self>, DbError> {
        let Some((trigger, _actor)) = run_trigger(db, run).await? else {
            return Ok(None);
        };
        let (Some(owner), Some(name), Some(sha)) = (
            trigger["repo"]["owner"].as_str(),
            trigger["repo"]["name"].as_str(),
            trigger["sha"].as_str(),
        ) else {
            return Ok(None);
        };
        // One walk of the chain answers both, fork code as
        // `trigger_is_fork_code` has it: a chain that cannot be followed is.
        let root = trigger_chain_root(db, &trigger).await?;
        Ok(Some(Self {
            run: run.clone(),
            repo: scarab_forge::RepoRef {
                owner: owner.to_string(),
                name: name.to_string(),
            },
            sha: sha.to_string(),
            pipeline,
            origin: origin_kind(&trigger, root.as_ref()),
            fork_code: root.as_ref().is_none_or(root_trigger_is_fork_code),
        }))
    }

    /// The context of `kind` the Run posts under, or its Check lane `lane`.
    /// `None` for a lane of a Run stamped with no pipeline name: it has none of
    /// its own.
    fn context(&self, lane: Option<&str>, kind: NameKind) -> Option<String> {
        let pipeline = self.pipeline.as_deref();
        let plain = match lane {
            None => status_context(pipeline, &self.origin),
            Some(lane) => {
                let pipeline = pipeline.map(str::trim).filter(|p| !p.is_empty())?;
                status_context(Some(&format!("{pipeline}/{lane}")), &self.origin)
            }
        };
        Some(kind.of_plain(plain))
    }
}

impl Named {
    fn run(run: &NamedRun) -> Self {
        let pipeline = run.pipeline.as_deref();
        Self {
            run: run.run.clone(),
            repo: run.repo.clone(),
            sha: run.sha.clone(),
            plain: status_context(pipeline, &run.origin),
            fork_code: run.fork_code,
        }
    }

    fn refusal(refusal: &Refusal) -> Self {
        Self {
            run: refusal.run.clone(),
            repo: refusal.repo.clone(),
            sha: refusal.sha.clone(),
            plain: refusal.context.clone(),
            fork_code: refusal.fork_code,
        }
    }

    fn commit(&self) -> ProjectCommit<'_> {
        ProjectCommit {
            org: &self.repo.owner,
            project: &self.repo.name,
            sha: &self.sha,
        }
    }

    /// The Run of `claim`, when its names are those of this one, whoever's
    /// code either builds. The pipeline is compared first: it needs no read.
    /// What the trigger adds to a name comes after the pipeline.
    async fn named_alike(
        &self,
        db: &dyn Db,
        claim: &StatusClaim,
    ) -> Result<Option<NamedRun>, DbError> {
        if !self
            .plain
            .starts_with(&status_context(claim.pipeline.as_deref(), ""))
        {
            return Ok(None);
        }
        let other = NamedRun::read(db, &claim.run, claim.pipeline.clone()).await?;
        Ok(other.filter(|other| Named::run(other).plain == self.plain))
    }
}

/// What a [`REFUSAL_STATUS`] message says ([`refusal_status_message`]).
#[derive(Clone)]
struct Refusal {
    /// The message, which is this refusal alone.
    id: scarab_engine::OutboxId,
    /// The id a Run of the event would have had.
    run: RunId,
    at: Timestamp,
    repo: scarab_forge::RepoRef,
    sha: String,
    context: String,
    description: Option<String>,
    target_path: String,
    fork_code: bool,
}

impl Refusal {
    /// `None` for a malformed payload.
    fn of(msg: &OutboxMessage) -> Option<Self> {
        let p = &msg.payload;
        let field = |v: &serde_json::Value| v.as_str().map(str::to_string);
        Some(Self {
            id: msg.id,
            run: msg.run.clone(),
            at: msg.at,
            repo: scarab_forge::RepoRef {
                owner: field(&p["repo"]["owner"])?,
                name: field(&p["repo"]["name"])?,
            },
            sha: field(&p["sha"])?,
            context: field(&p["context"])?,
            description: field(&p["description"]),
            target_path: field(&p["target_path"])?,
            // A message of before 0.32 has none, and posts where it did.
            fork_code: p["fork"].as_bool().unwrap_or(false),
        })
    }

    /// The `failure` it posts under its name of `kind`.
    fn post(&self, kind: NameKind, public_url: &str) -> Post {
        let commit = scarab_forge::Commit {
            sha: self.sha.clone(),
            message: String::new(),
        };
        let status = scarab_forge::Status {
            context: kind.of_plain(self.context.clone()),
            state: scarab_forge::StatusState::Failure,
            target_url: format!("{}{}", public_url.trim_end_matches('/'), self.target_path),
            description: self.description.clone(),
        };
        (self.repo.clone(), commit, status)
    }
}

/// What a post says, and what is read again after it.
enum Standing {
    /// A refusal owns the name of this kind.
    Refused(Box<Refusal>, NameKind),
    /// The status of the Run that owns the name.
    Owned(Box<OwnerStatus>),
}

/// The Run that owns a status name of `kind`, and what its status is.
struct OwnerStatus {
    owner: NamedRun,
    kind: NameKind,
    status: OwnStatus,
}

/// A Run's own status, or that of one of its Check lanes.
enum OwnStatus {
    Run(RunGuard),
    Lane {
        guard: RunGuard,
        lane: CheckLane,
        steps: Vec<StepRun>,
    },
}

impl Standing {
    /// Whether a post made of `self` still says what a post of `now` would:
    /// of the same Run, whose page it links, the same status.
    fn says_the_same_as(&self, now: &Standing) -> bool {
        match (self, now) {
            (Self::Refused(was, _), Self::Refused(now, _)) => was.id == now.id,
            (Self::Owned(was), Self::Owned(now)) => {
                was.owner.run == now.owner.run && was.status.says_the_same_as(&now.status)
            }
            _ => false,
        }
    }
}

impl OwnStatus {
    /// Of one Run at two times. Every unfinished Run and lane says `pending`.
    /// A verdict is compared with its round: a Rerun can end in the same one.
    fn says_the_same_as(&self, now: &OwnStatus) -> bool {
        match (self, now) {
            (Self::Run(was), Self::Run(now)) => {
                was == now || !(was.status.is_terminal() || now.status.is_terminal())
            }
            (
                Self::Lane {
                    guard: was,
                    lane: old,
                    ..
                },
                Self::Lane {
                    guard: now,
                    lane: new,
                    ..
                },
            ) => {
                let round = |g: &RunGuard| (g.generation, g.rearm_seq);
                (old.verdict == LaneVerdict::Pending && new.verdict == LaneVerdict::Pending)
                    || (round(was) == round(now) && old == new)
            }
            _ => false,
        }
    }
}

/// Those of one code, the repository's own or a fork's, that a status name may
/// be of, as [`Drain::standing`] finds them.
#[derive(Default)]
struct Contenders {
    /// Whether there is one at all: an own-code Run without the lane asked for,
    /// or an own-code refusal, still keeps a fork's Run off the plain name.
    any: bool,
    /// The newest with a status under the name.
    newest: Option<Standing>,
    /// The newest refusal, until it is compared.
    refusal: Option<Refusal>,
}

impl Contenders {
    /// Make the refusal the newest, unless there is a newer one or it is older
    /// than `claim`, the next Run's; `None` when no Run is left.
    fn refusal_before(&mut self, claim: Option<Timestamp>, kind: NameKind) {
        let due = |r: &mut Refusal| claim.is_none_or(|at| r.at >= at);
        if let Some(refusal) = self.refusal.take_if(due) {
            self.newest
                .get_or_insert_with(|| Standing::Refused(Box::new(refusal), kind));
        }
    }
}

/// How one message's delivery ended, and how many statuses it posted.
struct Delivery {
    posted: usize,
    end: End,
}

enum End {
    /// The forge has the current status, or there is none to post.
    Retired,
    /// The status changed under every post.
    StillChanging,
    /// Not tried: its connection left a post of this batch without an answer.
    NotSent,
    Failed(FailedPost),
}

/// A post to this repository and commit the forge did not take.
struct FailedPost {
    repo: scarab_forge::RepoRef,
    sha: String,
    error: ForgeError,
    /// How long it took to fail.
    after: Duration,
}

struct Drain<'a> {
    forge: &'a dyn scarab_forge::ForgePort,
    identities: &'a dyn scarab_identity::IdentityStore,
    db: &'a dyn Db,
    public_url: &'a str,
    progress: &'a (dyn Fn() + Sync),
}

impl Drain<'_> {
    /// Bring each name `subject` may change up to date, until one post is not
    /// taken or never settles ([`drain_forge_statuses`]): the redelivery then
    /// does them all again. Nothing is sent through a connection in
    /// `unanswered`. The caller holds the claim.
    async fn deliver(
        &self,
        msg: &OutboxMessage,
        subject: &Subject,
        owner: &str,
        unanswered: &HashSet<String>,
    ) -> Result<Delivery, DbError> {
        let mut delivery = Delivery {
            posted: 0,
            end: End::Retired,
        };
        for name in self.names_of(msg, subject).await? {
            if !unanswered.is_empty() {
                let connection = self.forge.connection_of(&name.of.repo).await;
                if connection.is_some_and(|c| unanswered.contains(&c)) {
                    delivery.end = End::NotSent;
                    break;
                }
            }
            delivery.end = self
                .post_until_current(msg, &name, owner, &mut delivery.posted)
                .await?;
            if !matches!(delivery.end, End::Retired) {
                break;
            }
        }
        Ok(delivery)
    }

    /// Post what stands under `name` until a read of that name after the post
    /// finds it as posted, adding to `posted` for each.
    async fn post_until_current(
        &self,
        msg: &OutboxMessage,
        name: &StatusName,
        owner: &str,
        posted: &mut usize,
    ) -> Result<End, DbError> {
        let mut standing = self.standing(name).await?;
        for _ in 0..POSTS_PER_DELIVERY {
            let Some(at) = standing else {
                return Ok(End::Retired);
            };
            let Some((repo, commit, status)) = self.post(&at).await? else {
                return Ok(End::Retired);
            };
            if *posted > 0 {
                // Whoever has the message now: the post before this one may
                // have covered a newer status, so it is corrected here.
                self.db
                    .renew_outbox_claim(msg.id, owner, POST_CLAIM_MS)
                    .await?;
            }
            (self.progress)();
            let sent = tokio::time::Instant::now();
            let answer =
                tokio::time::timeout(POST_TIMEOUT, self.forge.set_status(&repo, &commit, status))
                    .await
                    .unwrap_or_else(|_| {
                        Err(ForgeError::Api(format!(
                            "no answer within {} s",
                            POST_TIMEOUT.as_secs()
                        )))
                    });
            if let Err(error) = answer {
                return Ok(End::Failed(FailedPost {
                    repo,
                    sha: commit.sha,
                    error,
                    after: sent.elapsed(),
                }));
            }
            *posted += 1;
            standing = self.standing(name).await?;
            if standing
                .as_ref()
                .is_some_and(|now| at.says_the_same_as(now))
            {
                return Ok(End::Retired);
            }
        }
        Ok(End::StillChanging)
    }

    /// The names whose status `subject` may change, the plain one first. None
    /// for a malformed message, and for a Run with no forge trigger (API,
    /// manual).
    async fn names_of(
        &self,
        msg: &OutboxMessage,
        subject: &Subject,
    ) -> Result<Vec<StatusName>, DbError> {
        let lane = match subject {
            Subject::Lane(lane) => Some(lane),
            Subject::Run | Subject::Refusal(_) => None,
            Subject::Malformed => return Ok(Vec::new()),
        };
        let of = if let Subject::Refusal(_) = subject {
            Refusal::of(msg).as_ref().map(Named::refusal)
        } else {
            let pipeline = self.db.run_pipeline(&msg.run).await?;
            let run = NamedRun::read(self.db, &msg.run, pipeline).await?;
            run.as_ref().map(Named::run)
        };
        let Some(of) = of else {
            return Ok(Vec::new());
        };
        let kinds: &[NameKind] = match of.fork_code {
            true => &[NameKind::Plain, NameKind::Fork],
            false => &[NameKind::Plain],
        };
        Ok(kinds
            .iter()
            .map(|&kind| StatusName {
                of: of.clone(),
                lane: lane.cloned(),
                kind,
            })
            .collect())
    }

    /// What stands under `name`: the refusal or the status of the Run that owns
    /// it, or `None` when neither does ([`NameKind`]). The owner is the newest
    /// claim among those of the name's code, for a Check lane among the Runs
    /// that have the lane. A Run a redelivery replaced has no claim (ADR-0083
    /// §4): a message it left posts what another Run of the name says, or
    /// nothing.
    async fn standing(&self, name: &StatusName) -> Result<Option<Standing>, DbError> {
        let StatusName { of, lane, kind } = name;
        let (lane, kind) = (lane.as_deref(), *kind);
        let mut own = Contenders::default();
        let mut fork = Contenders::default();
        // Before the Runs: a Run that takes the name from a refusal read here
        // is then read too.
        let refusals = self
            .db
            .newest_refusal_statuses(of.commit(), &of.plain)
            .await?;
        for refusal in refusals.iter().filter_map(Refusal::of) {
            let of_its_code = if refusal.fork_code {
                &mut fork
            } else {
                &mut own
            };
            of_its_code.any = true;
            of_its_code.refusal = lane.is_none().then_some(refusal);
        }
        let mut after: Option<StatusClaim> = None;
        loop {
            let page = self
                .db
                .status_claims(&of.run, of.commit(), after.as_ref(), CLAIMS_PAGE)
                .await?;
            for claim in &page {
                let Some(owner) = of.named_alike(self.db, claim).await? else {
                    continue;
                };
                let of_its_code = if owner.fork_code { &mut fork } else { &mut own };
                of_its_code.any = true;
                of_its_code.refusal_before(Some(claim.at), kind);
                if of_its_code.newest.is_none() {
                    let status = self.own_status(&owner.run, lane).await?;
                    of_its_code.newest = status.map(|status| {
                        Standing::Owned(Box::new(OwnerStatus {
                            owner,
                            kind,
                            status,
                        }))
                    });
                }
                match kind {
                    NameKind::Plain if own.newest.is_some() => return Ok(own.newest),
                    NameKind::Fork if own.any && fork.newest.is_some() => return Ok(fork.newest),
                    _ => {}
                }
            }
            if page.len() < CLAIMS_PAGE as usize {
                own.refusal_before(None, kind);
                fork.refusal_before(None, kind);
                return Ok(match kind {
                    NameKind::Plain if own.any => own.newest,
                    NameKind::Fork if !own.any => None,
                    _ => fork.newest,
                });
            }
            after = page.last().cloned();
        }
    }

    /// The status of `run`, or of its Check lane `lane`: `None` when it has no
    /// such lane. The guard is read before the Steps, so a Rerun in between
    /// shows in the next read of the guard.
    async fn own_status(
        &self,
        run: &RunId,
        lane: Option<&str>,
    ) -> Result<Option<OwnStatus>, DbError> {
        let Some(guard) = self.db.run_guard(run).await? else {
            return Ok(None);
        };
        let Some(name) = lane else {
            return Ok(Some(OwnStatus::Run(guard)));
        };
        let steps = self.db.steps_of_run(run).await?;
        let lane = scarab_engine::check_lanes(&steps, guard.status)
            .into_iter()
            .find(|l| l.name == name);
        Ok(lane.map(|lane| OwnStatus::Lane { guard, lane, steps }))
    }

    /// The post that says `at`, or `None` when there is nothing to post: a lane
    /// of a Run stamped with no pipeline name.
    async fn post(&self, at: &Standing) -> Result<Option<Post>, DbError> {
        let OwnerStatus {
            owner,
            kind,
            status,
        } = match at {
            Standing::Refused(refusal, kind) => {
                return Ok(Some(refusal.post(*kind, self.public_url)))
            }
            Standing::Owned(owned) => &**owned,
        };
        let (db, run) = (self.db, &owner.run);
        let (lane, state, description) = match status {
            OwnStatus::Run(guard) => (
                None,
                run_status_to_forge(guard.status),
                run_status_description(db, self.identities, run, guard.status).await?,
            ),
            OwnStatus::Lane { lane, steps, .. } => (
                Some(lane.name.as_str()),
                lane_verdict_to_forge(lane.verdict),
                check_lane_description(db, run, steps, lane).await?,
            ),
        };
        let Some(context) = owner.context(lane, *kind) else {
            return Ok(None);
        };
        let status = scarab_forge::Status {
            context,
            state,
            target_url: run_page_url(self.public_url, &owner.repo, run),
            description,
        };
        let commit = scarab_forge::Commit {
            sha: owner.sha.clone(),
            message: String::new(),
        };
        Ok(Some((owner.repo.clone(), commit, status)))
    }
}

/// One commit status, and the repository and commit it goes to.
type Post = (
    scarab_forge::RepoRef,
    scarab_forge::Commit,
    scarab_forge::Status,
);

/// Write the messages that tell the forge each Check lane of the Run whose
/// status `msg` reports ([`check_lane_messages`]). The guard is read before
/// the steps, as those messages need. One already written adds nothing.
///
/// [`check_lane_messages`]: scarab_engine::check_lane_messages
async fn tell_check_lanes(db: &dyn Db, msg: &OutboxMessage) -> Result<(), DbError> {
    let Some(guard) = db.run_guard(&msg.run).await? else {
        return Ok(());
    };
    let lanes = scarab_engine::check_lanes(&db.steps_of_run(&msg.run).await?, guard.status);
    for told in scarab_engine::check_lane_messages(&msg.run, &guard, &lanes, msg.at) {
        db.enqueue_outbox(&told).await?;
    }
    Ok(())
}

/// What a lane's status says: which Steps failed it, or for a lane that
/// succeeded what [`succeeded_description`] says of the lane's own Steps.
async fn check_lane_description(
    db: &dyn Db,
    run: &RunId,
    steps: &[StepRun],
    lane: &CheckLane,
) -> Result<Option<String>, DbError> {
    let names = |ids: &[scarab_engine::StepId]| {
        let ids: Vec<&str> = ids.iter().map(|s| s.0.as_str()).collect();
        plain_text(&ids.join(", "))
    };
    match lane.verdict {
        LaneVerdict::Succeeded => {
            let skipped: Vec<&StepRun> = steps
                .iter()
                .filter(|s| s.status == StepStatus::Skipped)
                .filter(|s| s.check_lane.as_deref() == Some(lane.name.as_str()))
                .collect();
            // Read only when a Step could be skipped: the journal is longer.
            let by_condition = if skipped.is_empty() {
                0
            } else {
                scarab_engine::skipped_by_condition_cascade(&db.events(run).await?, steps)
                    .iter()
                    .filter(|id| skipped.iter().any(|s| &s.step == *id))
                    .count()
            };
            Ok(succeeded_description(
                lane.allowed_failures.len(),
                by_condition,
            ))
        }
        LaneVerdict::Failed => {
            let mut parts = Vec::new();
            if !lane.failed.is_empty() {
                parts.push(format!("Failed: {}", names(&lane.failed)));
            }
            if !lane.not_run.is_empty() {
                parts.push(format!(
                    "Not run, a step before failed: {}",
                    names(&lane.not_run)
                ));
            }
            Ok(Some(scarab_forge::cap_status_description(
                &parts.join(". "),
            )))
        }
        LaneVerdict::Pending | LaneVerdict::Cancelled => Ok(None),
    }
}

/// The description a Run's status carries, read when the post is made: for
/// a `Succeeded` Run with allowed failures, how many (ADR-0088; the
/// commit-status API has no neutral state, so the count is how the forge
/// shows them); for a `Failed` Run whose every failed step is a gate someone
/// rejected, who and why. `None` otherwise.
async fn run_status_description(
    db: &dyn Db,
    identities: &dyn scarab_identity::IdentityStore,
    run: &RunId,
    to: RunStatus,
) -> Result<Option<String>, DbError> {
    match to {
        RunStatus::Succeeded => {
            let steps = db.steps_of_run(run).await?;
            let allowed = scarab_engine::allowed_failures(&steps).len();
            // Read only when a Step could be skipped: the journal is longer.
            let by_condition = if steps.iter().any(|s| s.status == StepStatus::Skipped) {
                scarab_engine::skipped_by_condition_cascade(&db.events(run).await?, &steps).len()
            } else {
                0
            };
            Ok(succeeded_description(allowed, by_condition))
        }
        RunStatus::Failed => rejected_description(db, identities, run).await,
        _ => Ok(None),
    }
}

/// "Rejected by amy: the change window is closed" for a failed Run whose
/// every failed step is a gate someone rejected (ticket dfafd96). The person
/// by handle, an agent acting for one by that person's handle, an external
/// gate's token as "an external check". The reason on one line, the whole
/// capped to what a forge accepts. `None` for any other failed Run: an
/// expired gate, or a rejection beside a step that failed on its own.
async fn rejected_description(
    db: &dyn Db,
    identities: &dyn scarab_identity::IdentityStore,
    run: &RunId,
) -> Result<Option<String>, DbError> {
    let steps = db.steps_of_run(run).await?;
    let events = db.events(run).await?;
    let Some(stop) = scarab_engine::gate_stop_of(&steps, &events).filter(|s| s.rejected_run())
    else {
        return Ok(None);
    };
    let by = stop.verdict.by.as_deref().unwrap_or_default();
    // The status is public. A Principal that cannot be named posts no name:
    // the handle lookup falls back to the id itself, which is not for a forge.
    let who = if by.starts_with("external:") {
        Some("an external check".to_string())
    } else {
        let handle = crate::base::people::People::lookup(Some(identities), [by])
            .await
            .handle(by);
        (handle != by).then(|| plain_text(&handle))
    };
    let reason = stop
        .verdict
        .reason
        .as_deref()
        .map(plain_text)
        .unwrap_or_default();
    let text = match (who.as_deref().filter(|w| !w.is_empty()), reason.is_empty()) {
        (Some(who), true) => format!("Rejected by {who}"),
        (Some(who), false) => format!("Rejected by {who}: {reason}"),
        (None, true) => "Rejected".to_string(),
        (None, false) => format!("Rejected: {reason}"),
    };
    Ok(Some(scarab_forge::cap_status_description(&text)))
}

/// `text` on one line, with no control characters and none of the
/// bidirectional formatting characters that reorder what follows them
/// (U+200E, U+200F, U+202A to U+202E, U+2066 to U+2069). Whitespace runs,
/// newlines included, become one space first, so `a\nb` reads `a b`. A
/// reason is typed by a person and shown on the forge's commit page.
fn plain_text(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

/// "Succeeded, N allowed failures, M skipped by condition", each part only
/// when its count is not zero, or `None` when both are. The Steps a
/// `skip_when` skipped and the Steps skipped behind them (ADR-0094 §8) are
/// counted, as the `on: upstream` event lists them, so a green Run that
/// skipped its deploy does not read as one that deployed.
fn succeeded_description(allowed: usize, skipped_by_condition: usize) -> Option<String> {
    let mut parts = vec!["Succeeded".to_string()];
    match allowed {
        0 => {}
        1 => parts.push("1 allowed failure".to_string()),
        n => parts.push(format!("{n} allowed failures")),
    }
    if skipped_by_condition > 0 {
        parts.push(format!("{skipped_by_condition} skipped by condition"));
    }
    if parts.len() == 1 {
        return None;
    }
    Some(scarab_forge::cap_status_description(&parts.join(", ")))
}

/// The web UI's page for `run` of `repo`: `/<org>/<repo>/runs/<id>`. The UI
/// has no `/runs/<id>` route: that path matched its `/:org/:repo` route and
/// opened an empty repository view for an org named `runs`. A Run triggered
/// from a forge belongs to the Scarab org named for the repository's owner,
/// so the owner and name are the page's org and repo.
fn run_page_url(public_url: &str, repo: &scarab_forge::RepoRef, run: &RunId) -> String {
    format!(
        "{}/{}/{}/runs/{}",
        public_url.trim_end_matches('/'),
        scarab_pipeline::url_path_segment(&repo.owner),
        scarab_pipeline::url_path_segment(&repo.name),
        scarab_pipeline::url_path_segment(&run.0)
    )
}

/// The commit-status context a Run posts under: `scarab/<pipeline>`, one per
/// pipeline, so two pipelines on one commit do not overwrite each other's
/// status. `<pipeline>` is the Run's pipeline name (its `name:`, else the
/// file name). A Run with no stamped name posts under `scarab`. A Check
/// lane posts under `scarab/<pipeline>/<lane>`: its caller passes
/// `<pipeline>/<lane>` as the name.
///
/// A Run whose chain started from a tag or a release (`origin`,
/// [`origin_kind`]) posts under `scarab/<pipeline> (tag)` or
/// `scarab/<pipeline> (release)`: anyone who can push a tag can point it at
/// any commit, a pull request's head included, so its Run must never set
/// or overwrite the status a branch protection rule requires of that
/// pipeline's push and pull request Runs. A fork's Run beside one of the
/// repository's own code adds ` (fork)` to all of this
/// ([`NamedRun::context`]).
fn status_context(pipeline: Option<&str>, origin: &str) -> String {
    let origin = StatusOrigin::of_kind(origin);
    let base = match pipeline.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) => format!("scarab/{p}"),
        None => "scarab".into(),
    };
    match origin.suffix() {
        Some(suffix) => format!("{base} ({suffix})"),
        None => base,
    }
}

/// What a Run's chain started from, as far as its commit status cares.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusOrigin {
    /// A tag push.
    Tag,
    /// A published release.
    Release,
    /// Anything else: a branch, a pull request, a manual or API start.
    Branch,
}

impl StatusOrigin {
    fn of_kind(kind: &str) -> Self {
        match kind {
            "tag" => Self::Tag,
            "release" => Self::Release,
            _ => Self::Branch,
        }
    }

    /// The word after the pipeline in the status context; none for the
    /// context a branch or pull request Run posts under.
    fn suffix(self) -> Option<&'static str> {
        match self {
            Self::Tag => Some("tag"),
            Self::Release => Some("release"),
            Self::Branch => None,
        }
    }
}

/// The trigger kind a recorded trigger's chain started from, for its
/// commit-status context ([`status_context`]): that of `root`, the chain's
/// root ([`trigger_chain_root`]). Without one, a follow-up on a `refs/tags/`
/// ref counts as a tag's, so a broken chain never moves its status onto the
/// push context.
fn origin_kind(trigger: &serde_json::Value, root: Option<&serde_json::Value>) -> String {
    let on_a_tag = || {
        trigger["ref"]
            .as_str()
            .is_some_and(|r| r.starts_with("refs/tags/"))
    };
    match root {
        None if on_a_tag() => "tag".to_string(),
        root => root.unwrap_or(trigger)["kind"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    }
}

/// Map a run's lifecycle status to a forge commit-status state (ADR-0010).
fn run_status_to_forge(s: RunStatus) -> scarab_forge::StatusState {
    use scarab_forge::StatusState;
    match s {
        RunStatus::Pending | RunStatus::Running | RunStatus::Suspended => StatusState::Pending,
        RunStatus::Succeeded => StatusState::Success,
        RunStatus::Failed | RunStatus::DeadLettered => StatusState::Failure,
        RunStatus::Cancelled => StatusState::Error,
    }
}

fn lane_verdict_to_forge(v: LaneVerdict) -> scarab_forge::StatusState {
    use scarab_forge::StatusState;
    match v {
        LaneVerdict::Pending => StatusState::Pending,
        LaneVerdict::Succeeded => StatusState::Success,
        LaneVerdict::Failed => StatusState::Failure,
        LaneVerdict::Cancelled => StatusState::Error,
    }
}
