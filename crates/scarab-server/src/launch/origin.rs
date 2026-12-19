//! Where a Run comes from: its id, the pipeline files of an event's commit,
//! the ref and commit the config is read at, the pull request an event names,
//! the changed paths of a push or a pull request, and the Run's stored
//! pipeline name.

use scarab_engine::{DbError, RunId};
use uuid::Uuid;

/// Mint a fresh internal run id (ADR-0057 amendment). The single source of run
/// ids: an opaque, unguessable **UUIDv7** whose hex string is lexicographically
/// time-sortable, so the `runs` TEXT primary key keeps insert locality (v4 was
/// fully random — index fragmentation). v7 embeds wall-clock time, so it lives
/// here in the server (infra) rather than the engine, which sources time only
/// via the `Clock` port. Session/CSRF/state ids stay v4 — they aren't keys.
pub(crate) fn new_run_id() -> RunId {
    RunId(Uuid::now_v7().to_string())
}

/// The id of the Run `event` starts for the pipeline at `path`. A follow-up
/// (`on: upstream:`) gets an id derived from its upstream Run, the verdict
/// and the pipeline, so a redelivered `run_finished` finds the Run it already
/// started instead of starting a second one (git-bug 149b4db). It keeps the
/// v7 layout, dated by the upstream Run's id. Every other Run gets a new id.
pub(crate) fn run_id_for(event: &scarab_forge::Event, path: &str) -> RunId {
    use sha2::{Digest, Sha256};
    let scarab_forge::Event::Upstream {
        run,
        generation,
        status,
        ..
    } = event
    else {
        return new_run_id();
    };
    let digest = Sha256::digest(format!("upstream:{run}:g{generation}:{status}:{path}"));
    let mut bytes = [0u8; 10];
    bytes.copy_from_slice(&digest[..10]);
    let millis = Uuid::parse_str(run)
        .ok()
        .and_then(|u| u.get_timestamp())
        .map(|t| {
            let (secs, nanos) = t.to_unix();
            secs * 1000 + u64::from(nanos) / 1_000_000
        })
        .unwrap_or(0);
    RunId(
        uuid::Builder::from_unix_timestamp_millis(millis, &bytes)
            .into_uuid()
            .to_string(),
    )
}

/// The name a Run of the pipeline at `path` is stamped with: its `name:`,
/// else the bare file name, cut to [`RUN_PIPELINE_NAME_MAX`] characters.
/// Commit statuses and `on: upstream:` use it.
pub(crate) fn run_pipeline_name(ir: &scarab_pipeline::PipelineIr, path: &str) -> String {
    cap_pipeline_name(ir.name.as_deref().unwrap_or(&bare_pipeline_name(path)))
}

/// The most characters of a pipeline name a Run is stamped with. The
/// `name:` is the Pipeline file's text, a fork pull request's included, and
/// every runs-list row carries the stamped name, so a longer one is cut
/// rather than sent whole on each poll. The compiler accepts any length.
const RUN_PIPELINE_NAME_MAX: usize = 200;

/// `name` cut to [`RUN_PIPELINE_NAME_MAX`] characters on a char boundary:
/// the pipeline name a Run is stamped with, and the form an `on: upstream:`
/// pipeline name is compared to a stamped name in.
pub(crate) fn cap_pipeline_name(name: &str) -> String {
    match name.char_indices().nth(RUN_PIPELINE_NAME_MAX) {
        Some((end, _)) => name[..end].to_string(),
        None => name.to_string(),
    }
}

/// The paths a push from `before` to `after` changed, from the forge's
/// compare API (ADR-0081), waiting at most
/// [`CHANGED_FILES_TIMEOUT_SECS`](scarab_forge::CHANGED_FILES_TIMEOUT_SECS)
/// for the whole call, the adapter's rate-limit waits included. A failed,
/// slow or incomplete answer is "unknown", never a refused trigger and never
/// the payload's own commit lists: the `when:` that wanted the paths counts
/// as true, and the Run says why.
pub(crate) async fn push_paths(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    before: &str,
    after: &str,
) -> scarab_forge::ChangedPaths {
    use scarab_forge::{ChangedPaths, PathsUnknown};
    let wait = std::time::Duration::from_secs(scarab_forge::CHANGED_FILES_TIMEOUT_SECS);
    let Ok(answer) =
        tokio::time::timeout(wait, forge.push_changed_paths(repo, before, after)).await
    else {
        tracing::warn!(
            org = %repo.owner,
            project = %repo.name,
            after,
            "comparing a push's commits timed out; its changed paths are unknown"
        );
        return ChangedPaths::Unknown(PathsUnknown::TimedOut);
    };
    if let ChangedPaths::Unknown(why) = &answer {
        tracing::info!(
            org = %repo.owner,
            project = %repo.name,
            after,
            reason = %why.reason(),
            "a push's changed paths are unknown"
        );
    }
    answer
}

/// The paths pull request `number` changes, from the forge's files API
/// (git-bug 418f55e), waiting at most
/// [`CHANGED_FILES_TIMEOUT_SECS`](scarab_forge::CHANGED_FILES_TIMEOUT_SECS).
/// A failed or slow request is "unknown", never a refused trigger: the `when:` that wanted the paths counts as true, and the Run
/// says why.
pub(crate) async fn pull_request_paths(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    number: u64,
) -> scarab_forge::ChangedPaths {
    use scarab_forge::{ChangedPaths, PathsUnknown};
    let wait = std::time::Duration::from_secs(scarab_forge::CHANGED_FILES_TIMEOUT_SECS);
    let Ok(answer) = tokio::time::timeout(wait, forge.pull_request_files(repo, number)).await
    else {
        tracing::warn!(
            org = %repo.owner,
            project = %repo.name,
            pull_request = number,
            "listing a pull request's files timed out; its changed paths are unknown"
        );
        return ChangedPaths::Unknown(PathsUnknown::TimedOut);
    };
    match answer {
        Ok(Some(files)) => ChangedPaths::from_paths(files),
        Ok(None) => ChangedPaths::Unknown(PathsUnknown::TooMany {
            limit: scarab_forge::CHANGED_PATHS_MAX,
        }),
        Err(e) => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                pull_request = number,
                error = %e,
                "listing a pull request's files failed; its changed paths are unknown"
            );
            ChangedPaths::Unknown(PathsUnknown::ForgeError)
        }
    }
}

/// The bare selection name of a `.scarab/<name>.{yaml,yml}` pipeline (ADR-0043
/// catalog): strip the `.scarab/` prefix and the extension. This is what the
/// catalog reports and what the describe/dispatch calls accept as `pipeline`
/// (the path-addressable interface endpoint needs a slash-free segment, and
/// [`dispatch_candidate_paths`] re-derives the `.yaml`/`.yml` candidates).
pub(crate) fn bare_pipeline_name(path: &str) -> String {
    let p = path.strip_prefix(&format!("{CONFIG_DIR}/")).unwrap_or(path);
    p.strip_suffix(".yaml")
        .or_else(|| p.strip_suffix(".yml"))
        .unwrap_or(p)
        .to_string()
}

/// In-repo directory holding pipeline definitions (ADR-0010). Every
/// `*.yaml`/`*.yml` directly under it is a pipeline, discovered and evaluated on
/// a trigger.
pub const CONFIG_DIR: &str = ".scarab";

/// Is `path` a pipeline definition file under [`CONFIG_DIR`] (a `.yaml`/`.yml`)?
pub(crate) fn is_pipeline_file(path: &str) -> bool {
    path.ends_with(".yaml") || path.ends_with(".yml")
}

/// Error building a triggered run from a forge event.
#[derive(Debug, thiserror::Error)]
pub enum TriggerError {
    #[error(transparent)]
    Forge(scarab_forge::ForgeError),
    #[error("pipeline: {0}")]
    Pipeline(String),
    #[error("config is not valid UTF-8")]
    NotUtf8,
    /// A target Environment's `require_reason` guardrail (ADR-0057 §3) blocked a
    /// reasonless human dispatch at the admission gate — fail-closed, no run
    /// created. Carries the joined violation(s), surfaced like a missing approval.
    #[error("{0}")]
    ReasonRequired(String),
    /// A dispatched Run's file input could not be stored after its first
    /// row was written (ADR 0096 §3): its claim on the Upload was lost, or
    /// the Data Depot did not answer. The Run ends Failed with this text,
    /// and nothing of it runs.
    #[error("the file could not be stored; nothing ran: {why}")]
    FileNotStored {
        run: RunId,
        why: String,
        /// Another Run took the Upload (409); else the Depot failed (503).
        claim_lost: bool,
    },
    #[error(transparent)]
    Db(#[from] DbError),
}

/// The `(repo, ref, pipeline)` auto-cancel key for an event, or `None` for
/// events that shouldn't auto-cancel (cron/manual/api/…). Keyed by pipeline
/// (`pipeline` = its `.scarab/*.yaml` path) so a newer run of one pipeline
/// supersedes only older runs of the *same* pipeline on the same ref, not its
/// siblings (ADR-0011, 0032).
pub(crate) fn supersede_key(event: &scarab_forge::Event, pipeline: &str) -> Option<String> {
    use scarab_forge::Event;
    let repo = event.repo()?;
    let scope = match event {
        Event::Push { r#ref, .. } => r#ref.clone(),
        Event::PullRequest { number, .. } => format!("pr-{number}"),
        // A follow-up is keyed by its upstream's ref, so a newer chain on the
        // same branch or pull request cancels an older one, as a push does.
        Event::Upstream { r#ref, .. } if !r#ref.is_empty() => r#ref.clone(),
        _ => return None,
    };
    Some(format!("{}/{}:{scope}:{pipeline}", repo.owner, repo.name))
}

/// The ref/SHA to read the pipeline config at — the event's commit where
/// available (immutable, ADR-0032), else a branch/tag ref.
pub(crate) fn config_ref(event: &scarab_forge::Event) -> String {
    use scarab_forge::Event;
    match event {
        Event::Push { after, .. } => after.clone(),
        Event::PullRequest { head, .. } => head.clone(),
        // A tag or release, at the commit the server resolved its tag to
        // (GH 285); the tag itself only before that.
        Event::Tag { tag, sha, .. } | Event::Release { tag, sha, .. } => {
            if sha.is_empty() {
                format!("refs/tags/{tag}")
            } else {
                sha.clone()
            }
        }
        // A manual/api dispatch carries the resolved commit it runs against as
        // `sha` (ADR-0043): the config is read — and the Run pinned — at that
        // commit, exactly like Push reads at `after`. The symbolic `ref` is used
        // only for allowed_refs matching (see `Event::protection_ref`).
        Event::Manual { sha, .. } | Event::Api { sha, .. } | Event::Cron { sha, .. } => sha.clone(),
        // A follow-up builds the commit its upstream Run built.
        Event::Upstream { sha, .. } => sha.clone(),
        _ => "HEAD".to_string(),
    }
}

/// The resolved commit an event pinned to, for the run's `origin_sha` and
/// its `run.create` policy input's `trigger.sha`: the one list of the events
/// that carry a commit. A tag or release has the commit its tag was
/// resolved to (GH 285); a comment has none. The symbolic ref still lands in
/// `origin_ref` via [`Event::protection_ref`].
pub(crate) fn origin_sha(event: &scarab_forge::Event) -> Option<String> {
    use scarab_forge::Event;
    match event {
        Event::Push { after, .. } => Some(after.clone()),
        Event::PullRequest { head, .. } => Some(head.clone()),
        Event::Manual { sha, .. }
        | Event::Api { sha, .. }
        | Event::Cron { sha, .. }
        | Event::Upstream { sha, .. }
        | Event::Tag { sha, .. }
        | Event::Release { sha, .. } => Some(sha.clone()),
        Event::Comment { .. } => None,
    }
    .filter(|sha| !sha.is_empty())
}

/// The pull-request number for a `pull_request` event, for `origin_pr_number`.
pub(crate) fn origin_pr_number(event: &scarab_forge::Event) -> Option<i64> {
    match event {
        scarab_forge::Event::PullRequest { number, .. } => Some(*number as i64),
        _ => None,
    }
}

/// The PR **base** branch for a `pull_request` event, for `origin_pr_base`
/// (ADR-0057, the `base ← head` display). `None` for every other kind, and when
/// the payload carried no base ref.
pub(crate) fn origin_pr_base(event: &scarab_forge::Event) -> Option<String> {
    match event {
        scarab_forge::Event::PullRequest { base, .. } if !base.is_empty() => Some(base.clone()),
        _ => None,
    }
}

/// The PR **head** branch for a `pull_request` event, for `origin_pr_head`
/// (the runs list's `head → base`). `None` for every other kind, and when the
/// payload carried no head ref.
pub(crate) fn origin_pr_head(event: &scarab_forge::Event) -> Option<String> {
    match event {
        scarab_forge::Event::PullRequest { head_branch, .. } if !head_branch.is_empty() => {
            Some(head_branch.clone())
        }
        _ => None,
    }
}

/// The `.scarab/` Pipeline files of an event, read at its commit.
pub(crate) struct EventPipelines {
    /// Each file and its YAML. Libraries are kept: the caller skips them.
    pub(crate) files: Vec<(String, String)>,
    /// Every read either succeeded or the forge said the file is not there.
    /// `false` when a read failed some other way (a timeout, a `5xx`): the
    /// files are still used to trigger, as before, but the cron schedule
    /// index is not rewritten from an incomplete list (git-bug 5d5fc8a).
    pub(crate) complete: bool,
    /// `.scarab/` was listed: `false` when the listing itself failed.
    pub(crate) listed: bool,
    /// The files whose read failed.
    pub(crate) unread: Vec<String>,
}

/// The pauses before the second and third try of a forge read of the
/// Pipeline files that failed with [`Api`](scarab_forge::ForgeError::Api)
/// (a timeout, a `5xx`).
const PIPELINE_READ_RETRY_PAUSES: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(2),
];

/// `read` tried up to three times while it fails with
/// [`Api`](scarab_forge::ForgeError::Api), pausing
/// [`PIPELINE_READ_RETRY_PAUSES`] between tries. Any other answer is final.
pub(crate) async fn forge_read_retried<T, F, Fut>(
    mut read: F,
) -> Result<T, scarab_forge::ForgeError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, scarab_forge::ForgeError>>,
{
    for pause in PIPELINE_READ_RETRY_PAUSES {
        match read().await {
            Err(scarab_forge::ForgeError::Api(e)) => {
                tracing::debug!(error = %e, "forge read of the Pipeline files failed; retrying");
                tokio::time::sleep(pause).await;
            }
            answer => return answer,
        }
    }
    read().await
}

/// The event's `.scarab/` Pipeline files and their YAML, read at `git_ref`
/// (the event's commit, [`config_ref`], or the commit its delivery is pinned
/// to). An absent directory yields nothing (not an error); a file that
/// vanished between list and read is left out. A read that fails with
/// [`Api`](scarab_forge::ForgeError::Api) is tried three times
/// ([`forge_read_retried`]) before the list is marked incomplete.
pub(crate) async fn read_event_pipelines(
    forge: &dyn scarab_forge::ForgePort,
    event: &scarab_forge::Event,
    git_ref: &str,
) -> Result<EventPipelines, TriggerError> {
    let mut read = EventPipelines {
        files: Vec::new(),
        complete: true,
        listed: true,
        unread: Vec::new(),
    };
    let Some(repo) = event.repo() else {
        return Ok(read);
    };
    let entries =
        match forge_read_retried(|| forge.list_dir_at_ref(repo, git_ref, CONFIG_DIR)).await {
            Ok(e) => e,
            Err(scarab_forge::ForgeError::Api(_)) => {
                read.complete = false;
                read.listed = false;
                return Ok(read);
            }
            Err(e) => return Err(TriggerError::Forge(e)),
        };
    let mut paths: Vec<String> = entries
        .into_iter()
        .filter(|p| is_pipeline_file(p))
        .collect();
    paths.sort();
    for path in paths {
        let file = path.as_str();
        let bytes = match forge_read_retried(|| forge.read_file_at_ref(repo, git_ref, file)).await {
            Ok(b) => b,
            // A listed file that vanished between list and read → skip it.
            Err(scarab_forge::ForgeError::NotFound(_)) => continue,
            // A failed read skips the file too, as it always did, but the
            // list is no longer the whole of `.scarab/`.
            Err(scarab_forge::ForgeError::Api(_)) => {
                read.complete = false;
                read.unread.push(path.clone());
                continue;
            }
            Err(e) => return Err(TriggerError::Forge(e)),
        };
        let yaml = String::from_utf8(bytes).map_err(|_| TriggerError::NotUtf8)?;
        read.files.push((path, yaml));
    }
    Ok(read)
}

/// The web UI's page for a repository, `/<org>/<repo>`: its Runs list shows
/// the refused Runs.
pub(crate) fn repo_page_path(org: &str, project: &str) -> String {
    format!(
        "/{}/{}",
        scarab_pipeline::url_path_segment(org),
        scarab_pipeline::url_path_segment(project)
    )
}
