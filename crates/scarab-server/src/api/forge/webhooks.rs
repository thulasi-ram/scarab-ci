//! Webhook deliveries from GitHub and Forgejo: one delivery at a time per
//! slot, each tried once, turned into Runs by the launch path.

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use scarab_engine::{DbError, Timestamp};

use crate::api::forge::connections::delivery_assign_refusal;
use crate::api::forge::repo_identity;
use crate::base::error::ApiError;
use crate::base::forge::webhook_secrets;
use crate::base::orgs::{org_name_problem, GITHUB_API_BASE, GITHUB_APP_CREDENTIAL_REF};
use crate::launch::origin::{config_ref, forge_read_retried, read_event_pipelines, TriggerError};
use crate::launch::schedules;
use crate::launch::trigger::{trigger_runs_from_files, DeliveryHead, DeliveryRun, TriggerOutcome};
use crate::state::AppState;

/// A verified delivery must carry its id when a registry is wired: without
/// one it could not be deduplicated. GitHub sends `X-GitHub-Delivery` and
/// Forgejo `X-Forgejo-Delivery` / `X-Gitea-Delivery` on every delivery, so
/// only a hand-made request lacks it. With no registry (dev) nothing is
/// deduplicated and no id is needed.
///
/// An id that starts with [`HOOK_MOVE_ID_PREFIX`] is refused on every
/// endpoint: those ids are the server's own ([`moving_hook_try_id`]), and
/// the signature covers only the body, so a sender holding any connection's
/// secret could otherwise record a delivery under another connection's
/// move id and have the real copies of that event answered as duplicates.
/// Forgejo and GitHub send UUIDs.
///
/// An id with a `:` is refused too (pre-release review 0.14.0 C-12): a
/// connection's endpoint records a delivery as `{connection}:{id}`
/// ([`connection_try_id`]), so a sender holding the shared or the GitHub
/// secret could otherwise record, ahead of it, the id a connection's
/// delivery will be recorded under.
fn require_delivery_id(st: &AppState, delivery_id: &str) -> Result<(), ApiError> {
    if st.connections.is_some() && delivery_id.is_empty() {
        return Err(ApiError::BadRequest("missing delivery id".into()));
    }
    if delivery_id.starts_with(HOOK_MOVE_ID_PREFIX) {
        return Err(ApiError::BadRequest(format!(
            "a delivery id may not start with `{HOOK_MOVE_ID_PREFIX}`"
        )));
    }
    if delivery_id.contains(':') {
        return Err(ApiError::BadRequest(
            "a delivery id may not contain `:`".into(),
        ));
    }
    Ok(())
}

/// The id a delivery on connection `connection`'s endpoint is recorded
/// under (flow audit 0.14.0 L28): the registry keys deliveries by forge and
/// id, so a sender holding one connection's secret could otherwise record,
/// ahead of it, the id of a delivery another connection's Forgejo will
/// send. The connection id is percent-encoded, so it holds no `:`, and no
/// sender's id does ([`require_delivery_id`]): the key names one
/// connection and one delivery, and is not a move id
/// ([`HOOK_MOVE_ID_PREFIX`]), whatever a config-declared connection is
/// called.
fn connection_try_id(connection: &str, delivery_id: &str) -> String {
    format!(
        "{}:{delivery_id}",
        scarab_forge::encode_url_component(connection)
    )
}

/// The ids `conn`'s deliveries are recorded under (flow audit 0.18.0 L6),
/// for its "last delivery": a registered GitHub App's
/// ([`app_try_id`]), whichever of its installations a delivery is for; the
/// sender's id alone on `/webhooks/github` for the server's App and token
/// connections, so those share one; a Forgejo connection's own endpoint
/// ([`connection_try_id`]) and its hook moves ([`moving_hook_try_id`]). A
/// delivery to the shared `/webhooks/forgejo` names no connection and
/// counts for none.
pub(crate) fn connection_delivery_ids(
    conn: &scarab_forge::ForgeConnection,
) -> scarab_forge::DeliveryIds {
    let prefixes = match conn.kind {
        scarab_forge::ForgeKind::GitHub => match scarab_forge::github_app_of(conn) {
            Some(app) => vec![app_try_id(app, "")],
            None => vec![String::new()],
        },
        scarab_forge::ForgeKind::Forgejo => vec![
            connection_try_id(&conn.id, ""),
            format!("{HOOK_MOVE_ID_PREFIX}{}:", conn.id),
        ],
    };
    scarab_forge::DeliveryIds::new(prefixes)
}

/// What every id the server records a delivery under during a hook move
/// starts with ([`moving_hook_try_id`]); no sender's delivery id may
/// ([`require_delivery_id`]).
const HOOK_MOVE_ID_PREFIX: &str = "hook-move:";

/// The answer to a delivery whose id was already recorded.
fn duplicate_delivery() -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::OK,
        Json(serde_json::json!({ "ignored": "duplicate delivery" })),
    )
}

/// A try that read nothing because the forge could not be read: the
/// delivery stays unfinished, so a redelivery (an operator's, from the
/// forge's webhook page) is processed, and the answer is 502.
fn refuse_unread_delivery(
    forge: scarab_forge::ForgeKind,
    delivery_id: &str,
    why: &str,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    tracing::warn!(
        forge = forge.as_str(),
        delivery = %delivery_id,
        reason = %why,
        "webhook delivery decided nothing: the forge could not be read"
    );
    Err(ApiError::BadGateway(
        "the forge could not be read; redeliver".into(),
    ))
}

/// One try of a webhook delivery (ADR-0083 §7), as the store began it.
pub(crate) struct DeliveryTryState {
    forge: scarab_forge::ForgeKind,
    id: String,
    /// This try inserted the delivery row.
    first: bool,
    /// When the delivery arrived (unix ms, the store's clock).
    at: i64,
    /// What an earlier try pinned.
    pins: Option<scarab_forge::DeliveryPins>,
    /// This try's lease token: only it ends the try.
    token: String,
}

/// How a try of a webhook delivery starts.
enum TryStart {
    /// Process it; `None` with no registry wired (dev), where nothing is
    /// deduplicated.
    Run(Option<DeliveryTryState>),
    /// The delivery is finished: a replay.
    Duplicate,
}

/// The replay guard and try lease (ADR-0046, ADR-0083 §7): begin a try of
/// `delivery_id`. A finished delivery is a duplicate; one another try holds
/// is answered 409 on any replica, before any forge read. With no registry
/// wired (dev) nothing is deduplicated. With one wired, an empty id was
/// refused before this ([`require_delivery_id`]).
async fn start_delivery_try(
    st: &AppState,
    forge: scarab_forge::ForgeKind,
    delivery_id: &str,
) -> Result<TryStart, ApiError> {
    let (Some(connections), false) = (st.connections.as_ref(), delivery_id.is_empty()) else {
        return Ok(TryStart::Run(None));
    };
    let begun = connections
        .begin_delivery_try(
            forge,
            delivery_id,
            scarab_engine::UNFINISHED_CREATION_BOUND_MS,
        )
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    let (first, at, pins, token) = match begun {
        scarab_forge::DeliveryTry::Finished => return Ok(TryStart::Duplicate),
        scarab_forge::DeliveryTry::Held => return Err(delivery_held()),
        scarab_forge::DeliveryTry::First { at, token } => (true, at, None, token),
        scarab_forge::DeliveryTry::Again { at, pins, token } => (false, at, pins, token),
    };
    Ok(TryStart::Run(Some(DeliveryTryState {
        forge,
        id: delivery_id.to_string(),
        first,
        at,
        pins,
        token,
    })))
}

/// The answer to a delivery another try is processing (ADR-0083 §7).
fn delivery_held() -> ApiError {
    ApiError::Conflict("this delivery is being processed by another try; redeliver later".into())
}

/// End a try begun with [`start_delivery_try`]: clear its lease, and mark
/// the delivery finished when every Pipeline is decided. A failure is
/// logged: the lease then lapses on its own, and the delivery stays as it
/// was.
async fn end_delivery_try(st: &AppState, try_: Option<&DeliveryTryState>, finished: bool) {
    let (Some(t), Some(connections)) = (try_, st.connections.as_ref()) else {
        return;
    };
    if let Err(e) = connections
        .end_delivery_try(t.forge, &t.id, &t.token, finished)
        .await
    {
        tracing::warn!(
            forge = t.forge.as_str(),
            delivery = %t.id,
            error = %e,
            "ending a webhook delivery's try failed; its lease lapses on its own"
        );
    }
}

/// What a delivery is pinned to on its first try (ADR-0083 §1, §5): the
/// commit `.scarab/` is read at — the event's commit, or for a comment `HEAD`
/// and for a tag or release the tag, resolved once — and, for a push, a pull
/// request or a comment on a pull request, the ref or pull request and its
/// commit then.
///
/// `None` when a comment's commit cannot be resolved: this try reads
/// `.scarab/` at the symbolic ref, as 0.7.1 did, nothing is pinned, and the
/// next try resolves again. A tag's or release's commit that cannot be
/// resolved is an `Err` ([`resolve_tag`]): nothing is read at the tag. A
/// pull request whose head cannot
/// be read is pinned with no head: the comment then runs on a later try as a
/// comment not on a pull request does. A comment on a pull request that a
/// later try (`first` false) pins gets no head either: the pull request's
/// head then is not the one the comment arrived at.
async fn resolve_delivery_pins(
    forge: &dyn scarab_forge::ForgePort,
    event: &scarab_forge::Event,
    first: bool,
) -> Result<Option<scarab_forge::DeliveryPins>, TagUnresolved> {
    use scarab_forge::Event;
    let Some(repo) = event.repo() else {
        return Ok(None);
    };
    let scope_key = |scope: scarab_engine::HeadScope| Some(scope.key(&repo.owner, &repo.name));
    let resolve = |r: String| async move {
        match forge_read_retried(|| forge.latest_commit(repo, &r)).await {
            Ok(c) => Some(c.sha),
            Err(e) => {
                tracing::warn!(
                    git_ref = %r,
                    error = %e,
                    "the delivery's commit could not be resolved; reading .scarab/ at the ref"
                );
                None
            }
        }
    };
    let unpinned = |config_sha: String| scarab_forge::DeliveryPins {
        config_sha,
        head_scope: None,
        head_sha: None,
    };
    Ok(Some(match event {
        Event::Push { r#ref, after, .. } => scarab_forge::DeliveryPins {
            config_sha: after.clone(),
            head_scope: scope_key(scarab_engine::HeadScope::Ref(r#ref.clone())),
            head_sha: Some(after.clone()),
        },
        Event::PullRequest { number, head, .. } => scarab_forge::DeliveryPins {
            config_sha: head.clone(),
            head_scope: scope_key(scarab_engine::HeadScope::PullRequest(*number as i64)),
            head_sha: Some(head.clone()),
        },
        Event::Comment {
            issue,
            pull_request,
            ..
        } => {
            let Some(config_sha) = resolve(config_ref(event)).await else {
                return Ok(None);
            };
            if !*pull_request || !first {
                return Ok(Some(unpinned(config_sha)));
            }
            match forge_read_retried(|| forge.pull_request_head(repo, *issue)).await {
                Ok(head) => scarab_forge::DeliveryPins {
                    config_sha,
                    head_scope: scope_key(scarab_engine::HeadScope::PullRequest(*issue as i64)),
                    head_sha: Some(head),
                },
                Err(e) => {
                    tracing::warn!(
                        pull_request = issue,
                        error = %e,
                        "the pull request's head could not be read; the comment is pinned \
                         with no head"
                    );
                    unpinned(config_sha)
                }
            }
        }
        Event::Tag { tag, .. } | Event::Release { tag, .. } => {
            unpinned(resolve_tag(forge, repo, tag).await?)
        }
        _ => unpinned(config_ref(event)),
    }))
}

/// Why a tag's or release's commit is not known (GH 285).
#[derive(Debug)]
enum TagUnresolved {
    /// The forge kept saying the repository has no such tag through the
    /// read's retries (deleted since the push, a release of a tag never
    /// made, or a forge that has not caught up): the delivery answers 200
    /// and starts nothing, and stays unfinished so a redelivery looks again.
    NotFound(String),
    /// The forge could not be read after its retries: the delivery answers
    /// 502 and records nothing, so an operator can redeliver it.
    Unread(scarab_forge::ForgeError),
}

impl TagUnresolved {
    /// The delivery's answer, and whether the delivery is finished.
    fn answer(
        self,
        forge: scarab_forge::ForgeKind,
        delivery_id: &str,
    ) -> (
        Result<(StatusCode, Json<serde_json::Value>), ApiError>,
        bool,
    ) {
        match self {
            TagUnresolved::NotFound(tag) => {
                tracing::warn!(
                    delivery = %delivery_id,
                    tag = %tag,
                    "a tag or release delivery names a tag the repository does not have; \
                     nothing started, left unfinished for a redelivery"
                );
                (
                    Ok((
                        StatusCode::OK,
                        Json(serde_json::json!({ "ignored": "tag not found" })),
                    )),
                    false,
                )
            }
            TagUnresolved::Unread(e) => (
                refuse_unread_delivery(forge, delivery_id, &format!("reading the tag: {e}")),
                false,
            ),
        }
    }
}

/// The commit tag `tag` of `repo` names, an annotated tag read through to
/// its commit (GH 285): asked by the tag's name in the tag namespace only,
/// never by a commit id, since GitHub answers a commit id with commits from
/// any fork of the repository. Tried as the `.scarab/` read is
/// ([`forge_read_retried`]).
async fn resolve_tag(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    tag: &str,
) -> Result<String, TagUnresolved> {
    // A 404 is retried like a transient failure: a forge can answer it for
    // a tag it has just been given. `missing` tells the two apart once the
    // retries are spent.
    let missing = std::sync::atomic::AtomicBool::new(false);
    let found = forge_read_retried(|| async {
        missing.store(false, std::sync::atomic::Ordering::SeqCst);
        match forge
            .ref_commit(repo, scarab_forge::RefKind::Tag, tag)
            .await?
        {
            Some(sha) => Ok(sha),
            None => {
                missing.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(scarab_forge::ForgeError::Api(format!("no tag `{tag}` yet")))
            }
        }
    })
    .await;
    match found {
        Ok(sha) if scarab_forge::is_full_commit_id(&sha) => Ok(sha),
        Ok(sha) => Err(TagUnresolved::Unread(scarab_forge::ForgeError::Malformed(
            format!("tag `{tag}` names `{sha}`, which is not a commit id"),
        ))),
        Err(_) if missing.load(std::sync::atomic::Ordering::SeqCst) => {
            Err(TagUnresolved::NotFound(tag.to_string()))
        }
        Err(e) => Err(TagUnresolved::Unread(e)),
    }
}

/// The head a later try of a delivery checks (ADR-0083 §5), from what its
/// first try pinned: a push's ref, a pull request, or the pull request a
/// comment is on. `None` for a tag, a release and a comment not on a pull
/// request, which always run.
fn delivery_head(
    event: &scarab_forge::Event,
    pins: &scarab_forge::DeliveryPins,
) -> Option<DeliveryHead> {
    use scarab_forge::Event;
    let sha = pins.head_sha.clone()?;
    pins.head_scope.as_ref()?;
    match event {
        Event::Push { r#ref, .. } => Some(DeliveryHead {
            scope: scarab_engine::HeadScope::Ref(r#ref.clone()),
            sha,
            name: format!("`{ref}`", ref = r#ref),
        }),
        Event::PullRequest { number, .. } => Some(DeliveryHead {
            scope: scarab_engine::HeadScope::PullRequest(*number as i64),
            sha,
            name: format!("pull request #{number}"),
        }),
        Event::Comment {
            issue,
            pull_request: true,
            ..
        } => Some(DeliveryHead {
            scope: scarab_engine::HeadScope::PullRequest(*issue as i64),
            sha,
            name: format!("pull request #{issue}"),
        }),
        _ => None,
    }
}

/// The endpoint a verified delivery came in on, which decides the bound
/// repositories it may reach (flow audit A1): whoever holds an endpoint's
/// secret can sign any body, so a body naming a repository is believed only
/// for a repository whose hook posts there.
pub(crate) enum Endpoint {
    /// `/webhooks/github`: a repository bound through a GitHub connection of
    /// the App the delivery is verified for: a registered App's id, or
    /// `None` for the server's App (git-bug 0765b19). Whoever holds one
    /// App's secret reaches no other App's connections.
    GitHub(Option<u64>),
    /// `/webhooks/forgejo`, verified with the server-wide secret: only a
    /// repository whose hook has not moved to its connection's own endpoint
    /// ([`RepoHook::Shared`](scarab_forge::RepoHook::Shared)).
    ForgejoShared,
    /// `/webhooks/forgejo/{id}`, verified with that connection's secret: only
    /// a repository bound through it.
    ForgejoConnection(String),
}

impl Endpoint {
    fn kind(&self) -> scarab_forge::ForgeKind {
        match self {
            Endpoint::GitHub(_) => scarab_forge::ForgeKind::GitHub,
            Endpoint::ForgejoShared | Endpoint::ForgejoConnection(_) => {
                scarab_forge::ForgeKind::Forgejo
            }
        }
    }

    fn reaches(&self, bound: &scarab_forge::ResolvedRepo) -> bool {
        match self {
            Endpoint::GitHub(app) => {
                bound.connection.kind == scarab_forge::ForgeKind::GitHub
                    && scarab_forge::github_app_of(&bound.connection) == *app
            }
            Endpoint::ForgejoShared => {
                bound.connection.kind == scarab_forge::ForgeKind::Forgejo
                    && bound.hook == Some(scarab_forge::RepoHook::Shared)
            }
            Endpoint::ForgejoConnection(id) => bound.connection.id == *id,
        }
    }

    fn name(&self) -> &str {
        match self {
            Endpoint::GitHub(_) => "/webhooks/github",
            Endpoint::ForgejoShared => "/webhooks/forgejo",
            Endpoint::ForgejoConnection(id) => id,
        }
    }
}

/// What the registry says of a delivery's repository. Read once per try,
/// before the try begins, and passed to every step that decides by it: the
/// id the try is recorded under ([`moving_hook_try_id`]) and whether the
/// endpoint reaches the repository ([`ingest_event`]). Read twice, a hook
/// move marking the repository moved in between would have the first read
/// pick the move's id and the second finish that id as "repository not
/// enabled", and the copy on the connection's endpoint would then be
/// answered as its duplicate: the event would start no Run.
enum Binding {
    /// No registry is wired (dev): nothing is bound, every event is taken.
    Unchecked,
    /// The repository's binding; `None` when it has no Project.
    Read(Option<scarab_forge::ResolvedRepo>),
}

impl Binding {
    async fn read(st: &AppState, event: &scarab_forge::Event) -> Result<Self, ApiError> {
        let (Some(connections), Some(repo)) = (st.connections.as_ref(), event.repo()) else {
            return Ok(Binding::Unchecked);
        };
        connections
            .resolve(repo)
            .await
            .map(Binding::Read)
            .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))
    }
}

/// The shared tail of every webhook ingest: read in-repo `.scarab` config at
/// the commit the delivery is pinned to, compile, and start Runs if a
/// pipeline's `on:` matches (ADR-0010). Without a forge wired we can only
/// acknowledge the delivery.
///
/// With a try (`try_`), what each Pipeline file decided is recorded once
/// per delivery (ADR-0083), and the second value says whether every
/// Pipeline is decided, so the delivery is finished:
///
/// * the forge could not be read and nothing was decided: 502;
/// * some decided and a file left undecided (unreadable, a store or
///   admission error): 502, the body naming what ran, what did not and
///   what is undecided;
/// * a Pipeline whose Run another try is still creating: 409;
/// * every Pipeline decided by earlier tries: 200 `duplicate delivery`.
///
/// `delivered_id` is the delivery's `repository.id`: a binding that
/// records another id ([`repo_identity`](crate::api::forge::repo_identity))
/// is a repository created again under the name, and the delivery is
/// refused and finished (flow audit B11).
async fn ingest_event(
    st: &AppState,
    mut event: scarab_forge::Event,
    endpoint: &Endpoint,
    binding: Binding,
    delivered_id: Option<u64>,
    try_: Option<&DeliveryTryState>,
) -> (
    Result<(StatusCode, Json<serde_json::Value>), ApiError>,
    bool,
) {
    let kind = endpoint.kind();
    let delivery_id = try_.map_or("", |t| t.id.as_str());
    let Some(forge) = st.forge.as_ref() else {
        return (
            Ok((
                StatusCode::OK,
                Json(serde_json::json!({ "ignored": "no forge configured" })),
            )),
            true,
        );
    };
    // A repo the forge covers but no admin has enabled has no Project, and a
    // bound one the connection no longer reaches cannot be read: their events
    // are acknowledged and dropped, before any forge read. A 2xx, so
    // the forge does not retry a delivery that will never be acted on (a
    // GitHub App delivers every covered repo's events, enabled or not).
    let mut connection_id = None;
    if let (Binding::Read(bound), Some(repo)) = (binding, event.repo()) {
        // A delivery reaches only a repository whose hook posts to the
        // endpoint it came in on (flow audit A1, [`Endpoint`]): a body signed
        // for one connection or forge and naming another's `owner/name` is
        // answered as for a repository nobody enabled.
        let bound = match bound {
            Some(r) if !endpoint.reaches(&r) => {
                tracing::warn!(
                    delivery = %delivery_id,
                    endpoint = endpoint.name(),
                    connection = %r.connection.id,
                    connection_kind = r.connection.kind.as_str(),
                    hook = r.hook.map_or("none", |h| h.as_str()),
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    "a delivery named a repository whose hook does not post to this endpoint; \
                     ignored"
                );
                None
            }
            bound => bound,
        };
        match bound {
            None => {
                tracing::info!(
                    delivery = %delivery_id,
                    endpoint = endpoint.name(),
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    "a delivery named a repository that is not enabled; ignored"
                );
                warn_if_renamed(st, endpoint, repo, delivered_id).await;
                return (
                    Ok((
                        StatusCode::OK,
                        Json(serde_json::json!({ "ignored": "repository not enabled" })),
                    )),
                    true,
                );
            }
            // The connection no longer reaches it (the App's installation
            // stopped covering it): no forge read could succeed.
            Some(r) if r.unreachable_since.is_some() => {
                tracing::info!(
                    delivery = %delivery_id,
                    endpoint = endpoint.name(),
                    connection = %r.connection.id,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    "a delivery named a repository its connection no longer reaches; ignored"
                );
                return (
                    Ok((
                        StatusCode::OK,
                        Json(serde_json::json!({ "ignored": "repository unreachable" })),
                    )),
                    true,
                );
            }
            // The forge's id of the repository the Project is differs from
            // the delivery's (or it carries none): the repository was
            // deleted and created again under the name, and is not the
            // Project (flow audit B11). Recorded finished, so a redelivery
            // is a duplicate; an admin, or an operator, repairs the open
            // Diagnosis of the repository to make the new one the Project.
            Some(r) if r.forge_repo_id.is_some_and(|id| delivered_id != Some(id)) => {
                // The open Diagnosis of this repository, which an admin
                // repairs (git-bug 38f1443); with none, the forge is read in
                // the background to open one.
                let diagnosis =
                    repo_identity::after_refused_delivery(st, &r, repo, delivered_id).await;
                tracing::warn!(
                    delivery = %delivery_id,
                    endpoint = endpoint.name(),
                    connection = %r.connection.id,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    recorded_id = r.forge_repo_id,
                    delivered_id = ?delivered_id,
                    diagnosis = ?diagnosis,
                    "a delivery named an enabled repository with another forge id: the \
                     repository was deleted and created again on the forge; refused, nothing \
                     started. {}",
                    crate::launch::repo_identity::repair_hint(diagnosis.as_deref())
                );
                let mut body = serde_json::json!({
                    "ignored": "repository created again on the forge"
                });
                if let Some(id) = diagnosis {
                    body["diagnosis"] = id.into();
                }
                return (Ok((StatusCode::OK, Json(body))), true);
            }
            Some(r) => connection_id = Some(r.connection.id),
        }
    }
    let no_match = || {
        Ok((
            StatusCode::OK,
            Json(serde_json::json!({ "ignored": "no matching pipeline" })),
        ))
    };
    if matches!(event, scarab_forge::Event::Cron { .. }) {
        return (no_match(), true);
    }
    // ADR-0083 §1: every try reads `.scarab/` at the commit the first try
    // resolved, and a later try checks the head the first try saw (§5).
    let mut delivery = None;
    if let (Some(t), Some(connection_id), Some(connections)) =
        (try_, connection_id, st.connections.as_ref())
    {
        let pins = match &t.pins {
            Some(pins) => Some(pins.clone()),
            None => match resolve_delivery_pins(forge.as_ref(), &event, t.first).await {
                Ok(Some(resolved)) => {
                    match connections.pin_delivery(t.forge, &t.id, &resolved).await {
                        Ok(pins) => Some(pins),
                        Err(e) => return (Err(ApiError::Db(DbError::Other(e.to_string()))), false),
                    }
                }
                // Not pinned: this try reads at the symbolic ref.
                Ok(None) => None,
                Err(unresolved) => return unresolved.answer(kind, delivery_id),
            },
        };
        delivery = Some(DeliveryRun {
            connection_id,
            delivery_id: t.id.clone(),
            forge: t.forge,
            first: t.first,
            at: Timestamp(t.at),
            head: pins.as_ref().and_then(|p| delivery_head(&event, p)),
            read_sha: pins.as_ref().map(|p| p.config_sha.clone()),
            read_ref: pins.map_or_else(|| config_ref(&event), |p| p.config_sha),
            unread: Vec::new(),
        });
    }
    // A tag or release runs at the one commit its tag named when the
    // delivery was pinned (GH 285): `.scarab/`, `event.sha`, the Run's
    // origin commit and its commit status all read it from the event.
    // Without a try (no registry wired) the tag is resolved here, the same
    // way.
    match delivery.as_ref().and_then(|d| d.read_sha.as_deref()) {
        Some(sha) => event.pin_tag_commit(sha),
        None => {
            if let (
                scarab_forge::Event::Tag { tag, repo, .. }
                | scarab_forge::Event::Release { tag, repo, .. },
                None,
            ) = (&event, &delivery)
            {
                match resolve_tag(forge.as_ref(), repo, tag).await {
                    Ok(sha) => event.pin_tag_commit(&sha),
                    Err(unresolved) => return unresolved.answer(kind, delivery_id),
                }
            }
        }
    }
    // A push that deleted its branch builds nothing. It is answered only
    // here, after its pin: the head rule (ADR-0083 §5) reads that pin, so a
    // later try of an older push to the deleted branch is not run.
    if let scarab_forge::Event::Push { after, .. } = &event {
        if scarab_forge::is_zero_sha(after) {
            return (
                Ok((
                    StatusCode::OK,
                    Json(serde_json::json!({ "ignored": "the push deleted the branch" })),
                )),
                true,
            );
        }
    }
    let read_ref = delivery
        .as_ref()
        .map_or_else(|| config_ref(&event), |d| d.read_ref.clone());
    let read = match read_event_pipelines(forge.as_ref(), &event, &read_ref).await {
        Ok(read) => read,
        Err(TriggerError::Forge(e)) => {
            return (
                refuse_unread_delivery(kind, delivery_id, &e.to_string()),
                false,
            )
        }
        Err(TriggerError::Db(e)) => return (Err(ApiError::Db(e)), false),
        // A file that is not UTF-8 stays so on every try.
        Err(e) => return (Err(ApiError::BadRequest(e.to_string())), true),
    };
    let complete = read.complete;
    let files = read.files;
    if let Some(d) = delivery.as_mut() {
        d.unread = read.unread;
    }
    // On the webhook path a file that could not be read is listed as
    // undecided; only a listing that failed leaves the answer without one.
    let answer_complete = match &delivery {
        Some(_) => read.listed,
        None => complete,
    };
    // A push to the live default branch rewrites the cron schedule index
    // (git-bug 5d5fc8a) from the files this delivery read anyway, when
    // every read succeeded.
    if let (Some(store), true) = (st.schedules.as_ref(), complete) {
        schedules::index_push(
            forge.as_ref(),
            store.as_ref(),
            st.clock.as_ref(),
            &event,
            &files,
        )
        .await;
    }
    let triggered = trigger_runs_from_files(
        forge.as_ref(),
        st.db.as_ref(),
        st.clock.as_ref(),
        st.admission_ports(),
        &event,
        &files,
        complete,
        delivery.as_ref(),
    )
    .await;
    let outcome = match triggered {
        Ok(outcome) => outcome,
        // Without a try (dev): an `invoke:` library the forge could not
        // read, before anything was recorded.
        Err(TriggerError::Forge(e)) => {
            return (
                refuse_unread_delivery(kind, delivery_id, &e.to_string()),
                false,
            )
        }
        Err(TriggerError::Db(e)) => return (Err(ApiError::Db(e)), false),
        Err(e @ TriggerError::Pipeline(_)) if !complete => {
            return (
                Err(ApiError::BadRequest(format!(
                    "{e}; another Pipeline file could not be read from the forge"
                ))),
                false,
            )
        }
        Err(e) => return (Err(ApiError::BadRequest(e.to_string())), true),
    };
    delivery_answer(&event, kind, delivery_id, answer_complete, outcome)
}

/// Log a delivery that names a repository nobody enabled whose forge id
/// is an enabled one's, as the endpoint reaches it: that repository was
/// renamed on the forge (flow audit B11). The rename is not followed: the
/// Project stays bound to the old name, and an admin disables it and
/// enables the new name.
async fn warn_if_renamed(
    st: &AppState,
    endpoint: &Endpoint,
    named: &scarab_forge::RepoRef,
    delivered_id: Option<u64>,
) {
    let (Some(connections), Some(id)) = (st.connections.as_ref(), delivered_id) else {
        return;
    };
    let Ok(candidates) = connections.repos_with_forge_id(endpoint.kind(), id).await else {
        return;
    };
    for enabled in candidates {
        let Ok(Some(bound)) = connections.resolve(&enabled).await else {
            continue;
        };
        if endpoint.reaches(&bound) {
            tracing::warn!(
                endpoint = endpoint.name(),
                connection = %bound.connection.id,
                enabled = %format!("{}/{}", enabled.owner, enabled.name),
                renamed_to = %format!("{}/{}", named.owner, named.name),
                "an enabled repository was renamed on the forge; Scarab does not follow a \
                 rename, so its events start no Runs. Disable it and enable the new name"
            );
        }
    }
}

/// The answer to a webhook delivery from what its try decided
/// ([`ingest_event`]), and whether the delivery is finished.
fn delivery_answer(
    event: &scarab_forge::Event,
    kind: scarab_forge::ForgeKind,
    delivery_id: &str,
    complete: bool,
    outcome: TriggerOutcome,
) -> (
    Result<(StatusCode, Json<serde_json::Value>), ApiError>,
    bool,
) {
    let undecided = !outcome.undecided.is_empty() || !complete;
    let run_ids: Vec<&str> = outcome.runs.iter().map(|r| r.0.as_str()).collect();
    let mut body = serde_json::json!({
        "run_ids": run_ids,
        "trigger": event.trigger_kind(),
    });
    if !outcome.refused.is_empty() {
        body["refused"] = serde_json::json!(outcome.refused);
    }
    if !outcome.earlier.is_empty() {
        body["earlier"] = serde_json::json!(outcome.earlier);
    }
    // A Run another try is still creating (ADR-0083 §4): the other
    // Pipelines are decided; this one waits for that try or for the bound.
    if outcome.busy {
        tracing::warn!(
            forge = kind.as_str(),
            delivery = %delivery_id,
            "webhook delivery left a Pipeline to another try that is still creating its Run"
        );
        return (Err(delivery_held()), false);
    }
    if undecided {
        tracing::warn!(
            forge = kind.as_str(),
            delivery = %delivery_id,
            undecided = ?outcome.undecided,
            "webhook delivery left Pipelines undecided; a redelivery decides them"
        );
        let nothing =
            outcome.runs.is_empty() && outcome.refused.is_empty() && outcome.earlier.is_empty();
        if nothing && outcome.undecided.is_empty() {
            return (
                refuse_unread_delivery(kind, delivery_id, "a Pipeline file could not be read"),
                false,
            );
        }
        body["undecided"] = serde_json::json!(outcome.undecided);
        body["incomplete"] = serde_json::json!(true);
        body["error"] = serde_json::json!("a Pipeline file could not be decided; redeliver");
        return (Ok((StatusCode::BAD_GATEWAY, Json(body))), false);
    }
    // ADR-0071 §2: every deploy pipeline the Environment refused is named
    // in the body as `refused: [{pipeline, environment, reason}]` — beside
    // the runs that did start, or alone (200: nothing was accepted, but
    // "no matching pipeline" would misdescribe a pipeline that matched
    // and was refused).
    if !outcome.runs.is_empty() {
        return (Ok((StatusCode::ACCEPTED, Json(body))), true);
    }
    if !outcome.refused.is_empty() {
        body.as_object_mut().map(|b| b.remove("run_ids"));
        return (Ok((StatusCode::OK, Json(body))), true);
    }
    // Every Pipeline decided by earlier tries (ADR-0083 §7).
    if outcome.not_run.is_empty() && !outcome.earlier.is_empty() {
        return (Ok(duplicate_delivery()), true);
    }
    let mut body = serde_json::json!({ "ignored": "no matching pipeline" });
    if !outcome.earlier.is_empty() {
        body["earlier"] = serde_json::json!(outcome.earlier);
    }
    (Ok((StatusCode::OK, Json(body))), true)
}

/// Apply an installation delivery to the registry: installing the App
/// registers its connection, serving the Org of the installation's account
/// (git-bug 19b0a45).
///
/// Enabling a repository is opt-in. The delivery binds none of the repos it
/// adds: they are available, listed on the org's repositories page, and an
/// admin enables the ones Scarab should build (`POST
/// /v1/connections/{id}/repos`). So a repo an admin disabled stays disabled
/// whatever the forge sends next.
///
/// Nothing is unbound either. A bound repo the installation stops covering,
/// or every bound repo when the App is uninstalled or suspended, is marked
/// unreachable and keeps its Project (Environments, secrets, grants); its
/// events are ignored and no forge call is made for it. The mark clears when
/// a delivery covers the repo again (or a re-sync lists it). Only an admin's
/// unbind removes the Project.
///
/// The connection `github-install-<id>` records its installation id, the
/// account's login (display only, refreshed on every delivery) and the
/// account's immutable id, so once it serves an Org its tokens are minted
/// from that installation only. A connection that already serves an Org
/// keeps it. An unassigned one takes the account's Org only when
/// [`delivery_assign_refusal`] finds nothing against it: every repo already
/// bound through it is the account's, and the Org is new or is already
/// served by a GitHub connection of the same account id. Otherwise it is
/// registered (or stays) **unassigned**, binds none of the delivery's
/// repos, and waits for a global admin to assign it
/// (`PUT /v1/connections/{id}/org`).
async fn register_installation(
    st: &AppState,
    connections: &dyn scarab_forge::ForgeConnectionStore,
    sync: &scarab_forge_github::InstallationSync,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let registry = |e: scarab_forge::RegistryError| ApiError::Db(DbError::Other(e.to_string()));
    let account = sync.account.trim();
    if account.is_empty() {
        return Err(ApiError::BadRequest(
            "installation delivery carries no account login, so it has no org".into(),
        ));
    }
    let conn_id = format!("github-install-{}", sync.installation_id);
    let existing = connections
        .get_connection(&conn_id)
        .await
        .map_err(registry)?;
    // A connection of a GitHub App an Org registered is that App's: the
    // server App's deliveries never change it (git-bug 0765b19).
    if existing
        .as_ref()
        .is_some_and(|c| scarab_forge::github_app_of(c).is_some())
    {
        tracing::warn!(
            connection = %conn_id,
            "an installation delivery of the server's GitHub App named an installation whose \
             connection mints with a registered App; ignored"
        );
        return Ok((
            StatusCode::OK,
            Json(serde_json::json!({
                "ignored": "the installation's connection mints with another App"
            })),
        ));
    }
    // An uninstall or suspension of an installation with no connection
    // changes nothing, as on a registered App's path (flow audit 0.18.0 L7):
    // it must not create a connection for an installation that is gone.
    if existing.is_none() && sync.covers_nothing {
        return Ok((
            StatusCode::OK,
            Json(serde_json::json!({ "ignored": "no connection of this installation" })),
        ));
    }
    let mut org = match &existing {
        Some(conn) => {
            connections
                .set_connection_account(&conn_id, sync.account_id, account)
                .await
                .map_err(registry)?;
            conn.org.clone()
        }
        None => {
            connections
                .put_connection(&scarab_forge::ForgeConnection {
                    id: conn_id.clone(),
                    kind: scarab_forge::ForgeKind::GitHub,
                    base_url: GITHUB_API_BASE.into(),
                    // The App credential is shared across installations; the
                    // composition root registers it under this handle.
                    credential_ref: GITHUB_APP_CREDENTIAL_REF.into(),
                    org: None,
                    installation_id: Some(sync.installation_id),
                    account_id: sync.account_id,
                    account_login: Some(account.to_string()),
                })
                .await
                .map_err(registry)?;
            None
        }
    };
    if org.is_none() {
        let account_id = sync.account_id;
        let outcome = match org_name_problem(account) {
            Some(problem) => Err(problem),
            None => connections
                .assign_connection_org(&conn_id, account, &|view| {
                    delivery_assign_refusal(view, account, account_id)
                })
                .await
                .map_err(registry)?,
        };
        match outcome {
            Ok(assigned) => org = assigned.org,
            Err(reason) => tracing::warn!(
                connection = %conn_id,
                account = %account,
                reason = %reason,
                "GitHub installation left unassigned; a global admin assigns it"
            ),
        }
    }
    // Nothing is bound or unbound here. The added repos that are not bound
    // are available and wait for an admin to enable them; bound repos the
    // installation stops (or starts again) covering are marked unreachable
    // (or reachable again).
    let now = st.clock.now().await.0;
    let reach = scarab_forge_github::apply_installation_reach(connections, &conn_id, sync, now)
        .await
        .map_err(registry)?;
    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "registered": {
                "available": sync.added.len(),
                "unreachable": reach.marked,
                "reachable_again": reach.cleared,
                "org": org,
            },
        })),
    ))
}

/// Inbound GitHub webhook ingest (ADR-0010, 0032, 0046): verify the HMAC
/// signature with the secret of the App the delivery names
/// ([`delivery_app`]), guard against replays by delivery id,
/// register installation events' connections in the ForgeConnection registry
/// (their repos are only made available, see [`register_installation`]),
/// normalize the payload to a canonical [`Event`](scarab_forge::Event), and
/// durably create the triggered Runs. Unverified deliveries are rejected;
/// administrative events (e.g. `ping`) and events of a repo that is not
/// enabled are acknowledged and ignored.
#[utoipa::path(post, path = "/webhooks/github", summary = "GitHub webhook ingest (HMAC-verified with the secret of the App it names)", responses((status = 202, description = "delivery accepted"), (status = 400, description = "malformed delivery, no delivery id, or an App id that is not a number"), (status = 401, description = "bad signature, or an App this server does not know"), (status = 409, description = "another try is processing this delivery; redeliver later"), (status = 502, description = "the forge could not be read, or a Pipeline was left undecided; the body names what ran, what did not and what is undecided; redeliver"), (status = 503, description = "too many deliveries running; redeliver later")))]
pub(crate) async fn github_webhook(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let sig = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok());
    // The secret is chosen by the App the delivery names, before the body
    // is parsed (git-bug 0765b19).
    let app = match delivery_app(&st, &headers, sig, &body).await? {
        DeliveryApp::Registered { id, org } => Some((id, org)),
        DeliveryApp::Server => {
            // Verify HMAC-SHA256 over the raw body (ADR-0032). No secret
            // configured => the endpoint is closed.
            let secret = st
                .github_webhook_secret
                .as_deref()
                .filter(|s| !s.is_empty())
                .ok_or(ApiError::Unauthorized)?;
            scarab_forge_github::verify_signature(secret, body.as_ref(), sig)
                .map_err(|_| bad_signature("/webhooks/github"))?;
            None
        }
        DeliveryApp::Unknown(id) => {
            tracing::debug!(
                app = id,
                "a delivery named a GitHub App this server does not know"
            );
            return Err(bad_signature("/webhooks/github"));
        }
    };

    let payload: serde_json::Value = serde_json::from_slice(body.as_ref())
        .map_err(|e| ApiError::BadRequest(format!("invalid JSON: {e}")))?;
    let delivery = scarab_forge::WebhookDelivery {
        id: header_str(&headers, "x-github-delivery"),
        event: header_str(&headers, "x-github-event"),
        signature: sig.map(str::to_string),
        payload,
    };

    require_delivery_id(&st, &delivery.id)?;
    // A registered App's delivery is recorded under an id of its own, so a
    // sender holding one App's secret cannot record, ahead of it, the id
    // of another App's delivery; and it takes a turn of its Org's share of
    // the registered Apps' turns first, so their deliveries never hold
    // every turn, and one Org's Apps never hold every App's.
    let (try_id, slot) = match &app {
        Some((id, org)) => (
            app_try_id(*id, &delivery.id),
            st.delivery_turns.app(org).await?,
        ),
        None => (delivery.id.clone(), st.delivery_turns.server().await?),
    };
    let app = app.map(|(id, _)| id);
    finish_delivery(slot, async move {
        let kind = scarab_forge::ForgeKind::GitHub;
        // Replay guard and try lease — only verified deliveries are
        // recorded (ADR-0046, ADR-0083 §7).
        let try_ = match start_delivery_try(&st, kind, &try_id).await? {
            TryStart::Duplicate => return Ok(duplicate_delivery()),
            TryStart::Run(t) => t,
        };
        let (answer, finished) = github_delivery(&st, app, &delivery, try_.as_ref()).await;
        end_delivery_try(&st, try_.as_ref(), finished).await;
        answer
    })
    .await
}

/// A verified GitHub delivery's work, and whether the delivery is finished
/// ([`ingest_event`]).
async fn github_delivery(
    st: &AppState,
    app: Option<u64>,
    delivery: &scarab_forge::WebhookDelivery,
    try_: Option<&DeliveryTryState>,
) -> (
    Result<(StatusCode, Json<serde_json::Value>), ApiError>,
    bool,
) {
    // Installation lifecycle → the connection's registration (ADR-0046).
    if let Some(sync) = scarab_forge_github::installation_sync(delivery) {
        let answer = match (app, st.connections.as_ref()) {
            (Some(app), _) => {
                crate::api::forge::github_apps::app_installation_delivery(st, app, &sync).await
            }
            (None, Some(connections)) => {
                register_installation(st, connections.as_ref(), &sync).await
            }
            (None, None) => Ok((
                StatusCode::OK,
                Json(serde_json::json!({ "ignored": "no registry configured" })),
            )),
        };
        let finished = answer.is_ok();
        return (answer, finished);
    }
    let event = match scarab_forge_github::normalize(delivery) {
        Ok(e) => e,
        // Acknowledge-and-ignore events we don't act on (ping, unsupported).
        Err(scarab_forge::ForgeError::UnsupportedEvent(what)) => {
            ignored_event(scarab_forge::ForgeKind::GitHub, &delivery.id, &what);
            return (
                Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": true })))),
                true,
            );
        }
        // A supported event that starts nothing (a closed pull request, ...).
        Err(scarab_forge::ForgeError::Ignored(why)) => {
            ignored_event(scarab_forge::ForgeKind::GitHub, &delivery.id, &why);
            return (
                Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": why })))),
                true,
            );
        }
        Err(e) => return (Err(ApiError::BadRequest(e.to_string())), true),
    };
    let binding = match Binding::read(st, &event).await {
        Ok(binding) => binding,
        Err(e) => return (Err(e), false),
    };
    let delivered_id = repo_identity::delivered_repo_id(&delivery.payload);
    ingest_event(
        st,
        event,
        &Endpoint::GitHub(app),
        binding,
        delivered_id,
        try_,
    )
    .await
}

/// Which secret a GitHub delivery is verified with ([`delivery_app`]).
enum DeliveryApp {
    /// The server's secret (`SCARAB_GITHUB_WEBHOOK_SECRET`): the delivery
    /// names no App, names the server's own, or names an App this server
    /// does not know while the server runs no App of its own (a token-mode
    /// server, as before Apps could be registered).
    Server,
    /// A registered App, whose secret the delivery is verified with, and
    /// the Org it serves.
    Registered { id: u64, org: String },
    /// An App neither the server's nor registered, on a server that runs an
    /// App of its own: refused without parsing the body.
    Unknown(u64),
}

/// The App a GitHub delivery names in `X-GitHub-Hook-Installation-Target-ID`
/// (git-bug 0765b19), and, for a registered App, the delivery verified
/// with that App's secret and with no other. Before any read of the store
/// a delivery naming an App must carry a signature of the right shape and
/// a delivery id. A delivery that does not verify against the secrets this
/// replica read reads them again once before it is refused: another
/// replica may have rotated them since.
async fn delivery_app(
    st: &AppState,
    headers: &HeaderMap,
    sig: Option<&str>,
    body: &[u8],
) -> Result<DeliveryApp, ApiError> {
    let named = scarab_forge_github::hook_app(
        headers
            .get("x-github-hook-installation-target-type")
            .and_then(|v| v.to_str().ok()),
        headers
            .get("x-github-hook-installation-target-id")
            .and_then(|v| v.to_str().ok()),
    );
    let id = match named {
        scarab_forge_github::HookApp::Absent => return Ok(DeliveryApp::Server),
        scarab_forge_github::HookApp::Malformed => {
            return Err(ApiError::BadRequest(
                "X-GitHub-Hook-Installation-Target-ID does not name a GitHub App".into(),
            ))
        }
        scarab_forge_github::HookApp::App(id) if st.server_github_app_id == Some(id) => {
            return Ok(DeliveryApp::Server)
        }
        scarab_forge_github::HookApp::App(id) => id,
    };
    // Every App id is answered alike until a secret verifies: a bad
    // signature and an id this server does not know are both a bare 401,
    // so a post cannot learn which App ids are registered.
    if !scarab_forge_github::signature_shaped(sig) {
        return Err(bad_signature("/webhooks/github"));
    }
    if header_str(headers, "x-github-delivery").is_empty() {
        return Err(ApiError::BadRequest("missing delivery id".into()));
    }
    let unknown = || {
        Ok(if st.server_github_app_id.is_some() {
            DeliveryApp::Unknown(id)
        } else {
            DeliveryApp::Server
        })
    };
    let (Some(apps), Some(secrets)) = (st.github_apps.as_deref(), st.secrets.as_deref()) else {
        return unknown();
    };
    let now = st.clock.now().await.0;
    let verdict = st
        .app_hook_secrets
        .verify(
            id,
            body,
            sig,
            now,
            || async move {
                crate::base::forge::github_apps::app_ids_with_secrets(secrets)
                    .await
                    .map_err(crate::base::orgs::secret_err)
            },
            || async move {
                let Some(app) = apps
                    .github_app(id)
                    .await
                    .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?
                else {
                    return Ok(None);
                };
                crate::state::AppHookSecrets::read(secrets, &app)
                    .await
                    .map(Some)
                    .map_err(crate::base::orgs::secret_err)
            },
        )
        .await?;
    match verdict {
        crate::state::Verdict::Verified { org } => Ok(DeliveryApp::Registered { id, org }),
        crate::state::Verdict::BadSignature => Err(bad_signature("/webhooks/github")),
        crate::state::Verdict::Unregistered => unknown(),
    }
}

/// The id a registered App's delivery is recorded under: `github-app-<id>:`
/// and the delivery's id, which holds no `:` ([`require_delivery_id`]), so
/// it names one App and one delivery and is never another endpoint's id.
fn app_try_id(app_id: u64, delivery_id: &str) -> String {
    format!("github-app-{app_id}:{delivery_id}")
}

/// Do a verified delivery's work in its own task and wait for it (ADR-0081
/// §7, git-bug 23e3a09). The work begins its try first
/// ([`start_delivery_try`]); while the try holds the delivery a redelivery
/// is answered 409, and once the delivery is finished it is answered
/// "duplicate delivery" (ADR-0083 §7). A forge that stops
/// waiting (GitHub after 10 seconds, Forgejo after its `DELIVER_TIMEOUT`)
/// closes the connection, and the HTTP server then drops the handler; in a
/// task of its own the work goes on, records the id, reads the Pipeline
/// files, asks for the changed files and creates the Runs, and only the wait
/// is dropped. Nothing is recorded before the task is spawned, so a handler
/// dropped earlier leaves nothing for a redelivery to trip on.
///
/// Two bounds keep the tasks in check. The task holds `slot`, its turn of
/// the [`WEBHOOK_DELIVERY_SLOTS`](crate::state::WEBHOOK_DELIVERY_SLOTS), until it ends: at most that many
/// deliveries run at once, and a delivery that cannot get a turn in
/// [`WEBHOOK_DELIVERY_SLOT_WAIT`](crate::state::WEBHOOK_DELIVERY_SLOT_WAIT) is answered 503 with nothing recorded
/// ([`DeliveryTurns`](crate::state::DeliveryTurns)). On shutdown,
/// [`drain_webhook_deliveries`](crate::state::drain_webhook_deliveries) waits a bounded time for every turn, so the
/// running deliveries finish.
async fn finish_delivery(
    slot: crate::state::Turn,
    work: impl std::future::Future<Output = Result<(StatusCode, Json<serde_json::Value>), ApiError>>
        + Send
        + 'static,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let task = tokio::spawn(async move {
        let answer = work.await;
        drop(slot);
        answer
    });
    match task.await {
        Ok(answer) => answer,
        Err(e) => Err(ApiError::Internal(format!(
            "the delivery's task stopped: {e}"
        ))),
    }
}

/// The server-wide Forgejo endpoint, kept while hooks move off it (flow
/// audit A1). It verifies with `SCARAB_FORGEJO_WEBHOOK_SECRET` (401 for
/// everything when unset or empty) and takes a delivery only for a repository whose
/// hook has not moved to its connection's own endpoint yet; the server's
/// start moves them. Seven days after the upgrade it closes and answers 410
/// ([`refuse_after_shared_cutoff`]).
#[utoipa::path(post, path = "/webhooks/forgejo", summary = "Forgejo webhook ingest for hooks not yet moved to their connection's endpoint (HMAC-verified); closes seven days after the upgrade", responses((status = 202, description = "delivery accepted"), (status = 400, description = "malformed delivery, or no delivery id"), (status = 401, description = "bad signature, or no server-wide Forgejo secret"), (status = 410, description = "the endpoint closed seven days after the upgrade; register the repository's webhook again"), (status = 409, description = "another try is processing this delivery; redeliver later"), (status = 502, description = "the forge could not be read, or a Pipeline was left undecided; the body names what ran, what did not and what is undecided; redeliver"), (status = 503, description = "too many deliveries running; redeliver later")))]
pub(crate) async fn forgejo_webhook(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let secret = st
        .forgejo_webhook_secret
        .clone()
        .filter(|s| !s.is_empty())
        .ok_or(ApiError::Unauthorized)?;
    refuse_unshaped_forgejo_delivery(&st, &headers)?;
    forgejo_delivery(st, &secret, headers, body, Endpoint::ForgejoShared).await
}

/// The shared endpoint closes [`SHARED_HOOK_GRACE_MS`](scarab_forge::SHARED_HOOK_GRACE_MS)
/// after the upgrade that gave each Forgejo connection its own endpoint
/// (flow audit M1, owner decision): anyone holding the old server-wide secret
/// can sign a delivery for a repository whose hook has not moved, so it
/// stops taking deliveries at a fixed time whether or not every hook moved.
/// After that a verified delivery is recorded as finished in the delivery
/// registry, logged with the repository it names (flow audit C16), and
/// answered 410, which Forgejo shows on the hook's delivery list. With no
/// registry wired (dev) the endpoint does not close.
async fn refuse_after_shared_cutoff(
    st: &AppState,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<(), ApiError> {
    let Some(connections) = st.connections.as_ref() else {
        return Ok(());
    };
    let registry = |e: scarab_forge::RegistryError| ApiError::Db(DbError::Other(e.to_string()));
    let Some(cutoff) = connections.shared_hook_cutoff().await.map_err(registry)? else {
        return Ok(());
    };
    if !cutoff.closed {
        return Ok(());
    }
    let delivery_id = forgejo_delivery_id(headers);
    let repo = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|p| {
            let owner = p
                .pointer("/repository/owner/login")
                .or_else(|| p.pointer("/repository/owner/username"))?
                .as_str()?
                .to_string();
            let name = p.pointer("/repository/name")?.as_str()?.to_string();
            Some(format!("{owner}/{name}"))
        })
        .unwrap_or_else(|| "(none named)".into());
    let begun = connections
        .begin_delivery_try(
            scarab_forge::ForgeKind::Forgejo,
            &delivery_id,
            scarab_engine::UNFINISHED_CREATION_BOUND_MS,
        )
        .await
        .map_err(registry)?;
    if let scarab_forge::DeliveryTry::First { token, .. }
    | scarab_forge::DeliveryTry::Again { token, .. } = begun
    {
        connections
            .end_delivery_try(scarab_forge::ForgeKind::Forgejo, &delivery_id, &token, true)
            .await
            .map_err(registry)?;
    }
    tracing::warn!(
        delivery = %delivery_id,
        repo = %repo,
        closed_on = %cutoff.closes_on,
        "a delivery reached /webhooks/forgejo after it closed; refused with 410. Register the \
         repository's webhook again so it posts to its connection's endpoint (Register webhook \
         on its Settings tab; for a connection managed by configuration, the server's next start)"
    );
    Err(ApiError::Gone(format!(
        "/webhooks/forgejo closed on {}: each Forgejo connection has its own endpoint now, \
         /webhooks/forgejo/<connection id>. Register this repository's webhook again from its \
         Settings tab in Scarab so it posts there; for a connection managed by configuration, \
         the server registers it at its next start",
        cutoff.closes_on
    )))
}

/// What both Forgejo endpoints refuse before the signature is checked
/// (flow audit L24): a post without a signature of the right shape is 401,
/// and one without a delivery id 400. Any 64 hex digits pass the shape.
fn refuse_unshaped_forgejo_delivery(st: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let signature = forgejo_signature(headers);
    if !signature.is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Err(ApiError::Unauthorized);
    }
    require_delivery_id(st, &forgejo_delivery_id(headers))
}

/// Inbound Forgejo webhook ingest for one connection (ADR-0046, flow audit
/// A1): verified with that connection's own secret (plain-hex
/// `X-Forgejo/Gitea-Signature`), and a delivery reaches only a repository
/// bound through the connection. An unknown connection, one of another
/// forge, one with no secret and a bad signature are all answered 401.
#[utoipa::path(post, path = "/webhooks/forgejo/{connection}", summary = "Forgejo webhook ingest for one connection (HMAC-verified with its own secret)", params(("connection" = String, Path, description = "connection id")), responses((status = 202, description = "delivery accepted"), (status = 400, description = "malformed delivery, or no delivery id"), (status = 401, description = "bad signature, or no such Forgejo connection"), (status = 409, description = "another try is processing this delivery; redeliver later"), (status = 502, description = "the forge could not be read, or a Pipeline was left undecided; the body names what ran, what did not and what is undecided; redeliver"), (status = 503, description = "too many deliveries running; redeliver later")))]
pub(crate) async fn forgejo_connection_webhook(
    State(st): State<AppState>,
    Path(connection): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    // Unauthenticated until the signature is checked: the body was read
    // under the server's 2 MiB limit; a post without a signature of the
    // right shape, or without a delivery id, is refused before any read
    // of the database or the secret store. Any 64 hex digits pass this, so
    // the secret itself comes from a cache
    // ([`HookSecretCache`](crate::state::HookSecretCache)).
    refuse_unshaped_forgejo_delivery(&st, &headers)?;
    let secret = match st.hook_secrets.get(&connection) {
        Some(secret) => secret,
        None => {
            let secret = connection_hook_secret(&st, &connection)
                .await?
                .ok_or(ApiError::Unauthorized)?;
            st.hook_secrets.put(&connection, &secret);
            secret
        }
    };
    forgejo_delivery(
        st,
        secret.as_bytes(),
        headers,
        body,
        Endpoint::ForgejoConnection(connection),
    )
    .await
}

/// The webhook secret of Forgejo connection `id`, or `None` when there is
/// no such connection, it is of another forge, or it has no secret.
async fn connection_hook_secret(st: &AppState, id: &str) -> Result<Option<String>, ApiError> {
    let (Some(connections), Some(secrets)) = (st.connections.as_ref(), st.secrets.as_deref())
    else {
        return Ok(None);
    };
    let conn = connections
        .get_connection(id)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    if conn.is_none_or(|c| c.kind != scarab_forge::ForgeKind::Forgejo) {
        return Ok(None);
    }
    webhook_secrets::webhook_secret(secrets, id)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))
}

/// A Forgejo delivery: verify it with `secret`, then do its work as
/// [`endpoint`](Endpoint) allows. Same replay guard, same canonical
/// vocabulary downstream as GitHub's. The caller has refused a delivery
/// with no signature or no id ([`refuse_unshaped_forgejo_delivery`]).
async fn forgejo_delivery(
    st: AppState,
    secret: &[u8],
    headers: HeaderMap,
    body: Bytes,
    endpoint: Endpoint,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let sig = forgejo_signature(&headers);
    scarab_forge_forgejo::verify_signature(secret, body.as_ref(), sig)
        .map_err(|_| bad_signature(endpoint.name()))?;
    if matches!(endpoint, Endpoint::ForgejoShared) {
        refuse_after_shared_cutoff(&st, &headers, &body).await?;
    }

    let payload: serde_json::Value = serde_json::from_slice(body.as_ref())
        .map_err(|e| ApiError::BadRequest(format!("invalid JSON: {e}")))?;
    let event_header = {
        let forgejo = header_str(&headers, "x-forgejo-event");
        if forgejo.is_empty() {
            header_str(&headers, "x-gitea-event")
        } else {
            forgejo
        }
    };
    let delivery = scarab_forge::WebhookDelivery {
        id: forgejo_delivery_id(&headers),
        event: event_header,
        signature: sig.map(str::to_string),
        payload,
    };

    let slot = st.delivery_turns.server().await?;
    finish_delivery(slot, async move {
        let kind = endpoint.kind();
        let normalized = match scarab_forge_forgejo::normalize(&delivery) {
            Ok(event) => {
                let binding = Binding::read(&st, &event).await?;
                Ok((event, binding))
            }
            Err(e) => Err(e),
        };
        let try_id = match &normalized {
            Ok((_, Binding::Read(Some(bound)))) => {
                moving_hook_try_id(&st, &endpoint, &delivery, bound).await?
            }
            _ => None,
        };
        // On a connection's endpoint the delivery is recorded under an id
        // scoped to the connection ([`connection_try_id`]).
        let try_id = match (try_id, &endpoint) {
            (Some(id), _) => id,
            (None, Endpoint::ForgejoConnection(conn)) => connection_try_id(conn, &delivery.id),
            (None, _) => delivery.id.clone(),
        };
        let try_ = match start_delivery_try(&st, kind, &try_id).await? {
            TryStart::Duplicate => return Ok(duplicate_delivery()),
            TryStart::Run(t) => t,
        };
        let (answer, finished) = match normalized {
            Ok((event, binding)) => {
                let delivered_id = repo_identity::delivered_repo_id(&delivery.payload);
                ingest_event(&st, event, &endpoint, binding, delivered_id, try_.as_ref()).await
            }
            Err(scarab_forge::ForgeError::UnsupportedEvent(what)) => {
                ignored_event(kind, &delivery.id, &what);
                (
                    Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": true })))),
                    true,
                )
            }
            Err(scarab_forge::ForgeError::Ignored(why)) => {
                ignored_event(kind, &delivery.id, &why);
                (
                    Ok((StatusCode::OK, Json(serde_json::json!({ "ignored": why })))),
                    true,
                )
            }
            Err(e) => (Err(ApiError::BadRequest(e.to_string())), true),
        };
        end_delivery_try(&st, try_.as_ref(), finished).await;
        answer
    })
    .await
}

/// The id a Forgejo delivery's try is recorded under while its
/// repository's hook moves off the shared endpoint, or `None` for the
/// forge's delivery id (review A1).
///
/// The move registers the hook on the connection's endpoint before it
/// deletes the one on `/webhooks/forgejo`, so an event in between is sent
/// to both, with two delivery ids. While the repository is still marked
/// [`Shared`](scarab_forge::RepoHook::Shared), a delivery either endpoint
/// takes is recorded under an id made from the connection, the event
/// header and the payload: the second copy is a duplicate of the first, or
/// 409 while the first runs. This holds for every event kind, push, tag,
/// pull request, release and comment alike.
///
/// Forgejo writes one event's payload to JSON once per hook, from the same
/// value, and sends the stored text as the body (its `PrepareWebhook` and
/// `NewRequest`), so both copies carry the same payload as long as that
/// serialization gives the same text each time; were they ever to differ,
/// the copies would be told apart and each could start a Run, as before.
/// Two events differ in it: a pull request at a new head or a later
/// `updated_at`, a tag at a new commit, another release or comment id. The
/// payload is parsed and written again before it is hashed, so whitespace
/// and key order do not count.
///
/// One rule decides which deliveries take the move's id:
///
/// * none is recorded under it yet: the repository is marked shared, or was
///   marked moved at most [`HOOK_MOVE_COPY_WINDOW_MS`] ago (the first copy);
/// * one is recorded and finished: it arrived at most that long ago (a
///   duplicate of it);
/// * one is recorded and did not finish (a try that ended 502 with some
///   Pipelines decided): whatever its age, until the store prunes it, so a
///   replay from Forgejo is a later try that decides only what the first
///   left undecided.
///
/// The hour after the mark covers a copy that reaches the connection's
/// endpoint after the mark while the copy the shared endpoint read before
/// it has not recorded anything yet: both take the move's id, whatever
/// order they are processed in. The mark is written only once the hook on
/// the shared endpoint is deleted, so the two hooks exist together only
/// while the repository is marked shared. Within the window an event with
/// the same payload is taken for a copy: a tag deleted and pushed again at
/// the same commit, a branch pushed back to where it was and forward again
/// (the same `before` and `after`), a replay from Forgejo. Past it the same
/// payload is an event of its own, recorded under its delivery id; were it
/// sent to both hooks of a repository whose move keeps failing (still
/// marked shared), each copy could start a Run.
async fn moving_hook_try_id(
    st: &AppState,
    endpoint: &Endpoint,
    delivery: &scarab_forge::WebhookDelivery,
    bound: &scarab_forge::ResolvedRepo,
) -> Result<Option<String>, ApiError> {
    let Some(connections) = st.connections.as_ref() else {
        return Ok(None);
    };
    if bound.connection.kind != scarab_forge::ForgeKind::Forgejo || !endpoint.reaches(bound) {
        return Ok(None);
    }
    let identity = serde_json::to_vec(&(&delivery.event, &delivery.payload))
        .map_err(|e| ApiError::Internal(e.to_string()))?;
    let digest = <sha2::Sha256 as sha2::Digest>::digest(&identity);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let id = format!("{HOOK_MOVE_ID_PREFIX}{}:{hex}", bound.connection.id);
    let record = connections
        .delivery_record(scarab_forge::ForgeKind::Forgejo, &id)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    // Moving: still marked shared, or marked moved within the hour. The
    // shared endpoint reaches only a repository marked shared, so a copy
    // after the mark comes in on the connection's endpoint.
    let moving = match bound.hook {
        Some(scarab_forge::RepoHook::Shared) => true,
        Some(scarab_forge::RepoHook::Own) => bound
            .hook_moved_age_ms
            .is_some_and(|age| age <= HOOK_MOVE_COPY_WINDOW_MS),
        None => false,
    };
    let matched = match record {
        None => moving,
        Some(r) => !r.finished || r.age_ms <= HOOK_MOVE_COPY_WINDOW_MS,
    };
    Ok(matched.then_some(id))
}

/// How long after the first copy of an event arrived during a hook move a
/// delivery with the same payload is still matched to it, and how long
/// after a repository is marked moved its deliveries still take the move's
/// id ([`moving_hook_try_id`]): an hour, on both endpoints. Forgejo queues
/// both copies when the event happens and sends each once, so a late copy
/// is late by its delivery queue, seconds to minutes. A finished delivery's
/// replay from Forgejo after the hour, or an event with the same payload (a
/// tag pushed again at the same commit), runs. Measured by the store's
/// clock.
const HOOK_MOVE_COPY_WINDOW_MS: i64 = 60 * 60 * 1000;

/// Log a verified delivery of an event that starts nothing (flow audit
/// C16): its row in the delivery registry records that it came, and this
/// line why it did nothing.
fn ignored_event(forge: scarab_forge::ForgeKind, delivery_id: &str, why: &str) {
    tracing::info!(
        forge = forge.as_str(),
        delivery = %delivery_id,
        reason = %why,
        "webhook delivery ignored: the event starts nothing"
    );
}

/// When a bad signature was last logged (unix seconds), and how many came
/// since.
static BAD_SIGNATURE_LOGGED_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static BAD_SIGNATURES_UNLOGGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The answer to a delivery whose signature does not verify, logged (flow
/// audit C16) at most once a minute, with a count of the ones not logged
/// since: the post is unauthenticated, so nothing is stored for it and a
/// flood of them does not flood the log.
fn bad_signature(endpoint: &str) -> ApiError {
    use std::sync::atomic::Ordering;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let last = BAD_SIGNATURE_LOGGED_AT.load(Ordering::Relaxed);
    if now >= last + 60
        && BAD_SIGNATURE_LOGGED_AT
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let unlogged = BAD_SIGNATURES_UNLOGGED.swap(0, Ordering::Relaxed);
        tracing::warn!(
            endpoint,
            unlogged_since_last = unlogged,
            "a webhook delivery's signature did not verify; refused with 401 (a forge with an \
             old or wrong secret, or a forged post)"
        );
    } else {
        BAD_SIGNATURES_UNLOGGED.fetch_add(1, Ordering::Relaxed);
    }
    ApiError::Unauthorized
}

/// A Forgejo delivery's signature header (`X-Forgejo-Signature`, or
/// Gitea's).
fn forgejo_signature(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-forgejo-signature")
        .or_else(|| headers.get("x-gitea-signature"))
        .and_then(|v| v.to_str().ok())
}

/// A Forgejo delivery's id (`X-Forgejo-Delivery`, or Gitea's); empty when
/// it carries none.
fn forgejo_delivery_id(headers: &HeaderMap) -> String {
    let forgejo = header_str(headers, "x-forgejo-delivery");
    if forgejo.is_empty() {
        header_str(headers, "x-gitea-delivery")
    } else {
        forgejo
    }
}

fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string()
}
