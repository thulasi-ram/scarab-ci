//! A dispatched Run: resolving the ref, reading the named pipeline at it,
//! and admitting it.

use scarab_engine::{Clock, Db, DbError, RunId, RunStartKey};

use crate::base::error::ApiError;
use crate::base::forge::logged_words;
use crate::govern::refusal::Refusal;
use crate::launch::admission::{
    admit_and_create_run, installed_libraries, prefetch_libs_and_compile, record_compile_failure,
    record_path_filter_note,
};
use crate::launch::given::files::{self, Claimant, FileDispatch, FileRefusal};
use crate::launch::given::secrets::{self, SecretRefusal};
use crate::launch::given::GivenInputs;
use crate::launch::governance::{Admission, AdmissionPorts, AdmissionRefusal};
use crate::launch::origin::{config_ref, is_pipeline_file, TriggerError, CONFIG_DIR};
use crate::launch::persist::{forge_delegation_trail, DispatchKind, PipelineRead, RunClaim};

/// Error dispatching a named pipeline (ADR-0043 "World B"). Distinct from
/// [`TriggerError`] so the HTTP layer can map each cause to a precise status and
/// a caller-facing, fail-closed message; a dispatch creates **no** run on any
/// error.
#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error(transparent)]
    Forge(scarab_forge::ForgeError),
    /// The forge could not say whether the resolved commit is fork code
    /// (ADR-0086 §9). Refused: a dispatch is never trusted by default.
    #[error("could not tell whether the commit is fork code: {0}")]
    ForkCheck(scarab_forge::ForgeError),
    /// A bare ref name that is both a branch and a tag of the repository.
    /// Refused rather than guessed: the recorded ref decides which
    /// Environment `allowed_refs` admit the Run.
    #[error(
        "`{0}` is both a branch and a tag of this repository: pass `refs/heads/{0}` or \
         `refs/tags/{0}`"
    )]
    AmbiguousRef(String),
    /// A `refs/heads/…` or `refs/tags/…` ref the repository does not have.
    #[error("the repository has no `{0}`; pass an existing branch or tag")]
    RefNotFound(String),
    /// No `.scarab` pipeline by that name exists at the resolved commit.
    #[error("no pipeline `{0}` found at the requested ref")]
    PipelineNotFound(String),
    /// A `pipeline` that is not a bare name, a file name or a `.scarab/`
    /// path of a file directly under `.scarab/` (pre-release review 0.14.0
    /// A1). Refused before anything is read.
    #[error(
        "`{0}` is not a Pipeline: pass its name (`deploy`), its file name (`deploy.yaml`) or \
         its path (`.scarab/deploy.yaml`)"
    )]
    NotAPipelineName(String),
    /// A bare name that both `.scarab/<name>.yaml` and `.scarab/<name>.yml`
    /// have. Refused rather than guessed (flow audit 0.14.0 L8).
    #[error(
        "`{0}` names both `.scarab/{0}.yaml` and `.scarab/{0}.yml`: pass the path of the one \
         to run"
    )]
    AmbiguousPipeline(String),
    #[error("config is not valid UTF-8")]
    NotUtf8,
    #[error("pipeline: {0}")]
    Pipeline(String),
    /// The pipeline does not opt into this dispatch trigger — no matching
    /// `on: manual` / `on: api` (ADR-0043 §4). Not dispatchable, fail-closed.
    #[error("pipeline `{pipeline}` is not dispatchable: it declares no matching `on: {kind}`")]
    NotDispatchable {
        pipeline: String,
        kind: &'static str,
    },
    /// A supplied launch parameter failed coercion/validation (ADR-0043 §6). The
    /// inner error carries the per-parameter detail the form renders.
    #[error("invalid launch parameters: {0}")]
    Params(scarab_pipeline::PipelineError),
    /// The dispatch ref is not permitted by the target Environment's allowed-refs
    /// (ADR-0043 §6) — the same guardrail a webhook deploy hits, fail-closed.
    /// A commit recorded as the ref matches no branch or tag pattern, so the
    /// message then says to dispatch a branch or tag.
    #[error("{}", ref_not_allowed(.0))]
    RefNotAllowed(String),
    /// The caller read the form at `read`, and the ref now points at `now`
    /// (git-bug b60d54e). Refused rather than run: the inputs the caller
    /// filled in were read from the Pipeline at `read`.
    #[error(
        "`{name}` moved to {} since the form was read at {}; read the form again",
        short(.now),
        short(.read)
    )]
    RefMoved {
        name: String,
        now: String,
        read: String,
    },
    /// `ref` names a commit (a short or full SHA, as typed) and `sha` names
    /// another: a malformed request, not a ref that moved.
    #[error(
        "`ref` is commit {} but `sha` is {}: pass the same commit, or a branch or tag as `ref`",
        short(.now),
        short(.read)
    )]
    ShaMismatch { now: String, read: String },
    /// A target Environment requires a reason for human dispatches (ADR-0057 §3)
    /// and none was supplied — the same admission guardrail a `require_reason`
    /// environment applies, fail-closed. Surfaces the violation to the dispatcher.
    #[error("{0}")]
    ReasonRequired(String),
    /// A deploy Pipeline under an Environment dispatched on fork code (GH
    /// 316): fork code gets none of the Environment's secrets or cloud
    /// identities, so the Run could neither push nor deploy, whoever
    /// approves it.
    #[error(
        "commit `{commit}` is not the head of a branch or tag of this repository and not in \
         its default branch's history, so it runs as code from a fork, and Environment \
         `{environment}` gives code from a fork no secrets and no cloud identity: this deploy \
         could not push or deploy. Dispatch a branch or tag of this repository that points at \
         the commit; a pull request from another repository cannot deploy"
    )]
    ForkCodeDeploy { commit: String, environment: String },
    /// The pipeline names an Environment its Org does not have (ADR-0071
    /// §10) — fail-closed; the message says who can fix it.
    #[error("{}", Refusal::UnknownEnvironment { org: (.org), project: (.project), environment: (.environment) })]
    UnknownEnvironment {
        org: String,
        project: String,
        environment: String,
    },
    /// The Environment does not admit this Project (ADR-0071 §2) —
    /// fail-closed; the message says who can fix it.
    #[error("{}", Refusal::NotEligible { org: (.org), project: (.project), environment: (.environment) })]
    NotEligible {
        org: String,
        project: String,
        environment: String,
    },
    /// A `run.create` Policy denied the Run (ADR-0075) — fail-closed; the
    /// message carries every deny and the recorded decision's id.
    #[error("{}", Refusal::PolicyDenied { decision_id: (.decision_id), messages: (.messages) })]
    PolicyDenied {
        decision_id: String,
        messages: Vec<String>,
    },
    /// The Run uses a yanked library version (ADR-0076 §6).
    #[error("{}", Refusal::LibraryYanked(.0))]
    LibraryYanked(Vec<String>),
    /// The Pipeline reads an `event` field the dispatch cannot give it
    /// (ADR-0076 §9).
    #[error("{}", Refusal::EventField(.0))]
    EventField(Vec<String>),
    /// A Step asks for a forge credential it may not have (ADR-0076 §9).
    #[error("{}", Refusal::ForgeToken(.0))]
    ForgeToken(Vec<String>),
    /// A Step asks for a sandbox its library is not trusted for (ADR-0018,
    /// amendment of 2026-11-12).
    #[error("{}", Refusal::Sandbox(.0))]
    Sandbox(Vec<String>),
    /// The repository's own Step asks for the registry credential (flow
    /// audit R2).
    #[error("{}", Refusal::RegistryCredential(.0))]
    RegistryCredential(Vec<String>),
    /// A Step asks for a cloud identity the Run cannot have (ADR-0090).
    #[error("{}", Refusal::CloudIdentity(.0))]
    CloudIdentity(Vec<String>),
    /// A library of the Run requires a permission it does not have (ADR 0099
    /// §6).
    #[error("{}", Refusal::LibraryPermission(.0))]
    LibraryPermission(Vec<String>),
    /// The Environment's approval-gate rule refuses the Run: a Step uses
    /// its authority with no `manual` gate upstream (ADR-0078 §3), or its
    /// approval gate has a `gate.approve_when` (ADR-0091 §2).
    #[error("{}", .0.join("; "))]
    ApprovalGate(Vec<String>),
    /// A file input's Upload was refused before any row of the Run (ADR
    /// 0096 §3).
    #[error(transparent)]
    File(FileRefusal),
    /// A secret input was refused before any row of the Run (ADR 0108).
    #[error(transparent)]
    Secret(SecretRefusal),
    /// The Run builds fork code, which gets no secret (ADR 0108 §3).
    #[error("{}", .0.join("; "))]
    SecretInput(Vec<String>),
    /// The Run's file could not be stored after its first row: the Run is
    /// Failed, and named.
    #[error("Run `{}` failed: the file could not be stored; nothing ran: {why}", run.0)]
    FileNotStored {
        run: RunId,
        why: String,
        claim_lost: bool,
    },
    /// A plugin gate names a connection the Run cannot use (ADR 0097 §2).
    #[error("{}", .0.join("; "))]
    PluginConnection(Vec<String>),
    /// A Step asks for a privilege, a `k8s_overlay` or a placement profile
    /// the Run may not have.
    #[error("{}", .0.join("; "))]
    StepPrivileges(Vec<String>),
    /// Another request with the same Idempotency key wrote its Run first;
    /// nothing of this one exists.
    #[error("another request with this Idempotency key started its Run first")]
    StartKeyHeld,
    #[error(transparent)]
    Db(DbError),
}

impl From<DispatchError> for ApiError {
    fn from(e: DispatchError) -> Self {
        match e {
            // A DB failure is a 500; everything else is a caller-facing 4xx
            // (fail-closed, no run created).
            DispatchError::Db(d) | DispatchError::File(FileRefusal::Db(d)) => ApiError::from(d),
            DispatchError::StartKeyHeld => ApiError::IdempotencyKeyInProgress,
            DispatchError::PipelineNotFound(_) => ApiError::NotFound,
            DispatchError::File(refused @ FileRefusal::App) => {
                ApiError::Denied(refused.to_string())
            }
            DispatchError::File(FileRefusal::AgentReuse(why)) => ApiError::Denied(why),
            DispatchError::File(claimed @ FileRefusal::Claimed { .. }) => {
                ApiError::Conflict(claimed.to_string())
            }
            DispatchError::File(FileRefusal::Deleted(why)) => ApiError::Gone(why),
            DispatchError::File(FileRefusal::Unavailable(why)) => ApiError::Unavailable(why),
            DispatchError::Secret(refused @ SecretRefusal::NotAPerson(_)) => {
                ApiError::Denied(refused.to_string())
            }
            DispatchError::Secret(refused @ SecretRefusal::Unavailable) => {
                ApiError::Unavailable(refused.to_string())
            }
            // After the first row: the Run is Failed. Coded, so a client can
            // tell a lost Upload from a Depot outage.
            not_stored @ DispatchError::FileNotStored { claim_lost, .. } => ApiError::Coded {
                status: if claim_lost {
                    axum::http::StatusCode::CONFLICT
                } else {
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                },
                code: if claim_lost {
                    DISPATCH_UPLOAD_NOT_CLAIMED
                } else {
                    DISPATCH_FILE_NOT_STORED
                },
                message: not_stored.to_string(),
            },
            // ADR-0071 §2, §10: the caller may dispatch, but the Environment
            // does not let this Project deploy — a policy refusal (403) with
            // the actionable text, not a malformed request.
            // The ref moved since the caller read the form: a conflict with
            // the repository's state now, not a malformed request.
            // Coded, so a client that read a form can offer to read it again
            // for this 409 and for no other.
            moved @ DispatchError::RefMoved { .. } => ApiError::Coded {
                status: axum::http::StatusCode::CONFLICT,
                code: DISPATCH_REF_MOVED,
                message: moved.to_string(),
            },
            refused @ (DispatchError::UnknownEnvironment { .. }
            | DispatchError::ForkCodeDeploy { .. }
            | DispatchError::NotEligible { .. }
            | DispatchError::PolicyDenied { .. }
            | DispatchError::LibraryYanked(_)
            | DispatchError::ForgeToken(_)
            | DispatchError::Sandbox(_)
            | DispatchError::RegistryCredential(_)
            | DispatchError::CloudIdentity(_)
            | DispatchError::LibraryPermission(_)
            | DispatchError::ApprovalGate(_)
            | DispatchError::PluginConnection(_)
            | DispatchError::SecretInput(_)
            | DispatchError::StepPrivileges(_)) => ApiError::Denied(refused.to_string()),
            DispatchError::Forge(e) => ApiError::BadRequest(logged_words(&e)),
            other => ApiError::BadRequest(other.to_string()),
        }
    }
}

impl From<TriggerError> for DispatchError {
    fn from(e: TriggerError) -> Self {
        match e {
            TriggerError::Forge(f) => DispatchError::Forge(f),
            TriggerError::Pipeline(m) => DispatchError::Pipeline(m),
            TriggerError::NotUtf8 => DispatchError::NotUtf8,
            TriggerError::ReasonRequired(m) => DispatchError::ReasonRequired(m),
            TriggerError::FileNotStored {
                run,
                why,
                claim_lost,
            } => DispatchError::FileNotStored {
                run,
                why,
                claim_lost,
            },
            TriggerError::Db(d) => DispatchError::Db(d),
        }
    }
}

/// The refusal text for a ref `allowed_refs` does not admit. A recorded ref
/// that is not a `refs/` ref is a commit (the UI sent one before git-bug
/// b60d54e), and a commit matches no branch or tag pattern.
fn ref_not_allowed(sym: &str) -> String {
    let mut text = format!("ref `{sym}` is not allowed to deploy to this environment");
    if !sym.starts_with("refs/") {
        text.push_str(
            ": a commit matches no branch or tag pattern; dispatch the branch or tag \
             instead",
        );
    }
    text
}

/// The `code` of the 409 a dispatch answers when its ref moved since the
/// caller read the form ([`DispatchError::RefMoved`]).
pub const DISPATCH_REF_MOVED: &str = "dispatch_ref_moved";

/// The `code` of the 409 a dispatch answers when its Run, once created,
/// could not claim an Upload it names: another Run took it, it expired, or
/// the Run's creation ended. That Run is Failed
/// ([`DispatchError::FileNotStored`]).
pub const DISPATCH_UPLOAD_NOT_CLAIMED: &str = "upload_not_claimed";

/// The `code` of the 503 a dispatch answers when the Data Depot did not
/// store its file: the Run is Failed ([`DispatchError::FileNotStored`]).
pub const DISPATCH_FILE_NOT_STORED: &str = "file_not_stored";

/// The commit `typed` resolves to, as a dispatch of it would pin
/// ([`resolve_dispatch_ref`]). The run form (the pipeline catalog and one
/// pipeline's interface) reads at this commit, so the form and a dispatch
/// of the same ref always agree, `refs/heads/<name>` included.
pub(crate) async fn resolve_ref_commit(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    typed: &str,
) -> Result<String, DispatchError> {
    Ok(resolve_dispatch_ref(forge, repo, typed).await?.sha)
}

/// A commit SHA's first 7 characters, as the forge and the UI show it.
fn short(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

/// The ref as the person named it: a branch or tag without its `refs/heads/`
/// or `refs/tags/` prefix.
fn ref_display_name(sym: &str) -> &str {
    sym.strip_prefix("refs/heads/")
        .or_else(|| sym.strip_prefix("refs/tags/"))
        .unwrap_or(sym)
}

/// What a dispatch's typed ref resolved to ([`resolve_dispatch_ref`]).
pub(crate) struct DispatchRef {
    /// The symbolic ref the Run records, which `allowed_refs` matches.
    pub(crate) sym: String,
    /// The commit the Run runs.
    pub(crate) sha: String,
    /// `sha` was read from the branch or tag `sym` names, so that ref names
    /// the commit and the dispatch is the repository's own code (ADR-0086
    /// §9) without asking the forge again.
    named: bool,
}

/// The symbolic ref a dispatch records, for Environment `allowed_refs`
/// matching (ADR-0037), and the commit it runs, from the ref the caller
/// typed, trimmed as [`dispatch_is_fork_code`] trims it:
/// - `HEAD` → the default branch the forge reports, `refs/heads/<name>`, at
///   that branch's commit;
/// - `refs/heads/<name>` or `refs/tags/<name>` → taken verbatim, at the
///   commit that branch or tag points at; one the repository does not have
///   is refused ([`DispatchError::RefNotFound`]);
/// - any other fully-qualified ref (`refs/pull/…`) → taken verbatim, at the
///   commit the forge resolves it to;
/// - a 40-char lowercase-hex string (a raw commit SHA) → taken verbatim, so it
///   does not match a branch glob;
/// - a bare name → the kind of ref that has the name: `refs/heads/<name>` for
///   a branch, `refs/tags/<name>` for a tag, at that ref's commit. A name that
///   is both is refused ([`DispatchError::AmbiguousRef`]). A name that is
///   neither (a short SHA, `pull/7/head`) records the commit the forge
///   resolves it to, which matches no branch or tag glob.
///
/// A forge error during a branch or tag lookup refuses the dispatch. The
/// recorded ref and the commit always come from the same ref: before this,
/// a bare name was recorded as a branch whatever the forge resolved it to,
/// so a tag named `release/x` passed `allowed_refs` for
/// `refs/heads/release/*`.
pub(crate) async fn resolve_dispatch_ref(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    typed: &str,
) -> Result<DispatchRef, DispatchError> {
    use scarab_forge::{ForgeError, RefKind};
    let typed = typed.trim();
    let lookup = |kind: RefKind, name: String| async move {
        forge
            .ref_commit(repo, kind, &name)
            .await
            .map_err(DispatchError::Forge)
    };
    let named = |sym: String, sha: String| DispatchRef {
        sym,
        sha,
        named: true,
    };
    if typed == "HEAD" {
        let branch = forge
            .default_branch(repo)
            .await
            .map_err(DispatchError::Forge)?;
        let sha = lookup(RefKind::Branch, branch.clone())
            .await?
            .ok_or_else(|| {
                DispatchError::Forge(scarab_forge::ForgeError::NotFound(format!(
                    "the default branch `{branch}`"
                )))
            })?;
        return Ok(named(format!("refs/heads/{branch}"), sha));
    }
    let qualified = [
        ("refs/heads/", RefKind::Branch),
        ("refs/tags/", RefKind::Tag),
    ]
    .into_iter()
    .find_map(|(prefix, kind)| typed.strip_prefix(prefix).map(|name| (kind, name)));
    if let Some((kind, name)) = qualified {
        return match lookup(kind, name.to_string()).await? {
            Some(sha) => Ok(named(typed.to_string(), sha)),
            None => Err(DispatchError::RefNotFound(typed.to_string())),
        };
    }
    let is_raw_sha = typed.len() == 40
        && typed
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    let sym = if typed.starts_with("refs/") || is_raw_sha {
        Some(typed.to_string())
    } else {
        let branch = lookup(RefKind::Branch, typed.to_string()).await?;
        let tag = lookup(RefKind::Tag, typed.to_string()).await?;
        match (branch, tag) {
            (Some(_), Some(_)) => return Err(DispatchError::AmbiguousRef(typed.to_string())),
            (Some(sha), None) => return Ok(named(format!("refs/heads/{typed}"), sha)),
            (None, Some(sha)) => return Ok(named(format!("refs/tags/{typed}"), sha)),
            // Recorded as the commit itself, below.
            (None, None) => None,
        }
    };
    // An adapter answers a name that does not exist with the forge's own
    // error, as it does an outage, so the caller is told of both.
    let sha = forge
        .latest_commit(repo, typed)
        .await
        .map_err(|e| {
            DispatchError::Forge(match e {
                ForgeError::Api(_) => {
                    tracing::warn!(error = %e, "dispatch: the forge gave no commit for a ref");
                    ForgeError::NotFound(format!(
                        "a commit for `{typed}` (it does not exist, or the forge did not answer)"
                    ))
                }
                e => e,
            })
        })?
        .sha;
    Ok(DispatchRef {
        sym: sym.unwrap_or_else(|| sha.clone()),
        sha,
        named: false,
    })
}

/// Whether a dispatch of `typed`, which resolved to `at`, runs fork code
/// (ADR-0086 §9). A commit read from the branch or tag the Run records is
/// the repository's own code, as [`dispatch_is_fork_code`] would find with
/// the same lookup. Any other is asked about, for the ref the Run records
/// when that is a `refs/` ref, else for the typed spelling.
pub(crate) async fn runs_fork_code(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    typed: &str,
    at: &DispatchRef,
) -> Result<bool, scarab_forge::ForgeError> {
    if at.named {
        return Ok(false);
    }
    let fork_ref = if at.sym.starts_with("refs/") {
        &at.sym
    } else {
        typed
    };
    dispatch_is_fork_code(forge, repo, fork_ref, &at.sha).await
}

/// Whether a dispatch's resolved commit is **fork code** (ADR-0086 §9).
///
/// Decided on the commit the forge resolved, never on the spelling the caller
/// typed, because a forge resolves many spellings (a short or upper-case SHA,
/// `pull/5/head`, `refs/pull/5/merge`) to a commit. The commit is the
/// repository's own code only when:
///
/// - the typed ref names a branch or tag of the repository (`main`,
///   `refs/heads/main`, `refs/tags/v1`, or `HEAD` for the default branch) and
///   the forge lists that branch or tag at this commit; or
/// - it is `refs/pull/<n>/head`, the forge says pull request `n`'s head is a
///   branch of this repository at this commit, and that branch is listed there
///   (an AGit pull request has no such branch).
///
/// - or, typed as anything but a pull request or another `refs/…` ref (a
///   SHA, in practice), the commit is in the history of the default branch
///   (GH 316): an older `main` commit.
///
/// Everything else is fork code: another repository's pull request, any other
/// `refs/…` ref, a SHA that is in no branch or tag above. A forge error is
/// returned, so the dispatch is refused rather than trusted.
pub async fn dispatch_is_fork_code(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    typed_ref: &str,
    sha: &str,
) -> Result<bool, scarab_forge::ForgeError> {
    use scarab_forge::RefKind;
    let typed = typed_ref.trim();
    if let Some(number) = typed
        .strip_prefix("refs/pull/")
        .and_then(|rest| rest.strip_suffix("/head"))
        .and_then(|n| n.parse::<u64>().ok())
    {
        let origin = forge.pull_request_origin(repo, number).await?;
        if !origin.same_repository
            || origin.head_sha != sha
            || !scarab_forge::pull_request_head_is_branch(&origin.head_branch)
        {
            return Ok(true);
        }
        let named =
            ref_names_commit(forge, repo, &origin.head_branch, Some(RefKind::Branch), sha).await?;
        return Ok(!named);
    }
    let (name, kind) = if typed == "HEAD" {
        (forge.default_branch(repo).await?, Some(RefKind::Branch))
    } else if let Some(branch) = typed.strip_prefix("refs/heads/") {
        (branch.to_string(), Some(RefKind::Branch))
    } else if let Some(tag) = typed.strip_prefix("refs/tags/") {
        (tag.to_string(), Some(RefKind::Tag))
    } else if typed.starts_with("refs/") || typed.is_empty() {
        return Ok(true);
    } else {
        (typed.to_string(), None)
    };
    if ref_names_commit(forge, repo, &name, kind, sha).await? {
        return Ok(false);
    }
    Ok(!in_default_branch(forge, repo, sha).await?)
}

/// Whether `sha` is in the history of the repository's default branch (GH
/// 316). Only a person who could also make the commit a branch head can merge
/// it there, so it is the repository's code as much as a branch head is: an
/// older commit of `main` dispatched to roll a deploy back. A forge that
/// cannot name its default branch keeps such a commit fork code.
async fn in_default_branch(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    sha: &str,
) -> Result<bool, scarab_forge::ForgeError> {
    let branch = match forge.default_branch(repo).await {
        Ok(branch) => branch,
        Err(scarab_forge::ForgeError::Unsupported(_)) => return Ok(false),
        Err(e) => return Err(e),
    };
    forge.commit_in_branch(repo, &branch, sha).await
}

/// Whether the branch or tag called exactly `name` (of `kind`, when given)
/// points at `sha`. One single-ref lookup per kind asked
/// ([`ForgePort::ref_commit`](scarab_forge::ForgePort::ref_commit)): the
/// branch first, then the tag, when `kind` is not given.
async fn ref_names_commit(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    name: &str,
    kind: Option<scarab_forge::RefKind>,
    sha: &str,
) -> Result<bool, scarab_forge::ForgeError> {
    use scarab_forge::RefKind;
    let kinds = match kind {
        Some(kind) => vec![kind],
        None => vec![RefKind::Branch, RefKind::Tag],
    };
    for kind in kinds {
        if forge.ref_commit(repo, kind, name).await?.as_deref() == Some(sha) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Candidate `.scarab` paths a dispatch `pipeline` identifier resolves to: a
/// path `.scarab/<file>` is that file; a file name (`deploy.yaml`) is the
/// file of that name under `.scarab/`; a bare name maps to
/// `.scarab/<name>.yaml` and `.scarab/<name>.yml`. A Pipeline is a
/// `.yaml`/`.yml` file directly under `.scarab/` (what discovery and the
/// catalog read), so anything else is refused
/// ([`DispatchError::NotAPipelineName`]): another directory, an empty, `.`
/// or `..` segment, and a `?`, `#`, `%`, `\` or control character, which
/// the forge URL the name goes into would read as more than a file name
/// (pre-release review 0.14.0 A1).
fn dispatch_candidate_paths(pipeline: &str) -> Result<Vec<String>, DispatchError> {
    let file = pipeline
        .strip_prefix(&format!("{CONFIG_DIR}/"))
        .filter(|file| is_pipeline_file(file))
        .unwrap_or(pipeline);
    let plain = !file.is_empty()
        && file != "."
        && file != ".."
        && !file
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '?' | '#' | '%'));
    if !plain {
        return Err(DispatchError::NotAPipelineName(pipeline.to_string()));
    }
    Ok(if is_pipeline_file(file) {
        vec![format!("{CONFIG_DIR}/{file}")]
    } else {
        vec![
            format!("{CONFIG_DIR}/{file}.yaml"),
            format!("{CONFIG_DIR}/{file}.yml"),
        ]
    })
}

/// Read the authored YAML of a named pipeline at a resolved commit
/// ([`dispatch_candidate_paths`]). Returns the `(path, yaml)` that resolved;
/// [`DispatchError::PipelineNotFound`] when the forge says no candidate is
/// there, and [`DispatchError::AmbiguousPipeline`] when a bare name finds both
/// a `.yaml` and a `.yml`. Only the forge's "not found" reads as absent: any
/// other forge error is returned, never read as a missing pipeline (flow audit
/// 0.14.0 L8). Shared by [`dispatch_run`] (before compile+admit) and the
/// interface describe endpoint (before compile-for-interface) so both address
/// a pipeline identically.
pub(crate) async fn read_named_pipeline(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    sha: &str,
    pipeline: &str,
) -> Result<(String, String), DispatchError> {
    let mut found: Option<(String, Vec<u8>)> = None;
    for candidate in dispatch_candidate_paths(pipeline)? {
        match forge.read_file_at_ref(repo, sha, &candidate).await {
            Ok(bytes) if found.is_none() => found = Some((candidate, bytes)),
            Ok(_) => return Err(DispatchError::AmbiguousPipeline(pipeline.to_string())),
            Err(scarab_forge::ForgeError::NotFound(_)) => continue,
            Err(e) => return Err(DispatchError::Forge(e)),
        }
    }
    let (path, bytes) =
        found.ok_or_else(|| DispatchError::PipelineNotFound(pipeline.to_string()))?;
    let yaml = String::from_utf8(bytes).map_err(|_| DispatchError::NotUtf8)?;
    Ok((path, yaml))
}

/// Dispatch a single named pipeline at a repo + ref — the manual/api trigger
/// path (ADR-0043 "World B"), the sibling of [`trigger_run_from_event`]. Both
/// share the read-at-ref → compile ([`prefetch_libs_and_compile`]) and
/// admission → create ([`admit_and_create_run`]) primitives, so a dispatched
/// deploy inherits Environment governance identically to a webhook deploy.
///
/// The flow: resolve `ref` to a concrete commit SHA (`forge.latest_commit`),
/// read and compile the **named** pipeline at that SHA (the Run pins to it,
/// reproducible and self-describing per ADR-0022), require the compiled pipeline
/// to opt in via a matching `on: manual` / `on: api` (else
/// [`DispatchError::NotDispatchable`]), resolve the supplied `params` against the
/// declared interface **fail-closed** before any run exists (else
/// [`DispatchError::Params`]), then create the run through the shared admission
/// path, freezing the resolved params on it.
///
/// A dispatch is a *trigger, never authority* (§6): there is no gate-bypass — a
/// disallowed ref, a missing approver, a wait timer all bite exactly as they
/// would on a webhook deploy.
#[allow(clippy::too_many_arguments)] // the dispatch coordinates are irreducible
pub async fn dispatch_run(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    actor: String,
    repo: scarab_forge::RepoRef,
    r#ref: String,
    pipeline: String,
    params: std::collections::BTreeMap<String, serde_json::Value>,
    kind: DispatchKind,
    reason: Option<String>,
) -> Result<RunId, DispatchError> {
    dispatch_run_via(
        forge, db, clock, ports, actor, repo, r#ref, pipeline, params, kind, reason, None, None,
        None, None,
    )
    .await
}

/// [`dispatch_run`], recording `via`, how the dispatch arrived when a
/// PrincipalToken made it (ADR-0086 §6), on the dispatch event and the Run.
///
/// `read_at` is the commit the caller read the Pipeline's form at, when it
/// says: a ref that resolves to any other commit is refused
/// ([`DispatchError::RefMoved`]) before anything is read or recorded, so the
/// inputs filled in from that form never run against other config.
///
/// `claimant` is the person dispatching, who may name their Uploads for the
/// Pipeline's file inputs (ADR 0096 §3) and give its secret inputs (ADR
/// 0108). `None` (a caller with no request behind it): a Pipeline with either
/// is refused.
///
/// `key` is the request's Idempotency key, which the Run holds from its first
/// write: [`DispatchError::StartKeyHeld`] when another Run has it.
#[allow(clippy::too_many_arguments)] // the dispatch coordinates are irreducible
pub async fn dispatch_run_via(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    actor: String,
    repo: scarab_forge::RepoRef,
    r#ref: String,
    pipeline: String,
    params: std::collections::BTreeMap<String, serde_json::Value>,
    kind: DispatchKind,
    reason: Option<String>,
    via: Option<scarab_engine::DelegationTrail>,
    read_at: Option<&str>,
    claimant: Option<&Claimant>,
    key: Option<&RunStartKey>,
) -> Result<RunId, DispatchError> {
    // Resolve the dispatch ref to the symbolic ref the Run records and a
    // concrete commit, both from the same ref — the form and the run see
    // byte-identical config (no branch-moved skew), and the Run is
    // reproducible (ADR-0043 §4). Config is read and pinned at the commit,
    // while allowed_refs (ADR-0037) matches the symbolic ref.
    // A name that is no Pipeline file is refused before the forge is asked.
    dispatch_candidate_paths(&pipeline)?;
    let at = resolve_dispatch_ref(forge, &repo, &r#ref).await?;
    // The pinned commit reaches `git fetch` in the clone container as an
    // argument; a forge answer that is not a hex SHA never becomes a Run.
    if !scarab_forge::is_commit_sha(&at.sha) {
        return Err(DispatchError::Forge(scarab_forge::ForgeError::Api(
            "the forge resolved the ref to a value that is not a commit SHA".into(),
        )));
    }
    if let Some(read) = read_at.filter(|read| *read != at.sha) {
        // A branch, tag or other `refs/` ref can move; a commit cannot, so
        // a commit `ref` (a short SHA) other than `sha` is a mistake.
        return Err(if at.sym.starts_with("refs/") {
            DispatchError::RefMoved {
                name: ref_display_name(&at.sym).to_string(),
                now: at.sha,
                read: read.to_string(),
            }
        } else {
            DispatchError::ShaMismatch {
                now: at.sha,
                read: read.to_string(),
            }
        });
    }
    let dispatched_sha = at.sha.clone();
    // Fork code (ADR-0086 §9): decided on the resolved commit, before anything
    // is read at it. A forge that cannot answer refuses the dispatch; it is
    // never trusted by default.
    let fork = runs_fork_code(forge, &repo, &r#ref, &at)
        .await
        .map_err(DispatchError::ForkCheck)?;
    let DispatchRef { sym, sha, .. } = at;

    // Read the named pipeline at the resolved commit.
    let (path, yaml) = read_named_pipeline(forge, &repo, &sha, &pipeline).await?;

    // Compile at the resolved commit (transitive `invoke:` libraries pre-fetched
    // there) — the shared read-at-ref → compile primitive.
    let installed = installed_libraries(ports.libraries, ports.plugins, &repo.owner)
        .await
        .map_err(DispatchError::Db)?;
    let compiled = prefetch_libs_and_compile(forge, &repo, &sha, &yaml, &installed).await;

    // Build the repo+ref-aware event with the symbolic ref resolved above. A
    // user who dispatches a SHA gets a SHA-shaped symbolic ref, which does not
    // match a branch-scoped Environment.
    // The optional dispatch reason (ADR-0057 §3) rides the Event as the run
    // Headline. The endpoint stays dumb — accept + stamp, no requiredness check
    // (that is an Environment ProtectionRule at admission, thread D). Excluded
    // from `context()`, so it never reaches trigger-matching / interpolation.
    let event = kind.into_event(
        actor,
        repo,
        sym,
        sha,
        reason,
        fork,
        via.as_ref().map(forge_delegation_trail),
    );
    let ir = record_compile_failure(db, clock, &event, &path, compiled).await?;
    // The `when:` context: a dispatch has no changed paths, so
    // `event.changed_paths_known` reads `false` here as on a push whose list
    // is unknown.
    let ctx = event.when_context();

    // Opt-in (ADR-0043 §4): the pipeline is dispatchable only if it declares a
    // matching `on: manual` / `on: api` (a `when:` on that trigger is honoured
    // too). No opt-in ⇒ not dispatchable, fail-closed, no run.
    let dispatchable = scarab_pipeline::matches_trigger(&ir, kind.trigger_kind().as_str(), &ctx)
        .map_err(|e| DispatchError::Pipeline(e.to_string()))?;
    if !dispatchable {
        return Err(DispatchError::NotDispatchable {
            pipeline,
            kind: kind.trigger_kind().as_str(),
        });
    }
    // A deploy under an Environment can do nothing as fork code: refused
    // here rather than sent through its approvals to a push that pushes
    // nothing (GH 316).
    if let Some(environment) = ir.environment.as_ref().filter(|_| fork && ir.is_deploy()) {
        return Err(DispatchError::ForkCodeDeploy {
            commit: short(&dispatched_sha).to_string(),
            environment: environment.clone(),
        });
    }

    // Only a person gives a secret (ADR 0108 §7).
    secrets::refuse_unless_a_person(&ir, claimant).map_err(DispatchError::Secret)?;
    // Validate launch parameters against the declared interface BEFORE creating
    // the run (ADR-0043 §6): coerce to declared types, apply defaults, run each
    // `validate:` predicate, reject unknown/missing — all fail-closed. A bad
    // supply creates **no** run.
    let resolved = scarab_pipeline::params::resolve_params(&ir.interface, &params)
        .map_err(DispatchError::Params)?;
    // A file input's Upload or reused Run file, checked before any row of
    // the Run (ADR 0096 §3, §7): whose it is, its size, and its bytes.
    // `resolved` holds each file input's path, which every check below
    // reads.
    let files = files::check(
        db,
        ports.file_storage,
        ports.connections,
        claimant,
        FileDispatch::new(
            event
                .repo()
                .expect("a dispatch event always carries its repository"),
            &path,
            &ir,
            &params,
            clock.now().await,
        ),
    )
    .await
    .map_err(DispatchError::File)?;
    // The secret inputs, which `resolved` does not hold.
    let secrets = secrets::check(ports.sealer, &ir, &params).map_err(DispatchError::Secret)?;

    // Step-level `when:` guards, applied at creation exactly as the webhook path
    // does (ADR-0033, 0093).
    let guarded_off = scarab_pipeline::GuardedOff::by_when(&ir, &ctx, &resolved)
        .map_err(|e| DispatchError::Pipeline(e.to_string()))?;

    // Create the run through the shared admission path (Environment
    // eligibility and protection, privilege admission), freezing the resolved
    // params. A refusal is a fail-closed error here (the webhook path skips the
    // pipeline; a dispatch is an explicit, answerable request).
    let refusal = match admit_and_create_run(
        forge,
        db,
        clock,
        ports,
        &event,
        &ir,
        &path,
        PipelineRead {
            yaml: &yaml,
            sha: Some(&dispatched_sha),
        },
        &guarded_off,
        Some(&resolved),
        RunClaim::start_key(key),
        GivenInputs {
            files: files.as_ref(),
            secrets: secrets.as_ref(),
        },
    )
    .await?
    {
        Admission::Created(run) => {
            let kind = kind.trigger_kind();
            record_path_filter_note(
                db,
                clock,
                &run,
                &ir,
                kind.as_str(),
                &ctx,
                &resolved,
                &event.changed_paths(),
            )
            .await;
            return Ok(run);
        }
        Admission::Refused(refusal) => refusal,
        // All a dispatch claims is its Idempotency key.
        Admission::Claimed => return Err(DispatchError::StartKeyHeld),
        Admission::Ended(_) => return Err(DispatchError::Db(DbError::Conflict)),
    };
    let repo = event
        .repo()
        .expect("a dispatch event always carries its repository");
    Err(match refusal {
        // Report the symbolic ref the launcher named (what allowed_refs is matched
        // against), not the opaque resolved commit.
        AdmissionRefusal::RefNotAllowed => DispatchError::RefNotAllowed(
            event.protection_ref().unwrap_or_else(|| config_ref(&event)),
        ),
        AdmissionRefusal::UnknownEnvironment { environment } => DispatchError::UnknownEnvironment {
            org: repo.owner.clone(),
            project: repo.name.clone(),
            environment,
        },
        AdmissionRefusal::NotEligible { environment } => DispatchError::NotEligible {
            org: repo.owner.clone(),
            project: repo.name.clone(),
            environment,
        },
        AdmissionRefusal::PolicyDenied {
            decision_id,
            messages,
        } => DispatchError::PolicyDenied {
            decision_id,
            messages,
        },
        AdmissionRefusal::LibraryYanked { messages } => DispatchError::LibraryYanked(messages),
        AdmissionRefusal::EventField { messages } => DispatchError::EventField(messages),
        AdmissionRefusal::ForgeToken { messages } => DispatchError::ForgeToken(messages),
        AdmissionRefusal::Sandbox { messages } => DispatchError::Sandbox(messages),
        AdmissionRefusal::RegistryCredential { messages } => {
            DispatchError::RegistryCredential(messages)
        }
        AdmissionRefusal::CloudIdentity { messages } => DispatchError::CloudIdentity(messages),
        AdmissionRefusal::LibraryPermission { messages } => {
            DispatchError::LibraryPermission(messages)
        }
        AdmissionRefusal::ApprovalGate { messages } => DispatchError::ApprovalGate(messages),
        AdmissionRefusal::FileInput { messages } => {
            DispatchError::File(FileRefusal::Invalid(messages.join("; ")))
        }
        AdmissionRefusal::SecretInput { messages } => DispatchError::SecretInput(messages),
        AdmissionRefusal::PluginConnection { messages } => {
            DispatchError::PluginConnection(messages)
        }
        AdmissionRefusal::StepPrivileges { messages } => DispatchError::StepPrivileges(messages),
    })
}
