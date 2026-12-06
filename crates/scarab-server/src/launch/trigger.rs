//! Runs started by a forge event: which pipelines of the event's commit
//! trigger, what each delivery records (a Run, a refusal, a quiet outcome),
//! and the follow-up events a finished Run sends.

use scarab_engine::{
    Clock, Db, DbError, EventKind, EventPayload, RunId, RunStatus, Timestamp, EVENT_VERSION,
};
use serde::{Deserialize, Serialize};

use crate::launch::admission::{
    admission_refusal_record, admission_refusal_status, admit_and_create_run, compile_errors,
    installed_libraries, prefetch_libs_and_compile, record_path_filter_note, record_refusal,
    refused_run_row, CompileErrorDto,
};
use crate::launch::forge_status::{enqueue_refusal_status, refusal_status_message, status_sha};
use crate::launch::governance::{
    admission_refusal_message, Admission, AdmissionPorts, AdmissionRefusal,
};
use crate::launch::origin::{
    bare_pipeline_name, cap_pipeline_name, config_ref, origin_sha, pull_request_paths, push_paths,
    read_event_pipelines, repo_page_path, run_id_for, run_pipeline_name, TriggerError,
};
use crate::launch::persist::PipelineRead;

/// Record on `run` the files among `files` whose `on: upstream:` follows
/// the pipeline `name`, so its `run_finished` reads only those (none: no
/// forge read at all). Best effort: without the record, the follow-up
/// drain reads `.scarab/` at the Run's commit itself.
async fn record_followups(
    db: &dyn Db,
    run: &RunId,
    name: &str,
    files: &[(String, String)],
    at: Timestamp,
) {
    let paths: Vec<&str> = files
        .iter()
        .filter(|(_, yaml)| {
            scarab_pipeline::upstream_pipeline_of(yaml).map(|p| cap_pipeline_name(&p))
                == Some(name.to_string())
        })
        .map(|(path, _)| path.as_str())
        .collect();
    let recorded = db
        .append_event(&EventKind {
            version: EVENT_VERSION,
            run: run.clone(),
            kind: EventPayload::Raw(serde_json::json!({ "followups": paths })),
            at,
        })
        .await;
    if let Err(e) = recorded {
        tracing::warn!(run = %run.0, error = %e, "recording a Run's follow-ups failed");
    }
}

/// "Commit a file, done" (ADR-0010): on a normalized `event`, discover every
/// pipeline under `.scarab/` at the triggering ref, compile each, and durably
/// create a Run for each whose `on:` matches this event. Returns the new run ids
/// (empty when there is no config, or no pipeline's trigger matches).
///
/// Pipelines are evaluated independently and in a deterministic (path-sorted)
/// order. Every file is compiled before any Run is created: a file that
/// fails to compile fails the whole trigger and nothing runs (a broken
/// pipeline is a submit-time error, ADR-0009), and the check of every
/// pipeline the event would have started fails on the commit. A pipeline
/// whose `when:` cannot be decided, or that admission
/// **refuses** (a disallowed ref, an unknown Environment, an ineligible
/// Project — ADR-0037, ADR-0071), is skipped on its own and never aborts the
/// delivery: the other pipelines still run.
///
/// `ports` are the stores admission reads ([`AdmissionPorts`]).
///
/// The run ids only; [`trigger_runs_from_event`] also reports the
/// pipelines the Environment or a Policy refused.
pub async fn trigger_run_from_event(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
) -> Result<Vec<RunId>, TriggerError> {
    Ok(trigger_runs_from_event(forge, db, clock, ports, event)
        .await?
        .runs)
}

/// A pipeline a delivery did not run because its Environment does not exist
/// in the Org or does not admit this Project (ADR-0071 §2, §10), or because a
/// `run.create` Policy denied it (ADR-0075). Reported in the webhook delivery
/// body: for a pipeline whose name the ADR-0071 migration could never see (it
/// had never run), this is the only place the refusal surfaces besides the
/// server log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefusedPipeline {
    /// The pipeline file, e.g. `.scarab/deploy.yaml`.
    pub pipeline: String,
    /// The Environment it named; absent for a Policy refusal of a Pipeline
    /// that names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// What is missing and who can fix it, or what the Policies denied.
    pub reason: String,
    /// The recorded PolicyDecision, in the org's decision log, for a Policy
    /// refusal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    /// Each Policy deny message, naming its Policy, for a Policy refusal.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<String>,
}

/// What one delivery did: the Runs it created and the pipelines refused (by
/// an Environment, a Policy, or a `when:` that could not be decided). A
/// `RefNotAllowed` skip is not listed — a
/// branch-scoped Environment ignoring other branches is the rule working.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriggerOutcome {
    pub runs: Vec<RunId>,
    pub refused: Vec<RefusedPipeline>,
    /// What earlier tries of the same webhook delivery decided (ADR-0083 §3).
    pub earlier: Vec<EarlierOutcome>,
    /// The Pipeline files left undecided for a redelivery: not read, or
    /// their decision not recorded.
    pub undecided: Vec<String>,
    /// The Pipeline files this try decided without a Run or a listed
    /// refusal: no match, every Step excluded, a ref not allowed, not run.
    pub not_run: Vec<String>,
    /// A Pipeline whose Run another try is still creating (ADR-0083 §4).
    pub busy: bool,
    /// On the webhook path, the compile error that stopped the delivery
    /// (ADR-0009): found by this try or recorded by an earlier one.
    pub compile_error: Option<String>,
}

/// A Pipeline an earlier try of the same webhook delivery decided, as the
/// answer lists it under `earlier` (ADR-0083 §3): its Run, its refusal's
/// reason kind, or why it was not run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EarlierOutcome {
    pub pipeline: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not_run: Option<String>,
}

/// [`trigger_run_from_event`], also reporting every pipeline refused as
/// `UnknownEnvironment` / `NotEligible` or by a Policy.
pub async fn trigger_runs_from_event(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
) -> Result<TriggerOutcome, TriggerError> {
    // A cron fire starts one named Pipeline through the scheduler's own
    // path (`schedules::fire`), never every Pipeline that declares `cron`.
    if matches!(event, scarab_forge::Event::Cron { .. }) {
        return Ok(TriggerOutcome::default());
    }
    let read = read_event_pipelines(forge, event, &config_ref(event)).await?;
    trigger_runs_from_files(
        forge,
        db,
        clock,
        ports,
        event,
        &read.files,
        read.complete,
        None,
    )
    .await
}

/// A try of a webhook delivery as Run creation sees it (ADR-0083): the key
/// its outcomes are recorded under, the commit it reads `.scarab/` at, and
/// the head a later try checks.
pub(crate) struct DeliveryRun {
    pub(crate) connection_id: String,
    pub(crate) delivery_id: String,
    pub(crate) forge: scarab_forge::ForgeKind,
    /// This try inserted the delivery row (§5: it behaves as today).
    pub(crate) first: bool,
    /// When the delivery arrived.
    pub(crate) at: Timestamp,
    /// The head a later try checks; `None` when the rule does not apply.
    pub(crate) head: Option<DeliveryHead>,
    /// The commit `.scarab/` and its libraries are read at.
    pub(crate) read_ref: String,
    /// `read_ref` when it is a commit the first try pinned; `None` when this
    /// try reads at a symbolic ref.
    pub(crate) read_sha: Option<String>,
    /// The Pipeline files this try could not read.
    pub(crate) unread: Vec<String>,
}

/// The ref or pull request a delivery is about, and its commit when the
/// delivery arrived (ADR-0083 §5).
pub(crate) struct DeliveryHead {
    pub(crate) scope: scarab_engine::HeadScope,
    pub(crate) sha: String,
    /// What a `not_head` status names: "`refs/heads/main`", "pull request #7".
    pub(crate) name: String,
}

impl DeliveryRun {
    fn key(&self, pipeline: &str) -> scarab_engine::DeliveryPipeline {
        scarab_engine::DeliveryPipeline {
            connection_id: self.connection_id.clone(),
            delivery_id: self.delivery_id.clone(),
            pipeline: pipeline.to_string(),
            forge: self.forge.as_str().to_string(),
        }
    }
}

/// What a recorded outcome means to a later try (ADR-0083 §4).
enum Revisit {
    /// Decided: skipped.
    Decided,
    /// Its Run is still being created, maybe by another try now.
    Busy,
    /// Its Run's creation never finished: this try replaces it.
    Replace(RunId),
}

/// [`Revisit`] for `recorded`. A Run older than the unfinished-creation
/// bound, or already ended, is ended `Failed` here (a compare-and-set from
/// `Pending`) before it is replaced.
async fn revisit(
    db: &dyn Db,
    recorded: &scarab_engine::DeliveryOutcome,
    now: Timestamp,
) -> Result<Revisit, DbError> {
    let (scarab_engine::DeliveryOutcomeKind::Run, Some(run)) =
        (recorded.outcome, recorded.run_id.as_ref())
    else {
        return Ok(Revisit::Decided);
    };
    let Some(state) = db.run_creation_state(run).await? else {
        return Ok(Revisit::Decided);
    };
    if !state.creating || state.replaced_by.is_some() {
        return Ok(Revisit::Decided);
    }
    if state.status == RunStatus::Pending {
        if now.0 - state.created_at.0 < scarab_engine::UNFINISHED_CREATION_BOUND_MS {
            return Ok(Revisit::Busy);
        }
        if let Err(e) = scarab_engine::fail_run_creation(
            db,
            run,
            scarab_engine::scheduler::UNFINISHED_CREATION_REASON.to_string(),
            now,
        )
        .await
        {
            // A conflict is the sweep, another try, or the stalled try
            // finishing it first: read it again.
            tracing::debug!(run = %run.0, error = %e, "ending an unfinished Run before its replacement");
            let again = db.run_creation_state(run).await?;
            match again {
                None => return Ok(Revisit::Decided),
                Some(s) if !s.creating || s.replaced_by.is_some() => return Ok(Revisit::Decided),
                // Not ended: the store would refuse the replacement, and the
                // Run would stay unfinished under a finished delivery. Left
                // for a later try, as one still being written is.
                Some(s) if s.status == RunStatus::Pending => return Ok(Revisit::Busy),
                Some(_) => {}
            }
        }
    }
    // The store checks again, under a row lock, that the Run has ended and
    // is not finished or replaced (ADR-0083 §4).
    Ok(Revisit::Replace(run.clone()))
}

/// What an outcome write of one Pipeline did.
pub(crate) enum Recorded {
    Written,
    /// Another try decided this Pipeline first.
    Claimed(Option<scarab_engine::DeliveryOutcome>),
    /// The write failed: the Pipeline is left undecided.
    Failed,
}

impl From<Result<scarab_engine::OutcomeWrite, DbError>> for Recorded {
    fn from(w: Result<scarab_engine::OutcomeWrite, DbError>) -> Self {
        match w {
            Ok(scarab_engine::OutcomeWrite::Written) => Recorded::Written,
            Ok(scarab_engine::OutcomeWrite::Claimed(o)) => Recorded::Claimed(o),
            Err(e) => {
                tracing::warn!(error = %e, "recording a webhook delivery outcome failed");
                Recorded::Failed
            }
        }
    }
}

impl TriggerOutcome {
    /// Note an outcome an earlier try recorded (ADR-0083 §3).
    fn note_earlier(&mut self, recorded: &scarab_engine::DeliveryOutcome) {
        use scarab_engine::DeliveryOutcomeKind as K;
        let entry = match recorded.outcome {
            K::Run => EarlierOutcome {
                pipeline: recorded.pipeline.clone(),
                run_id: recorded.run_id.as_ref().map(|r| r.0.clone()),
                refused: None,
                not_run: None,
            },
            K::Refused => EarlierOutcome {
                pipeline: recorded.pipeline.clone(),
                run_id: None,
                refused: Some(recorded.reason_kind.clone().unwrap_or_default()),
                not_run: None,
            },
            K::NotRun => EarlierOutcome {
                pipeline: recorded.pipeline.clone(),
                run_id: None,
                refused: None,
                not_run: Some(recorded.reason_kind.clone().unwrap_or_default()),
            },
            K::NoMatch | K::AllExcluded | K::RefNotAllowed => EarlierOutcome {
                pipeline: recorded.pipeline.clone(),
                run_id: None,
                refused: None,
                not_run: None,
            },
        };
        self.earlier.push(entry);
    }

    /// Settle one Pipeline after its outcome write: `refused` is listed when
    /// this try recorded it.
    fn settle(&mut self, path: &str, recorded: Recorded, refused: Option<RefusedPipeline>) {
        match recorded {
            Recorded::Written => match refused {
                Some(refused) => self.refused.push(refused),
                None => self.not_run.push(path.to_string()),
            },
            Recorded::Claimed(Some(o)) => self.note_earlier(&o),
            Recorded::Claimed(None) => self.earlier.push(EarlierOutcome {
                pipeline: path.to_string(),
                run_id: None,
                refused: None,
                not_run: None,
            }),
            Recorded::Failed => self.undecided.push(path.to_string()),
        }
    }
}

/// Record that this try decided `path` without a Run and without a refusal
/// (`no_match`, `all_excluded`, `ref_not_allowed`), on the webhook path. A
/// Pipeline whose recorded Run is being replaced is overwritten as `not_run`
/// with the kind as its reason instead: the first try matched it.
async fn record_quiet_outcome(
    db: &dyn Db,
    delivery: Option<&DeliveryRun>,
    path: &str,
    kind: scarab_engine::DeliveryOutcomeKind,
    replaces: Option<&RunId>,
    now: Timestamp,
) -> Recorded {
    let Some(d) = delivery else {
        return Recorded::Written;
    };
    match replaces {
        None => db
            .record_delivery_outcome(&d.key(path), kind, now)
            .await
            .into(),
        Some(old) => db
            .record_delivery_refusal(
                &d.key(path),
                &scarab_engine::DeliveryRefusal {
                    outcome: scarab_engine::DeliveryOutcomeKind::NotRun,
                    reason_kind: kind.as_str().to_string(),
                    refused: None,
                    status: None,
                    replaces: Some(old.clone()),
                    at: now,
                },
            )
            .await
            .into(),
    }
}

/// One Pipeline `event` did not run: its refused-Run row (`record`: reason
/// kind, message, errors) and its `failure` status (`status`: the
/// Pipeline's name, the text, the UI page).
struct PipelineRefusal<'a> {
    path: &'a str,
    outcome: scarab_engine::DeliveryOutcomeKind,
    reason_kind: &'a str,
    record: Option<(String, Vec<CompileErrorDto>)>,
    status: Option<(String, String, String)>,
    replaces: Option<RunId>,
}

/// Record a refusal. Off the webhook path, as before: the status is queued
/// and the refused row written, each best effort. On it (ADR-0083 §2): the
/// outcome, the refused row and the status in one transaction, once per
/// delivery and Pipeline.
async fn record_pipeline_refusal(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    delivery: Option<&DeliveryRun>,
    r: PipelineRefusal<'_>,
) -> Recorded {
    let Some(d) = delivery else {
        if let Some((name, description, target)) = &r.status {
            enqueue_refusal_status(db, clock, event, r.path, name, description, target).await;
        }
        if let Some((message, errors)) = r.record {
            record_refusal(db, clock, event, r.path, r.reason_kind, message, &errors).await;
        }
        return Recorded::Written;
    };
    let now = clock.now().await;
    let refused = r.record.and_then(|(message, errors)| {
        refused_run_row(event, r.path, r.reason_kind, message, &errors, now)
    });
    let status = r.status.as_ref().and_then(|(name, description, target)| {
        refusal_status_message(event, r.path, name, description, target, now)
    });
    db.record_delivery_refusal(
        &d.key(r.path),
        &scarab_engine::DeliveryRefusal {
            outcome: r.outcome,
            reason_kind: r.reason_kind.to_string(),
            refused,
            status,
            replaces: r.replaces,
            at: now,
        },
    )
    .await
    .into()
}

/// A pull request event that says it is the repository's own code, checked
/// with the forge before it is trusted (git-bug 14a694f): `head_branch` must
/// be a branch of the repository whose commit is the pull request's `head`.
/// `None` when the event stands as it is (not a pull request, already fork
/// code, or confirmed); otherwise the event marked fork code. No such branch,
/// a branch at another commit and a forge error all read as fork code, so
/// the Run is still created, with the fork limits.
///
/// The adapters decide `fork` from the payload alone, where an AGit-flow
/// pull request (pushed to `refs/for/<branch>` with read access) looks like
/// one from a branch of the repository. A branch that moved between the
/// delivery and this check also reads as fork code, and its Run gets the
/// fork limits; the next push to the pull request is checked again. One
/// forge call per same-repository pull request event.
async fn confirm_pull_request_origin(
    forge: &dyn scarab_forge::ForgePort,
    event: &scarab_forge::Event,
) -> Option<scarab_forge::Event> {
    let scarab_forge::Event::PullRequest {
        repo,
        number,
        head,
        head_branch,
        fork: false,
        ..
    } = event
    else {
        return None;
    };
    let branch = head_branch
        .strip_prefix("refs/heads/")
        .unwrap_or(head_branch);
    let why = if !scarab_forge::pull_request_head_is_branch(branch) {
        format!("its head `{head_branch}` is not a branch name")
    } else {
        match forge
            .ref_commit(repo, scarab_forge::RefKind::Branch, branch)
            .await
        {
            Ok(Some(sha)) if sha == *head => return None,
            Ok(Some(sha)) => format!("branch `{branch}` is at {sha}, not at its head {head}"),
            Ok(None) => format!("the repository has no branch `{branch}`"),
            Err(e) => format!("the forge could not say where branch `{branch}` is: {e}"),
        }
    };
    tracing::warn!(
        org = %repo.owner,
        project = %repo.name,
        pull_request = number,
        reason = %why,
        "a pull request from the repository is run as fork code"
    );
    let mut confirmed = event.clone();
    if let scarab_forge::Event::PullRequest { fork, .. } = &mut confirmed {
        *fork = true;
    }
    Some(confirmed)
}

/// [`trigger_runs_from_event`] over Pipeline files already read at the
/// event's commit ([`read_event_pipelines`]). `complete` says `files` is the
/// whole of `.scarab/` at that commit: each Run started then records which
/// of them follow it (`on: upstream:`), so its `run_finished` needs no forge
/// read when nothing does.
///
/// With `delivery` (the webhook path, ADR-0083), what each file decided is
/// recorded once per delivery: the outcomes earlier tries recorded are read
/// first and those files are not decided again; a file that could not be
/// read, or whose decision could not be recorded (a store or admission
/// error), is left undecided for a redelivery and the others go on; a file
/// that does not compile is reported in the outcome rather than as an error.
///
/// Without it, a [`TriggerError::Forge`] comes only from reading an
/// `invoke:` library, before any Run or refusal is recorded.
#[allow(clippy::too_many_arguments)] // the delivery's context beside the trigger's
pub(crate) async fn trigger_runs_from_files(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    files: &[(String, String)],
    complete: bool,
    delivery: Option<&DeliveryRun>,
) -> Result<TriggerOutcome, TriggerError> {
    // A pull request the payload calls the repository's own code is
    // confirmed with the forge first; every trigger path comes through here.
    let confirmed = confirm_pull_request_origin(forge, event).await;
    let event = confirmed.as_ref().unwrap_or(event);
    let Some(repo) = event.repo() else {
        return Ok(TriggerOutcome::default());
    };
    let git_ref = delivery.map_or_else(|| config_ref(event), |d| d.read_ref.clone());
    // The commit the files were read at, recorded with each Run's Pipeline
    // file: without a delivery, `git_ref` is the event's commit where it has
    // one ([`config_ref`]).
    let read_sha = match delivery {
        Some(d) => d.read_sha.clone(),
        None => origin_sha(event),
    }
    .filter(|sha| !sha.is_empty());
    // `event.changed_paths` (git-bug 418f55e): a push's (ADR-0081) and a
    // pull request's are asked of the forge once, and only when a Pipeline
    // reads them; a push payload may already have decided them (a new
    // branch, a forced push, ...).
    let mut ctx = event.when_context();
    let mut paths = event.changed_paths();
    let kind = event.trigger_kind();
    let mut outcome = TriggerOutcome::default();
    // The org's installed libraries, read once for the whole delivery.
    let installed = installed_libraries(ports.libraries, ports.plugins, &repo.owner)
        .await
        .map_err(TriggerError::Db)?;
    // ADR-0083 §3: what earlier tries of this delivery decided, read once.
    let recorded: std::collections::BTreeMap<String, scarab_engine::DeliveryOutcome> =
        match delivery {
            Some(d) => db
                .delivery_outcomes(&d.connection_id, &d.delivery_id)
                .await?
                .into_iter()
                .map(|o| (o.pipeline.clone(), o))
                .collect(),
            None => Default::default(),
        };
    let recorded_broken = recorded
        .values()
        .find(|o| {
            o.outcome == scarab_engine::DeliveryOutcomeKind::Refused
                && o.reason_kind.as_deref() == Some(scarab_engine::REASON_COMPILE)
        })
        .map(|o| o.pipeline.clone());
    let now = clock.now().await;
    // Every Pipeline file is compiled before any Run is created. A file that
    // does not compile fails the whole delivery and nothing runs (ADR-0009).
    // Each carries the unfinished Run it replaces, if any (ADR-0083 §4).
    let mut compiled: Vec<(&String, &str, scarab_pipeline::PipelineIr, Option<RunId>)> = Vec::new();
    let mut broken: Vec<(&String, &str, String, Option<RunId>)> = Vec::new();
    for (path, yaml) in files {
        let yaml = yaml.as_str();
        // A library (`kind: library`, ADR-0076 §2) runs only where it is
        // invoked, wherever it sits under `.scarab/`.
        if scarab_pipeline::is_library(yaml) {
            continue;
        }
        // A follow-up already started by an earlier delivery of the same
        // `run_finished` (its id is derived, [`run_id_for`]).
        if matches!(event, scarab_forge::Event::Upstream { .. })
            && db.run_status(&run_id_for(event, path)).await?.is_some()
        {
            continue;
        }
        let mut replaces = None;
        if let Some(o) = recorded.get(path) {
            match revisit(db, o, now).await {
                Ok(Revisit::Decided) => {
                    outcome.note_earlier(o);
                    continue;
                }
                Ok(Revisit::Busy) => {
                    outcome.busy = true;
                    continue;
                }
                Ok(Revisit::Replace(old)) => replaces = Some(old),
                Err(e) => {
                    tracing::warn!(pipeline = %path, error = %e, "reading a recorded Run failed");
                    outcome.undecided.push(path.clone());
                    continue;
                }
            }
        }
        // Pre-fetch transitive `invoke:` libraries at this ref and compile
        // (ADR-0038) — the shared read-at-ref → compile primitive also used by
        // the manual/api dispatch path.
        match prefetch_libs_and_compile(forge, repo, &git_ref, yaml, &installed).await {
            Ok(ir) => compiled.push((path, yaml, ir, replaces)),
            Err(TriggerError::Pipeline(text)) => broken.push((path, yaml, text, replaces)),
            // A library the forge could not read: undecided, read again by
            // the next try (ADR-0083 §1).
            Err(e) if delivery.is_some() => {
                tracing::warn!(pipeline = %path, error = %e, "a Pipeline's library could not be read");
                outcome.undecided.push(path.clone());
            }
            // Before anything is recorded for the delivery. This is the only
            // `TriggerError::Forge` this function returns.
            Err(e) => return Err(e),
        }
    }
    // A file this try could not read and no try decided.
    if let Some(d) = delivery {
        outcome.undecided.extend(
            d.unread
                .iter()
                .filter(|path| !recorded.contains_key(*path))
                .cloned(),
        );
    }

    let trigger = DeliveryTrigger {
        forge,
        event,
        kind: kind.as_str(),
    };
    // ADR-0083 §3: a file found broken by this try, or recorded broken by
    // an earlier one, stops every Pipeline not yet decided.
    let first_broken = broken
        .first()
        .map(|(path, _, text, _)| ((*path).clone(), text.clone()))
        .or_else(|| {
            recorded_broken.map(|path| {
                let text = format!("{path} does not compile");
                (path, text)
            })
        });
    if let Some((first_broken, first_text)) = first_broken {
        refuse_uncompiled_delivery(
            db,
            clock,
            &trigger,
            &compiled,
            &broken,
            &first_broken,
            (&mut ctx, &mut paths),
            delivery,
            &mut outcome,
        )
        .await;
        log_broken_files(
            (&repo.owner, &repo.name),
            status_sha(event).as_deref(),
            &broken,
            &first_broken,
        );
        if delivery.is_none() {
            return Err(TriggerError::Pipeline(first_text));
        }
        outcome.compile_error = Some(first_text);
        return Ok(outcome);
    }

    // The head rule's answer, once asked (ADR-0083 §5).
    let mut head_moved: Option<Result<bool, String>> = None;
    for (path, yaml, ir, replaces) in compiled {
        let name = run_pipeline_name(&ir, path);
        // A Pipeline whose Run a first try began matched then; its trigger
        // is not decided again (ADR-0083 §1).
        if replaces.is_none() {
            // A `when:` that cannot be decided refuses this Pipeline only: it
            // is recorded and its check fails, and the files after it are
            // still evaluated (git-bug 2a680c8).
            match trigger.decide(&ir, &mut ctx, &mut paths).await {
                TriggerDecision::Matches => {}
                TriggerDecision::NoMatch => {
                    let recorded = record_quiet_outcome(
                        db,
                        delivery,
                        path,
                        scarab_engine::DeliveryOutcomeKind::NoMatch,
                        None,
                        now,
                    )
                    .await;
                    outcome.settle(path, recorded, None);
                    continue;
                }
                TriggerDecision::Undecided(message) => {
                    refuse_undecided_when(
                        db,
                        clock,
                        event,
                        path,
                        &ir,
                        message,
                        delivery,
                        None,
                        &mut outcome,
                    )
                    .await;
                    continue;
                }
            }
        }
        // A chain of follow-ups stops at a pipeline already in it (a loop)
        // and at its length cap; either is a refused Run.
        if let scarab_forge::Event::Upstream { chain, .. } = event {
            let refusal = if chain.contains(&name) {
                Some(format!(
                    "pipeline `{name}` is already in this chain of upstream Runs ({}), so it \
                     would start itself again",
                    chain.join(" → ")
                ))
            } else if chain.len() >= scarab_pipeline::MAX_UPSTREAM_CHAIN {
                Some(format!(
                    "this chain of upstream Runs ({}) is {} pipelines long, the most one chain \
                     may be",
                    chain.join(" → "),
                    chain.len()
                ))
            } else {
                None
            };
            if let Some(message) = refusal {
                enqueue_refusal_status(
                    db,
                    clock,
                    event,
                    path,
                    &name,
                    &message,
                    &repo_page_path(&repo.owner, &repo.name),
                )
                .await;
                let errors = vec![CompileErrorDto::other(message.clone())];
                record_refusal(db, clock, event, path, "upstream", message, &errors).await;
                continue;
            }
        }

        // Step-level `when:` guards against the event context (ADR-0009, 0033):
        // guarded-off steps are kept in the DAG but marked Skipped, so the engine
        // transitively skips their descendants. A pipeline whose every step is
        // excluded starts no run. A guard that cannot be decided refuses this
        // Pipeline only, as a trigger's `when:` does.
        let excluded = match scarab_pipeline::excluded_steps(&ir, &ctx) {
            Ok(excluded) => excluded,
            Err(e) => {
                let message = format!("a Step's `when:` could not be decided: {e}");
                refuse_undecided_when(
                    db,
                    clock,
                    event,
                    path,
                    &ir,
                    message,
                    delivery,
                    replaces,
                    &mut outcome,
                )
                .await;
                continue;
            }
        };
        if excluded.len() == ir.steps.len() {
            let recorded = record_quiet_outcome(
                db,
                delivery,
                path,
                scarab_engine::DeliveryOutcomeKind::AllExcluded,
                replaces.as_ref(),
                now,
            )
            .await;
            outcome.settle(path, recorded, None);
            continue;
        }

        // ADR-0083 §5: a later try creates nothing for a push, a pull
        // request or a comment on a pull request whose head has moved: a
        // delivery of the same ref or pull request arrived later at another
        // commit. Asked once per try, when the first Pipeline would run.
        if let Some((d, head)) = delivery.and_then(|d| d.head.as_ref().map(|h| (d, h))) {
            if !d.first {
                if head_moved.is_none() {
                    let query = scarab_engine::HeadQuery {
                        org: repo.owner.clone(),
                        project: repo.name.clone(),
                        scope: head.scope.clone(),
                        head_sha: head.sha.clone(),
                        after: d.at,
                    };
                    head_moved = Some(db.head_moved(&query).await.map_err(|e| e.to_string()));
                }
                match head_moved.clone().unwrap_or(Ok(false)) {
                    Ok(false) => {}
                    Ok(true) => {
                        let reason = format!("not run: no longer the head of {}", head.name);
                        tracing::warn!(
                            org = %repo.owner,
                            project = %repo.name,
                            pipeline = %path,
                            "pipeline {reason}"
                        );
                        let recorded = record_pipeline_refusal(
                            db,
                            clock,
                            event,
                            delivery,
                            PipelineRefusal {
                                path,
                                outcome: scarab_engine::DeliveryOutcomeKind::NotRun,
                                reason_kind: scarab_engine::REASON_NOT_HEAD,
                                record: None,
                                status: Some((
                                    name.clone(),
                                    reason.clone(),
                                    repo_page_path(&repo.owner, &repo.name),
                                )),
                                replaces,
                            },
                        )
                        .await;
                        outcome.settle(
                            path,
                            recorded,
                            Some(RefusedPipeline {
                                pipeline: path.clone(),
                                environment: ir.environment.clone(),
                                reason,
                                decision_id: None,
                                messages: Vec::new(),
                            }),
                        );
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(pipeline = %path, error = %e, "the head rule could not be checked");
                        outcome.undecided.push(path.clone());
                        continue;
                    }
                }
            }
        }

        // Resolve governance, refuse what may not deploy, admit privilege
        // grants, and durably create the run — the shared admission primitive
        // the dispatch path also rides (ADR-0037/0039, ADR-0071). A refusal
        // skips this pipeline only (the dispatch path turns the same refusal
        // into a fail-closed error). Webhook-triggered runs supply no launch
        // parameters.
        let claim = delivery.map(|d| scarab_engine::DeliveryRunClaim {
            key: d.key(path),
            replaces: replaces.clone(),
            at: now,
        });
        let admission = match admit_and_create_run(
            forge,
            db,
            clock,
            ports,
            event,
            &ir,
            path,
            PipelineRead {
                yaml,
                sha: read_sha.as_deref(),
            },
            &excluded,
            None,
            claim.as_ref(),
        )
        .await
        {
            Ok(admission) => admission,
            // ADR-0083: a store or admission error leaves this Pipeline
            // undecided, for a redelivery; the others go on.
            Err(e) if delivery.is_some() => {
                tracing::warn!(
                    org = %repo.owner,
                    project = %repo.name,
                    pipeline = %path,
                    error = %e,
                    "pipeline left undecided: its Run could not be created"
                );
                outcome.undecided.push(path.clone());
                continue;
            }
            Err(e) => return Err(e),
        };
        let admission_run = match &admission {
            Admission::Ended(run) => Some(run.clone()),
            _ => None,
        };
        match admission {
            Admission::Created(run) => {
                record_path_filter_note(
                    db,
                    clock,
                    &run,
                    &ir,
                    kind.as_str(),
                    &ctx,
                    &std::collections::BTreeMap::new(),
                    &paths,
                )
                .await;
                if complete {
                    let at = clock.now().await;
                    record_followups(db, &run, &name, files, at).await;
                }
                outcome.runs.push(run)
            }
            // Another try decided it first (ADR-0083 §2), or this try's Run
            // was ended or replaced while it was written (§4).
            Admission::Claimed | Admission::Ended(_) => {
                let recorded = match delivery {
                    Some(d) => db
                        .delivery_outcomes(&d.connection_id, &d.delivery_id)
                        .await
                        .ok()
                        .and_then(|all| all.into_iter().find(|o| &o.pipeline == path)),
                    None => None,
                };
                // The outcome still names this try's own Run, which the
                // sweep ended: nothing is decided until a redelivery
                // replaces it.
                let own = match (&admission_run, &recorded) {
                    (Some(run), Some(o)) => o.run_id.as_ref() == Some(run),
                    _ => false,
                };
                if own {
                    outcome.undecided.push(path.clone());
                } else {
                    outcome.settle(path, Recorded::Claimed(recorded), None);
                }
            }
            Admission::Refused(refusal) => {
                let entry = refused_pipeline_entry(&refusal, &ir, path, event, repo);
                let recorded = match admission_refusal_record(&refusal, &repo.owner, &repo.name) {
                    // A branch-scoped Environment ignoring every other branch
                    // is the rule working, not news: silent, as it always was.
                    None => {
                        record_quiet_outcome(
                            db,
                            delivery,
                            path,
                            scarab_engine::DeliveryOutcomeKind::RefNotAllowed,
                            replaces.as_ref(),
                            now,
                        )
                        .await
                    }
                    // A refused Pipeline posts its check as `failure`, saying
                    // why, so a required check does not wait for a Run that
                    // will not come.
                    Some((reason_kind, message, errors)) => {
                        let status = admission_refusal_status(&refusal, &repo.owner, &repo.name)
                            .map(|(description, target)| (name.clone(), description, target));
                        record_pipeline_refusal(
                            db,
                            clock,
                            event,
                            delivery,
                            PipelineRefusal {
                                path,
                                outcome: scarab_engine::DeliveryOutcomeKind::Refused,
                                reason_kind,
                                // Off the webhook path admission recorded it.
                                record: delivery.map(|_| (message, errors)),
                                status,
                                replaces,
                            },
                        )
                        .await
                    }
                };
                outcome.settle(path, recorded, entry);
            }
        }
    }
    Ok(outcome)
}

/// The body entry, and the log line, of a Pipeline admission refused
/// (ADR-0071 §2, ADR-0075 §9, ADR-0076): `None` for a ref the Environment
/// does not allow, which is silent.
fn refused_pipeline_entry(
    refusal: &AdmissionRefusal,
    ir: &scarab_pipeline::PipelineIr,
    path: &str,
    event: &scarab_forge::Event,
    repo: &scarab_forge::RepoRef,
) -> Option<RefusedPipeline> {
    let reason = admission_refusal_message(refusal, &repo.owner, &repo.name);
    let (environment, decision_id, messages) = match refusal {
        AdmissionRefusal::RefNotAllowed => return None,
        // ADR-0071 §2, §10: an Environment that does not exist or does not
        // admit this Project is a configuration gap an operator must see.
        // Logged AND returned: the delivery body is where a forge's "recent
        // deliveries" view shows it.
        AdmissionRefusal::UnknownEnvironment { environment }
        | AdmissionRefusal::NotEligible { environment } => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                pipeline = %path,
                trigger = event.trigger_kind().as_str(),
                "deploy pipeline not run: {reason}"
            );
            (Some(environment.clone()), None, Vec::new())
        }
        // ADR-0075 §9: a `run.create` Policy denied this Run. Its decision
        // is in the org's decision log; the body names it and carries every
        // message.
        AdmissionRefusal::PolicyDenied {
            decision_id,
            messages,
        } => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                pipeline = %path,
                trigger = event.trigger_kind().as_str(),
                decision = %decision_id,
                "pipeline not run: {reason}"
            );
            (
                ir.environment.clone(),
                Some(decision_id.clone()),
                messages.clone(),
            )
        }
        AdmissionRefusal::LibraryYanked { messages }
        | AdmissionRefusal::EventField { messages }
        | AdmissionRefusal::ForgeToken { messages }
        | AdmissionRefusal::Sandbox { messages }
        | AdmissionRefusal::RegistryCredential { messages }
        | AdmissionRefusal::MissingApprovalGate { messages } => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                pipeline = %path,
                "pipeline not run: {reason}"
            );
            (ir.environment.clone(), None, messages.clone())
        }
    };
    Some(RefusedPipeline {
        pipeline: path.to_string(),
        environment,
        reason,
        decision_id,
        messages,
    })
}

/// The `name:` a Pipeline file declares, read without compiling it, else its
/// file name: the name a Run of it would post its status under. For a file
/// that did not compile.
fn declared_pipeline_name(yaml: &str, path: &str) -> String {
    #[derive(Deserialize)]
    struct ShallowName {
        #[serde(default)]
        name: Option<String>,
    }
    serde_yaml::from_str::<ShallowName>(yaml)
        .ok()
        .and_then(|s| s.name)
        .unwrap_or_else(|| bare_pipeline_name(path))
}

/// Whether a Pipeline file that did not compile may still be meant for a
/// `kind` event: its `on:` names `kind`, or `on:` itself cannot be read.
/// A broken manual-only Pipeline does not fail a check on every push.
fn may_trigger_on(yaml: &str, kind: &str) -> bool {
    match scarab_pipeline::triggers_of(yaml) {
        Ok(on) => on.0.contains_key(kind),
        Err(_) => true,
    }
}

/// The most bytes of one file's compile errors the server log carries. A
/// pusher writes the file, so they choose how many errors it has and how
/// long each is.
const LOGGED_COMPILE_ERRORS_MAX_BYTES: usize = 2048;

/// The most broken files a delivery logs one line each for; the rest are
/// counted in one more line. A pusher chooses how many files there are.
const LOGGED_BROKEN_FILES_MAX: usize = 10;

/// Log why a delivery runs no Pipeline: each file this try found broken,
/// with its errors (git-bug 2233e9c), one WARN line each for at most
/// [`LOGGED_BROKEN_FILES_MAX`] files and one more line counting the rest;
/// or, when this try found none, that an earlier try found `first_broken`
/// (its errors were logged then). Each line names the commit the refusal's
/// status is posted to (`sha`, [`status_sha`]), so a line can be matched to
/// a push or a pull request; an event with no commit leaves it out.
fn log_broken_files(
    (org, project): (&str, &str),
    sha: Option<&str>,
    broken: &[(&String, &str, String, Option<RunId>)],
    first_broken: &str,
) {
    let sha = sha.map(tracing::field::display);
    for (path, _, text, _) in broken.iter().take(LOGGED_BROKEN_FILES_MAX) {
        tracing::warn!(
            org = %org,
            project = %project,
            sha,
            pipeline = %path,
            errors = %compile_error_summary(text),
            "no pipeline run: a pipeline file does not compile"
        );
    }
    if broken.len() > LOGGED_BROKEN_FILES_MAX {
        tracing::warn!(
            org = %org,
            project = %project,
            sha,
            "no pipeline run: {} more pipeline files do not compile; the refused Runs \
             list them",
            broken.len() - LOGGED_BROKEN_FILES_MAX
        );
    }
    if broken.is_empty() {
        tracing::warn!(
            org = %org,
            project = %project,
            sha,
            pipeline = %first_broken,
            "no pipeline run: an earlier try of this delivery found a pipeline file that \
             does not compile"
        );
    }
}

/// Every diagnostic of a compile error's text, on one line, for the log,
/// cut on a char boundary to [`LOGGED_COMPILE_ERRORS_MAX_BYTES`] with a note
/// of how much was cut. The refused Run keeps every error.
fn compile_error_summary(text: &str) -> String {
    let messages: Vec<String> = compile_errors(text)
        .into_iter()
        .map(|e| e.message)
        .collect();
    let joined = if messages.is_empty() {
        text.to_string()
    } else {
        messages.join("; ")
    };
    let mut line = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.len() > LOGGED_COMPILE_ERRORS_MAX_BYTES {
        let mut end = LOGGED_COMPILE_ERRORS_MAX_BYTES;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        let cut = line.len() - end;
        line.truncate(end);
        line.push_str(&format!(" [truncated: {cut} more bytes]"));
    }
    line
}

/// The first diagnostic of a compile error's text, on one line.
fn first_diagnostic(text: &str) -> String {
    let first = compile_errors(text)
        .into_iter()
        .next()
        .map_or_else(|| text.to_string(), |e| e.message);
    first.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How a compiled Pipeline's trigger answers one delivery.
#[derive(Debug, PartialEq)]
enum TriggerDecision {
    /// The trigger matches: the delivery starts a Run of the Pipeline,
    /// unless a later rule (a Step's `when:`, admission) refuses it.
    Matches,
    /// The trigger does not match: the delivery starts nothing for it.
    NoMatch,
    /// The trigger's `when:` could not be decided; the text says why.
    Undecided(String),
}

/// The delivery whose Pipelines' triggers are decided: the event, its
/// trigger kind, and the forge a push's or pull request's changed paths are
/// asked of.
struct DeliveryTrigger<'a> {
    forge: &'a dyn scarab_forge::ForgePort,
    event: &'a scarab_forge::Event,
    kind: &'a str,
}

impl DeliveryTrigger<'_> {
    /// Decide `ir`'s trigger for this delivery: the one rule for a delivery
    /// that starts Runs and for one a file that does not compile stopped
    /// ([`refuse_uncompiled_delivery`]), so the two cannot answer
    /// differently.
    ///
    /// The trigger is matched first with a push's or pull request's paths
    /// not yet asked for (unknown), so a Pipeline whose trigger does not
    /// match (another kind, a false branch test) costs no request. Only a
    /// match that may have rested on the unknown paths asks (a push the
    /// compare API, ADR-0081; a pull request the files API), once per
    /// delivery (`ctx` and `paths` keep the answer for the next Pipeline,
    /// for its run-scope Step `when:`s and for the Run's note), and is
    /// decided again with the answer. Until the forge is asked,
    /// `event.changed_paths_known` is not decided either (absent from `ctx`):
    /// the first match is decided only when the `when:` gives the same answer
    /// with an unknown list (flag `false`) and with a known one (flag `true`),
    /// so `event.changed_paths_known && …` or `… == true` asks rather than
    /// deciding `false` before the answer; [`ChangedPaths::apply_to`] then
    /// sets it.
    ///
    /// [`ChangedPaths::apply_to`]: scarab_forge::ChangedPaths::apply_to
    async fn decide(
        &self,
        ir: &scarab_pipeline::PipelineIr,
        ctx: &mut serde_json::Value,
        paths: &mut scarab_forge::ChangedPaths,
    ) -> TriggerDecision {
        let kind = self.kind;
        let decide = |ctx: &serde_json::Value| match scarab_pipeline::matches_trigger(ir, kind, ctx)
        {
            Ok(true) => TriggerDecision::Matches,
            Ok(false) => TriggerDecision::NoMatch,
            Err(e) => TriggerDecision::Undecided(format!(
                "the `when:` of its `{kind}` trigger could not be decided: {e}"
            )),
        };
        let first = decide(ctx);
        if first != TriggerDecision::Matches {
            return first;
        }
        let not_fetched = matches!(
            paths,
            scarab_forge::ChangedPaths::Unknown(scarab_forge::PathsUnknown::NotFetched)
        );
        if !not_fetched || !scarab_pipeline::reads_changed_paths(ir, kind) {
            return first;
        }
        *paths = match self.event {
            scarab_forge::Event::PullRequest { repo, number, .. } => {
                pull_request_paths(self.forge, repo, *number).await
            }
            scarab_forge::Event::Push {
                repo,
                before,
                after,
                ..
            } => push_paths(self.forge, repo, before, after).await,
            _ => return first,
        };
        paths.apply_to(ctx);
        decide(ctx)
    }
}

/// A delivery in which a Pipeline file does not compile starts no Run
/// (ADR-0009), and no required check may wait on the commit for one: each
/// file that does not compile is recorded as a refused Run and fails its
/// check with its first diagnostic, and every other Pipeline this delivery
/// would have started fails its check as not run, naming the file that
/// broke the delivery (git-bug e5089fd).
///
/// "Would have started" is its trigger decided as a delivery that starts
/// Runs decides it ([`DeliveryTrigger::decide`], with the same one pull
/// request paths request): a match fails the check; a trigger that does not
/// match posts nothing, so a Pipeline kept to `main` by its `when:` gets no
/// red check on a feature branch because another file is broken; a `when:`
/// that cannot be decided fails the check, as the Pipeline may have run. A
/// file that does not compile cannot be decided: it fails its check when
/// its `on:` names the event or cannot be read ([`may_trigger_on`]).
///
/// On the webhook path (ADR-0083 §3) `compiled` holds only the Pipelines no
/// earlier try decided, and `first_broken` may be a file an earlier try
/// recorded as broken: each is decided as the first try would have decided
/// it with that file broken, `not_run` where its trigger matches and
/// `no_match` where it does not.
#[allow(clippy::too_many_arguments)] // the delivery's context beside the refusal's
async fn refuse_uncompiled_delivery(
    db: &dyn Db,
    clock: &dyn Clock,
    trigger: &DeliveryTrigger<'_>,
    compiled: &[(&String, &str, scarab_pipeline::PipelineIr, Option<RunId>)],
    broken: &[(&String, &str, String, Option<RunId>)],
    first_broken: &str,
    (ctx, paths): (&mut serde_json::Value, &mut scarab_forge::ChangedPaths),
    delivery: Option<&DeliveryRun>,
    outcome: &mut TriggerOutcome,
) {
    let (event, kind) = (trigger.event, trigger.kind);
    let Some(repo) = event.repo() else {
        return;
    };
    let target_path = repo_page_path(&repo.owner, &repo.name);
    for (path, yaml, text, replaces) in broken {
        let status = may_trigger_on(yaml, kind).then(|| {
            (
                declared_pipeline_name(yaml, path),
                first_diagnostic(text),
                target_path.clone(),
            )
        });
        let message = format!("pipeline: {text}");
        let errors = compile_errors(&message);
        let recorded = record_pipeline_refusal(
            db,
            clock,
            event,
            delivery,
            PipelineRefusal {
                path,
                outcome: scarab_engine::DeliveryOutcomeKind::Refused,
                reason_kind: scarab_engine::REASON_COMPILE,
                record: Some((message, errors)),
                status,
                replaces: replaces.clone(),
            },
        )
        .await;
        outcome.settle(path, recorded, None);
    }
    let not_run = format!("not run: {first_broken} failed to compile");
    let now = clock.now().await;
    for (path, _, ir, replaces) in compiled {
        // A `when:` that cannot be decided fails closed: the Pipeline may
        // have run. A Run a first try began matched then.
        let matched =
            replaces.is_some() || trigger.decide(ir, ctx, paths).await != TriggerDecision::NoMatch;
        let recorded = if matched {
            record_pipeline_refusal(
                db,
                clock,
                event,
                delivery,
                PipelineRefusal {
                    path,
                    outcome: scarab_engine::DeliveryOutcomeKind::NotRun,
                    reason_kind: scarab_engine::REASON_COMPILE,
                    record: None,
                    status: Some((
                        run_pipeline_name(ir, path),
                        not_run.clone(),
                        target_path.clone(),
                    )),
                    replaces: replaces.clone(),
                },
            )
            .await
        } else {
            record_quiet_outcome(
                db,
                delivery,
                path,
                scarab_engine::DeliveryOutcomeKind::NoMatch,
                None,
                now,
            )
            .await
        };
        outcome.settle(path, recorded, None);
    }
}

/// Refuse a Pipeline whose `when:` (its trigger's or a Step's) could not be
/// decided for `event`: the refused Run is recorded, the delivery body names
/// it, and its check fails on the commit. The files after it are still
/// evaluated (git-bug 2a680c8).
#[allow(clippy::too_many_arguments)] // the delivery's context beside the refusal's
async fn refuse_undecided_when(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    path: &str,
    ir: &scarab_pipeline::PipelineIr,
    message: String,
    delivery: Option<&DeliveryRun>,
    replaces: Option<RunId>,
    outcome: &mut TriggerOutcome,
) {
    let Some(repo) = event.repo() else {
        return;
    };
    tracing::warn!(
        org = %repo.owner,
        project = %repo.name,
        pipeline = %path,
        trigger = event.trigger_kind().as_str(),
        "pipeline not run: {message}"
    );
    let errors = vec![CompileErrorDto::other(message.clone())];
    let recorded = record_pipeline_refusal(
        db,
        clock,
        event,
        delivery,
        PipelineRefusal {
            path,
            outcome: scarab_engine::DeliveryOutcomeKind::Refused,
            reason_kind: "when",
            record: Some((message.clone(), errors)),
            status: Some((
                run_pipeline_name(ir, path),
                format!("{path}: {message}"),
                repo_page_path(&repo.owner, &repo.name),
            )),
            replaces,
        },
    )
    .await;
    outcome.settle(
        path,
        recorded,
        Some(RefusedPipeline {
            pipeline: path.to_string(),
            environment: ir.environment.clone(),
            reason: message,
            decision_id: None,
            messages: Vec::new(),
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::{
        compile_error_summary, log_broken_files, LOGGED_BROKEN_FILES_MAX,
        LOGGED_COMPILE_ERRORS_MAX_BYTES,
    };

    /// The lines [`log_broken_files`] writes, as the server's text log
    /// prints them, one string each.
    fn logged_broken_files(n: usize, sha: Option<&str>) -> Vec<String> {
        #[derive(Clone, Default)]
        struct Lines(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Lines {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let paths: Vec<String> = (0..n).map(|i| format!(".scarab/p{i}.yaml")).collect();
        let broken: Vec<_> = paths
            .iter()
            .map(|p| (p, "", "pipeline: unknown field `stepz`".to_string(), None))
            .collect();
        let lines = Lines::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let lines = lines.clone();
                move || lines.clone()
            })
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            log_broken_files(("acme", "app"), sha, &broken, ".scarab/early.yaml")
        });
        let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_string).collect()
    }

    /// A delivery with more broken files than the cap logs one line for
    /// each of the first [`LOGGED_BROKEN_FILES_MAX`] and one counting the
    /// rest; at the cap, no count. Each line names the commit.
    /// Kills: one line per file however many a pusher adds; a count line
    /// that is off by the cap; and a line that cannot be matched to a push
    /// (the EKS check of git-bug 2233e9c).
    #[test]
    fn broken_files_past_the_cap_are_counted_in_one_line() {
        let lines = logged_broken_files(LOGGED_BROKEN_FILES_MAX + 2, Some("c0ffee"));
        assert_eq!(lines.len(), LOGGED_BROKEN_FILES_MAX + 1, "{lines:#?}");
        for (i, line) in lines[..LOGGED_BROKEN_FILES_MAX].iter().enumerate() {
            assert!(
                line.contains("a pipeline file does not compile")
                    && line.contains(&format!("pipeline=.scarab/p{i}.yaml"))
                    && line.contains("errors=unknown field `stepz`"),
                "{line}"
            );
        }
        assert!(
            lines[LOGGED_BROKEN_FILES_MAX].contains("2 more pipeline files do not compile"),
            "{}",
            lines[LOGGED_BROKEN_FILES_MAX]
        );
        assert!(lines.iter().all(|l| l.contains("sha=c0ffee")), "{lines:#?}");

        let at_cap = logged_broken_files(LOGGED_BROKEN_FILES_MAX, Some("c0ffee"));
        assert_eq!(at_cap.len(), LOGGED_BROKEN_FILES_MAX, "{at_cap:#?}");
        assert!(!at_cap.iter().any(|l| l.contains("more pipeline files")));

        // An earlier try's broken file, for an event with no commit.
        let earlier = logged_broken_files(0, None);
        assert_eq!(earlier.len(), 1, "{earlier:#?}");
        assert!(
            earlier[0].contains("an earlier try") && earlier[0].contains("early.yaml"),
            "{}",
            earlier[0]
        );
        assert!(!earlier[0].contains("sha="), "{}", earlier[0]);
    }

    /// The log line carries every diagnostic of a validation failure on one
    /// line, and a single error whole.
    /// Kills: a line that named the file and not its errors (git-bug
    /// 2233e9c).
    #[test]
    fn a_compile_errors_summary_carries_each_diagnostic_on_one_line() {
        let text = "pipeline: pipeline validation failed:\n  - step `build`: unknown field \
                    `envv`\n  - step `test`: needs unknown step `bulid`";
        assert_eq!(
            compile_error_summary(text),
            "step `build`: unknown field `envv`; step `test`: needs unknown step `bulid`"
        );
        assert_eq!(
            compile_error_summary(
                "pipeline: steps[0].env: invalid type: map,\n   expected a sequence at line 9"
            ),
            "steps[0].env: invalid type: map, expected a sequence at line 9"
        );
    }

    /// A pusher's file sets how long its errors are: the line is cut on a
    /// char boundary, near the cap, and says it was cut.
    /// Kills: a log line as long as the errors a pusher wrote.
    #[test]
    fn a_long_compile_errors_summary_is_cut_on_a_char_boundary() {
        let many: Vec<String> = (0..400)
            .map(|i| format!("step `s{i}`: ünknown é"))
            .collect();
        let text = format!("pipeline validation failed:\n  - {}", many.join("\n  - "));
        let line = compile_error_summary(&text);
        let (kept, note) = line.split_once(" [truncated: ").expect("a truncation note");
        assert!(
            kept.len() <= LOGGED_COMPILE_ERRORS_MAX_BYTES,
            "{}",
            kept.len()
        );
        assert!(
            kept.len() > LOGGED_COMPILE_ERRORS_MAX_BYTES - 4,
            "{}",
            kept.len()
        );
        assert!(note.ends_with(" more bytes]"), "{note}");
        assert!(
            kept.starts_with("step `s0`: ünknown é; step `s1`"),
            "{kept}"
        );
    }
}
