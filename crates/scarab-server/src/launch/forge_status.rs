//! Commit statuses on the forge: the outbox drain that posts a Run's status,
//! its Check lanes' and a refusal's, and what each post says.

use scarab_engine::{
    CheckLane, CheckLaneChanged, Clock, Db, DbError, EventPayload, LaneVerdict, RunId, RunStatus,
    StepRun, StepStatus, Timestamp, CHECK_LANE_CHANGED, MAX_DELIVERY_ATTEMPTS, RUN_STATUS_CHANGED,
};

use crate::launch::origin::{origin_sha, run_id_for};

/// Outbox kind of the commit status for a pipeline refused on a forge
/// event: it did not compile, its `when:` could not be decided, a chain of
/// follow-ups refused it, or admission refused it. [`drain_forge_statuses`]
/// posts it beside the Runs' statuses, with the same retries and
/// dead-lettering.
pub const REFUSAL_STATUS: &str = "refusal_status";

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
/// does not keep that Run's status (git-bug e5089fd). An event with no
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
    let origin = status_origin(db, &event.context()["event"]).await;
    let Some(msg) = refusal_status_message(
        event,
        &origin,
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
/// commit to post on. `origin` is the trigger kind its chain started from
/// ([`status_origin`]), which picks the context ([`status_context`]).
pub(crate) fn refusal_status_message(
    event: &scarab_forge::Event,
    origin: &str,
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
    let context = status_context(Some(pipeline_name), origin);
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
        }),
        idempotency_key: format!("{REFUSAL_STATUS}:{key}"),
        at: now,
    })
}

/// Drain "run status changed" outbox notifications and post the matching commit
/// status back to the forge (ADR-0010, 0013). Exactly-once by the outbox: a
/// message is retired (`mark_dispatched`) only after a successful post; a post
/// that fails is left for redelivery (at-least-once, and `set_status` is
/// idempotent on the forge). Returns how many statuses were posted.
///
/// It posts the [`REFUSAL_STATUS`] messages the same way: the `failure` on a
/// commit whose pipeline the event did not start (it did not compile, or was
/// refused). A refusal posts the default context only: no Run started, so
/// a Check lane a branch protection rule requires stays absent, which keeps
/// the merge blocked.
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
    let mut posted = 0;
    for msg in msgs {
        let post = match msg.kind.as_str() {
            REFUSAL_STATUS => refusal_status_post(&msg, public_url),
            CHECK_LANE_CHANGED => check_lane_post(db, &msg, public_url).await?,
            _ => run_status_post(db, identities, &msg, public_url).await?,
        };
        // Nothing to post (no forge trigger, a superseded or malformed
        // message): retire it.
        let Some((repo, commit, status)) = post else {
            db.mark_dispatched(msg.id).await?;
            continue;
        };
        // Post the status. A failed post stays on the outbox for redelivery
        // (at-least-once; set_status is idempotent on the forge) but is no
        // longer SILENT: log it, count the failed delivery, and dead-letter the
        // MESSAGE after MAX_DELIVERY_ATTEMPTS so a permanently-rejected post —
        // e.g. HTTP 403 "Resource not accessible by integration" when the App
        // lacks statuses:write — surfaces instead of retrying forever. Mirrors
        // scheduler::reconcile poison handling (ADR-0047), but never dead-letters
        // the run: the run's verdict is independent of the forge accepting it.
        match forge.set_status(&repo, &commit, status).await {
            Ok(()) => {
                db.mark_dispatched(msg.id).await?;
                posted += 1;
            }
            Err(e) => {
                let failures = db.record_outbox_failure(msg.id).await?;
                crate::base::metrics::record_forge_status_failure();
                tracing::warn!(
                    run = %msg.run.0,
                    kind = %msg.kind,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    sha = %commit.sha,
                    failures,
                    error = %e,
                    "forge set_status failed; left on outbox for redelivery"
                );
                if failures >= MAX_DELIVERY_ATTEMPTS {
                    db.dead_letter_outbox(msg.id).await?;
                    crate::base::metrics::record_forge_status_dead_lettered();
                    tracing::error!(
                        run = %msg.run.0,
                        kind = %msg.kind,
                        repo = %format!("{}/{}", repo.owner, repo.name),
                        sha = %commit.sha,
                        failures,
                        error = %e,
                        "forge set_status dead-lettered as poison — status will NOT be \
                         posted; check the forge App's statuses:write permission"
                    );
                }
            }
        }
    }
    Ok(posted)
}

/// Write the messages that tell the forge each Check lane of the Run whose
/// status `msg` reports ([`check_lane_messages`]). The guard is read before
/// the steps, as those messages need. One already written adds nothing.
///
/// [`check_lane_messages`]: scarab_engine::check_lane_messages
async fn tell_check_lanes(db: &dyn Db, msg: &scarab_engine::OutboxMessage) -> Result<(), DbError> {
    let Some(guard) = db.run_guard(&msg.run).await? else {
        return Ok(());
    };
    let lanes = scarab_engine::check_lanes(&db.steps_of_run(&msg.run).await?, guard.status);
    for told in scarab_engine::check_lane_messages(&msg.run, &guard, &lanes, msg.at) {
        db.enqueue_outbox(&told).await?;
    }
    Ok(())
}

/// The status a [`CHECK_LANE_CHANGED`] message posts, or `None` when it
/// posts nothing: a Run with no forge trigger, one stamped with no pipeline
/// name (its lanes have no context of their own), a malformed payload, or a
/// post a newer verdict superseded. It is superseded when
///
/// - a redelivery replaced the Run, whose posts are then older than every
///   post of its replacement;
/// - the Run was reopened or intervened on since: the lane's posts of the
///   new round own the context; or
/// - the lane has another verdict by now, for which its own message exists:
///   `pending` redelivered after the lane settled.
async fn check_lane_post(
    db: &dyn Db,
    msg: &scarab_engine::OutboxMessage,
    public_url: &str,
) -> Result<
    Option<(
        scarab_forge::RepoRef,
        scarab_forge::Commit,
        scarab_forge::Status,
    )>,
    DbError,
> {
    let Ok(changed) = serde_json::from_value::<CheckLaneChanged>(msg.payload.clone()) else {
        return Ok(None); // malformed payload → drop, don't loop
    };
    let Some((repo, sha, trigger)) = run_forge_coords(db, &msg.run).await? else {
        return Ok(None);
    };
    let Some(pipeline) = db
        .run_pipeline(&msg.run)
        .await?
        .filter(|p| !p.trim().is_empty())
    else {
        return Ok(None);
    };
    if run_replaced(db, &msg.run).await? {
        return Ok(None);
    }
    let Some(guard) = db.run_guard(&msg.run).await? else {
        return Ok(None);
    };
    if changed.is_before(&guard) {
        return Ok(None);
    }
    let steps = db.steps_of_run(&msg.run).await?;
    let Some(lane) = scarab_engine::check_lanes(&steps, guard.status)
        .into_iter()
        .find(|l| l.name == changed.lane && l.verdict == changed.to)
    else {
        return Ok(None);
    };
    let status = scarab_forge::Status {
        context: status_context(
            Some(&format!("{}/{}", pipeline.trim(), lane.name)),
            &status_origin(db, &trigger).await,
        ),
        state: match lane.verdict {
            LaneVerdict::Pending => scarab_forge::StatusState::Pending,
            LaneVerdict::Succeeded => scarab_forge::StatusState::Success,
            LaneVerdict::Failed => scarab_forge::StatusState::Failure,
            LaneVerdict::Cancelled => scarab_forge::StatusState::Error,
        },
        target_url: run_page_url(public_url, &repo, &msg.run),
        description: check_lane_description(db, &msg.run, &steps, &lane).await?,
    };
    let commit = scarab_forge::Commit {
        sha,
        message: String::new(),
    };
    Ok(Some((repo, commit, status)))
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

/// The status a [`RUN_STATUS_CHANGED`] message posts, or `None` when it
/// posts nothing: a Run with no forge trigger (API, manual), a malformed
/// payload, or a post a newer verdict superseded.
async fn run_status_post(
    db: &dyn Db,
    identities: &dyn scarab_identity::IdentityStore,
    msg: &scarab_engine::OutboxMessage,
    public_url: &str,
) -> Result<
    Option<(
        scarab_forge::RepoRef,
        scarab_forge::Commit,
        scarab_forge::Status,
    )>,
    DbError,
> {
    let Some((repo, sha, trigger)) = run_forge_coords(db, &msg.run).await? else {
        return Ok(None);
    };
    let to = msg
        .payload
        .get("to")
        .and_then(|v| serde_json::from_value::<RunStatus>(v.clone()).ok());
    let Some(to) = to else {
        return Ok(None); // malformed payload → drop, don't loop
    };
    // A superseded post is retired unposted (red team R2-E5): delivery
    // is at-least-once, so a post that failed and is redelivered after
    // its lease can land AFTER a newer verdict and leave the forge on the
    // old one — a green rerun's required check stuck red. A post with no
    // generation (written before it was carried) cannot be ordered, and
    // is posted as before.
    if let Some(generation) = msg.payload.get("generation").and_then(|g| g.as_u64()) {
        if status_post_superseded(db, &msg.run, generation, to).await? {
            return Ok(None);
        }
    }
    let status = scarab_forge::Status {
        context: status_context(
            db.run_pipeline(&msg.run).await?.as_deref(),
            &status_origin(db, &trigger).await,
        ),
        state: run_status_to_forge(to),
        target_url: run_page_url(public_url, &repo, &msg.run),
        description: run_status_description(db, identities, &msg.run, to).await?,
    };
    let commit = scarab_forge::Commit {
        sha,
        message: String::new(),
    };
    Ok(Some((repo, commit, status)))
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

/// The `failure` status a [`REFUSAL_STATUS`] message posts
/// ([`enqueue_refusal_status`]), or `None` for a malformed payload.
fn refusal_status_post(
    msg: &scarab_engine::OutboxMessage,
    public_url: &str,
) -> Option<(
    scarab_forge::RepoRef,
    scarab_forge::Commit,
    scarab_forge::Status,
)> {
    let p = &msg.payload;
    let field = |v: &serde_json::Value| v.as_str().map(str::to_string);
    let repo = scarab_forge::RepoRef {
        owner: field(&p["repo"]["owner"])?,
        name: field(&p["repo"]["name"])?,
    };
    let commit = scarab_forge::Commit {
        sha: field(&p["sha"])?,
        message: String::new(),
    };
    let status = scarab_forge::Status {
        context: field(&p["context"])?,
        state: scarab_forge::StatusState::Failure,
        target_url: format!(
            "{}{}",
            public_url.trim_end_matches('/'),
            field(&p["target_path"])?
        ),
        description: field(&p["description"]),
    };
    Some((repo, commit, status))
}

/// Whether a `to` post of `run` from reopen generation `generation` is
/// superseded by a newer verdict the forge already has (red team R2-E5):
///
/// - it is from an older generation than the run's current one — the run
///   was reopened since, and the newer generation's posts own the forge; or
/// - it is a non-terminal post of the current generation and the run has
///   settled in it: a run goes non-terminal → terminal once per generation,
///   so the terminal post is the newer word. This holds whatever state the
///   terminal post's delivery is in. Asking whether the terminal post is
///   still pending is check-then-act across replicas: replica A can have
///   the forge accept the terminal post and not yet mark it dispatched
///   while replica B sees it pending and posts `pending` after it (red team
///   F9), leaving a settled Run's check pending for good; or
/// - a redelivery replaced the run (ADR-0083 §4): a `failure` post still on
///   the outbox would otherwise land after its replacement's `success`.
async fn status_post_superseded(
    db: &dyn Db,
    run: &RunId,
    generation: u64,
    to: RunStatus,
) -> Result<bool, DbError> {
    if run_replaced(db, run).await? {
        return Ok(true);
    }
    let current = db.run_reopen_generation(run).await?;
    if generation < current {
        return Ok(true);
    }
    if to.is_terminal() || generation != current {
        return Ok(false);
    }
    Ok(db
        .run_status(run)
        .await?
        .is_some_and(|settled| settled.is_terminal()))
}

/// Whether a redelivery replaced `run` (ADR-0083 §4): its posts are older
/// than every post of its replacement, which was created after it.
async fn run_replaced(db: &dyn Db, run: &RunId) -> Result<bool, DbError> {
    Ok(db
        .run_creation_state(run)
        .await?
        .is_some_and(|s| s.replaced_by.is_some()))
}

/// The commit-status context a Run posts under: `scarab/<pipeline>`, one per
/// pipeline, so two pipelines on one commit do not overwrite each other's
/// status. `<pipeline>` is the Run's pipeline name (its `name:`, else the
/// file name). A Run with no stamped name posts under `scarab`. A Check
/// lane posts under `scarab/<pipeline>/<lane>`: its caller passes
/// `<pipeline>/<lane>` as the name.
///
/// A Run whose chain started from a tag or a release (`origin`,
/// [`status_origin`]) posts under `scarab/<pipeline> (tag)` or
/// `scarab/<pipeline> (release)`: anyone who can push a tag can point it at
/// any commit, a pull request's head included, so its Run must never set
/// or overwrite the status a branch protection rule requires of that
/// pipeline's push and pull request Runs.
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
/// commit-status context ([`status_context`]): the trigger's own kind, or
/// for a follow-up its chain root's ([`trigger_chain_root`]). When the chain
/// cannot be read, a follow-up on a `refs/tags/` ref counts as a tag's, so
/// a read failure never moves its status onto the push context.
///
/// [`trigger_chain_root`]: crate::base::run_facts::trigger_chain_root
async fn status_origin(db: &dyn Db, trigger: &serde_json::Value) -> String {
    let kind = trigger["kind"].as_str().unwrap_or_default();
    if kind != "upstream" {
        return kind.to_string();
    }
    match crate::base::run_facts::trigger_chain_root(db, trigger).await {
        Ok(Some(root)) => root["kind"].as_str().unwrap_or_default().to_string(),
        Ok(None) | Err(_)
            if trigger["ref"]
                .as_str()
                .is_some_and(|r| r.starts_with("refs/tags/")) =>
        {
            "tag".to_string()
        }
        _ => kind.to_string(),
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

/// Recover a run's `(repo, sha)` and its trigger from the normalized trigger
/// recorded on its event log (persisted by [`persist_run_from_ir`]).
async fn run_forge_coords(
    db: &dyn Db,
    run: &RunId,
) -> Result<Option<(scarab_forge::RepoRef, String, serde_json::Value)>, DbError> {
    for e in db.events(run).await? {
        if let EventPayload::Raw(v) = &e.kind {
            let ev = &v["trigger"]["event"];
            if let (Some(owner), Some(name), Some(sha)) = (
                ev["repo"]["owner"].as_str(),
                ev["repo"]["name"].as_str(),
                ev["sha"].as_str(),
            ) {
                return Ok(Some((
                    scarab_forge::RepoRef {
                        owner: owner.to_string(),
                        name: name.to_string(),
                    },
                    sha.to_string(),
                    ev.clone(),
                )));
            }
        }
    }
    Ok(None)
}
