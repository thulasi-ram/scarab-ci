//! Repos: the projects a caller sees, the repos a connection can reach,
//! an org's repo page, and binding and unbinding a repo with its webhook.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::forge::connections::{
    authorize_connection, deny_if_config_owned, may_administer_connection, web_repo_url,
};
use crate::api::forge::hooks::{try_register_webhook, HookOutcome};
use crate::api::forge::repo_identity::identity_ports;
use crate::auth::authenticate;
use crate::base::error::{ApiError, StrictJson};
use crate::base::forge::connections_config::connection_adapter;
use crate::base::orgs::refuse_reserved_org;
use crate::launch::repo_identity::pin_repo_identity;
use crate::launch::schedules::index_enabled_repo;
use crate::state::AppState;

/// One registered project (governed repo) in the repos list.
#[derive(Debug, Serialize, ToSchema)]
pub struct ProjectDto {
    pub org: String,
    pub project: String,
    /// The forge coordinate backing it (1:1 in v1).
    pub owner: String,
    pub name: String,
    /// The forge WEB base for this repo (e.g. `https://github.com/owner/name`) —
    /// what the UI appends `/commit/<sha>` or `/pull/<n>` to for deep links.
    /// Derived from the connection's kind + base_url (the stored base is the API
    /// host, which differs from the web host on GitHub).
    pub repo_url: String,
    /// The forge connection it is bound through: the `{id}` of
    /// `/v1/connections/{id}/…`, and the row of `GET /v1/connections` that
    /// says whether it is managed by configuration.
    pub connection_id: String,
    /// Epoch millis of the project's most recent run, or `null` if it has never
    /// run — the dashboard's recency signal. The domain carries no
    /// push/created_at yet, so never-run repos have no ordering key here.
    pub last_run_at: Option<i64>,
    /// Unix-ms since when its forge connection has not reached it (the
    /// GitHub App's installation stopped covering it), or `null`. The
    /// Project is kept; its events are ignored and no run can start until
    /// the forge covers it again or an admin disables it.
    pub unreachable_since: Option<i64>,
    /// Set when an operator moved the Project to its connection without
    /// reading the forge (`admin repair apply --forge-unchecked`): the
    /// connection it was moved from. The new connection's reach is
    /// unproven until the hourly repository check proves it; `null` once it
    /// has.
    pub reach_unproven_from: Option<String>,
}

/// List the registered projects (what the dashboard's
/// repo cards render). Scoped: global roles see all; otherwise only orgs/
/// projects the caller's bindings grant Read on.
#[utoipa::path(
    get,
    path = "/v1/repos",
    responses((status = 200, body = [ProjectDto]))
)]
pub(crate) async fn list_projects(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ProjectDto>>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let Some(connections) = st.connections.as_ref() else {
        return Ok(Json(Vec::new())); // no registry wired (dev): empty, honest
    };
    let conns = connections
        .list_connections()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let mut out = Vec::new();
    for conn in conns {
        let repos = connections
            .repos_of(&conn.id)
            .await
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;
        for repo in repos {
            let Some(resolved) = connections
                .resolve(&repo)
                .await
                .map_err(|e| ApiError::BadRequest(e.to_string()))?
            else {
                continue;
            };
            // Tenancy (ADR-0049): scoped callers see only their projects, and
            // an issued API token only those its own scope covers.
            if !caller.may_globally(Action::Read) {
                let scope = scarab_identity::Scope::Project {
                    org: resolved.org.clone(),
                    name: resolved.project.clone(),
                };
                if !caller.may(&st, Action::Read, &scope).await? {
                    continue;
                }
            }
            // Recency signal (ADR-0046): the tenant's most recent run, if any.
            let last_run_at = st
                .db
                .list_runs_for_tenant(&resolved.org, &resolved.project, &Default::default(), 1)
                .await?
                .first()
                .map(|r| r.created_at.0);
            let repo_url = web_repo_url(
                resolved.connection.kind,
                &resolved.connection.base_url,
                &repo.owner,
                &repo.name,
            );
            out.push(ProjectDto {
                org: resolved.org,
                project: resolved.project,
                owner: repo.owner,
                name: repo.name,
                repo_url,
                connection_id: resolved.connection.id,
                last_run_at,
                unreachable_since: resolved.unreachable_since,
                reach_unproven_from: resolved.reach_unproven_from,
            });
        }
    }
    // Most-recently-active first; never-run repos fall back to (org, project)
    // alphabetical (no push/created_at exists in the domain yet).
    out.sort_by(|a, b| {
        b.last_run_at
            .cmp(&a.last_run_at)
            .then_with(|| (&a.org, &a.project).cmp(&(&b.org, &b.project)))
    });
    Ok(Json(out))
}

/// `GET /v1/connections/{id}/available-repos`: what the connection's credential
/// reaches, and which of those Scarab already governs.
#[derive(Debug, Serialize, ToSchema)]
pub struct AvailableRepoDto {
    pub owner: String,
    pub name: String,
    /// Already a Project on this connection — the bind form renders it as done
    /// rather than offering a no-op that silently re-homes a live binding.
    pub bound: bool,
}

/// `POST /v1/connections/{id}/repos` body: the repo to bring under governance.
/// A key it does not name is 400.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BindRepoRequest {
    pub owner: String,
    pub name: String,
    /// Also create the forge-side webhook, so a push actually reaches Scarab.
    /// Defaults to **true**: a bound repo with no hook is a Project that silently
    /// never builds, which is not a state anyone asks for on purpose.
    #[serde(default = "default_true")]
    pub register_webhook: bool,
}

pub(crate) fn default_true() -> bool {
    true
}

/// The outcome of binding a repo: the Project it created, and what happened to
/// the webhook and its schedules.
#[derive(Debug, Serialize, ToSchema)]
pub struct BindRepoResultDto {
    /// The governed Project's natural key — `(owner, name)` in v1 (1 Project : 1
    /// RepoRef), the same mapping every bind uses.
    pub org: String,
    pub project: String,
    /// Is a webhook known to deliver this repository's events: a Forgejo
    /// hook Scarab registered and recorded, or a GitHub App whose webhook
    /// has delivered. `false` for a GitHub App with no delivery seen yet and
    /// for a GitHub token connection, where Scarab registers nothing;
    /// `webhook` says which (flow audit 0.18.0 L8).
    pub webhook_registered: bool,
    /// What is known of the webhook.
    pub webhook: BindWebhookDto,
    /// Why it is not there, or not recorded, when it is not. The binding
    /// still stands — see the handler's note on why a hook failure is
    /// reported rather than rolled back.
    pub webhook_error: Option<String>,
    /// Why the repository's `on: cron` schedules could not be read from its
    /// default branch when it was enabled; `null` when they were indexed,
    /// or when this call does not read them (Register webhook). The
    /// binding stands either way, and the next push to the default branch
    /// indexes them.
    pub schedules_error: Option<String>,
}

/// What is known of a repository's webhook after enabling it, or after its
/// Register webhook action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum BindWebhookDto {
    /// Forgejo: the hook posts to the connection's own endpoint, and that is
    /// recorded.
    Registered,
    /// Forgejo: the forge took the hook, but recording it failed. Its pushes
    /// start runs while the hook is there; Register webhook records it.
    NotRecorded,
    /// No hook was made (`webhook_error` says why).
    Failed,
    /// Not asked for (`register_webhook: false`).
    NotRequested,
    /// GitHub App: its one webhook carries every installation's events, and
    /// a delivery to it has been seen.
    GithubApp,
    /// GitHub App: no delivery to its webhook has been seen yet, so whether
    /// GitHub can reach Scarab is not known.
    GithubAppUnconfirmed,
    /// GitHub token connection: Scarab registers no webhook; add one on
    /// GitHub that posts to `/webhooks/github`.
    GithubToken,
}

impl BindRepoResultDto {
    /// The answer for `org/project`, from what registering its webhook came
    /// to (`None`: not asked for).
    fn new(
        org: String,
        project: String,
        hook: Option<HookOutcome>,
        schedules_error: Option<String>,
    ) -> Self {
        let webhook = match &hook {
            None => BindWebhookDto::NotRequested,
            Some(HookOutcome::Registered) => BindWebhookDto::Registered,
            Some(HookOutcome::NotRecorded(_)) => BindWebhookDto::NotRecorded,
            Some(HookOutcome::Failed(_)) => BindWebhookDto::Failed,
            Some(HookOutcome::GithubApp { confirmed: true }) => BindWebhookDto::GithubApp,
            Some(HookOutcome::GithubApp { confirmed: false }) => {
                BindWebhookDto::GithubAppUnconfirmed
            }
            Some(HookOutcome::GithubToken) => BindWebhookDto::GithubToken,
        };
        BindRepoResultDto {
            org,
            project,
            webhook_registered: matches!(
                webhook,
                BindWebhookDto::Registered | BindWebhookDto::GithubApp
            ),
            webhook,
            webhook_error: hook.as_ref().and_then(|h| h.failure()).map(str::to_string),
            schedules_error,
        }
    }
}

/// The repos a connection's credential can reach (ADR-0060) — the **pick-list**
/// the bind form offers instead of asking an admin to type `owner/name` and get
/// it right.
///
/// The forge is the authority on what a connection covers, so this is a live
/// call, not a cached view. An adapter that cannot enumerate answers 501 rather
/// than an empty list: "I cannot look" and "there is nothing there" must not read
/// the same, or an admin concludes their token is scoped wrong.
#[utoipa::path(
    get,
    path = "/v1/connections/{id}/available-repos",
    summary = "Repos this connection's credential can reach, for the bind pick-list",
    params(("id" = String, Path, description = "connection id")),
    responses(
        (status = 200, body = [AvailableRepoDto]),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry/forge wired"),
        (status = 501, description = "this forge adapter cannot enumerate repos")
    )
)]
pub(crate) async fn available_repos(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Vec<AvailableRepoDto>>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let forge = connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), &conn).await?;

    let reported = match forge.list_accessible_repos().await {
        Ok(repos) => repos,
        Err(scarab_forge::ForgeError::Unsupported(what)) => {
            return Err(ApiError::NotImplemented(format!(
                "{} cannot enumerate repos ({what})",
                conn.kind.as_str()
            )))
        }
        Err(e) => return Err(ApiError::BadRequest(e.to_string())),
    };
    let bound: std::collections::BTreeSet<scarab_forge::RepoRef> = connections
        .repos_of(&id)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .into_iter()
        .collect();
    // Listed as the forge reports them. Only those owned by the connection's
    // Org can be bound through it (git-bug 19b0a45); the bind says so.
    let mut out: Vec<AvailableRepoDto> = reported
        .into_iter()
        .map(|repo| AvailableRepoDto {
            bound: bound.contains(&repo),
            owner: repo.owner,
            name: repo.name,
        })
        .collect();
    out.sort_by(|a, b| (&a.owner, &a.name).cmp(&(&b.owner, &b.name)));
    Ok(Json(out))
}

/// `GET /v1/orgs/{org}/repos` query: a page of the org's repositories. A
/// key it does not name is 400 (flow audit L31): a misspelt `connection`
/// listed every connection's repositories.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrgReposQuery {
    /// 1-based page number (default 1).
    pub page: Option<u32>,
    /// Repositories per page (default [`DEFAULT_ORG_REPOS_PER_PAGE`], at most
    /// [`MAX_ORG_REPOS_PER_PAGE`]).
    pub per_page: Option<u32>,
    /// Only repositories whose name contains this text, ignoring case.
    pub q: Option<String>,
    /// Only repositories of this connection: enabled through it, or, when
    /// not enabled, reached through it. Only its forge is asked.
    pub connection: Option<String>,
}

/// Default page size for `GET /v1/orgs/{org}/repos`.
const DEFAULT_ORG_REPOS_PER_PAGE: u32 = 25;

/// Upper bound on its page size.
const MAX_ORG_REPOS_PER_PAGE: u32 = 100;

/// One repository of an org: enabled (a Project, bound through a connection)
/// or reachable through one of the org's connections and not enabled.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgRepoDto {
    pub owner: String,
    pub name: String,
    /// Is it a Project? Enabling binds it; disabling unbinds it.
    pub enabled: bool,
    /// The Project's name when enabled (the repo name).
    pub project: Option<String>,
    /// For an enabled repo: unix-ms since when its connection has not
    /// reached it (the GitHub App's installation stopped covering it), or
    /// `null`. Disable is the only way to remove it.
    pub unreachable_since: Option<i64>,
    /// Set when an operator moved the Project to its connection without
    /// reading the forge (`admin repair apply --forge-unchecked`): the
    /// connection it was moved from. The new connection's reach is
    /// unproven until the hourly repository check proves it; `null` once it
    /// has.
    pub reach_unproven_from: Option<String>,
    /// The connection it is bound through when enabled, else the one that
    /// reaches it: the `{id}` of the bind and unbind endpoints.
    pub connection_id: String,
    /// That connection's forge kind: `github` | `forgejo`.
    pub kind: String,
    /// The repository's page on the forge.
    pub repo_url: String,
    /// May the caller enable or disable it here? Needs Administer on the
    /// connection's org, and a connection not managed by configuration.
    pub can_change: bool,
    /// Is its connection managed by configuration? Then Enable, Disable and
    /// Register webhook are refused here, and the server registers or moves
    /// the repository's webhook at each start.
    pub managed_by_config: bool,
    /// Where an enabled Forgejo repository's webhook posts, as the server
    /// last recorded it; `null` for a GitHub repository (the App has one
    /// webhook for all of them) and for one not enabled.
    pub webhook: Option<RepoWebhookDto>,
}

/// Where an enabled Forgejo repository's webhook posts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RepoWebhookDto {
    /// Its connection's own endpoint, signed with the connection's secret.
    Own,
    /// The shared `/webhooks/forgejo`, signed with the server-wide secret:
    /// enabled before each connection had its own secret, and not moved
    /// yet. While that endpoint is open, anyone holding the secret can start
    /// Runs in it (`shared_webhook_open`); otherwise its deliveries are
    /// refused.
    Shared,
    /// No webhook recorded (flow audit L22): enabled by an older server
    /// during a rolling upgrade, or its registration failed when it was
    /// enabled. Its events start no Run unless a hook exists on the forge
    /// anyway: one the forge took when recording it failed (flow audit
    /// 0.18.0 L9). Register webhook registers and records one.
    Missing,
}

impl RepoWebhookDto {
    /// What an enabled repository's binding records, for a Forgejo one.
    fn of(kind: scarab_forge::ForgeKind, hook: Option<scarab_forge::RepoHook>) -> Option<Self> {
        if kind != scarab_forge::ForgeKind::Forgejo {
            return None;
        }
        Some(match hook {
            Some(scarab_forge::RepoHook::Own) => RepoWebhookDto::Own,
            Some(scarab_forge::RepoHook::Shared) => RepoWebhookDto::Shared,
            None => RepoWebhookDto::Missing,
        })
    }
}

/// A connection of the org that could not list its repositories, and why.
#[derive(Debug, Serialize, ToSchema)]
pub struct UnlistedConnectionDto {
    pub connection_id: String,
    pub reason: String,
}

/// `GET /v1/orgs/{org}/repos` response: one page of the org's repositories.
#[derive(Debug, Serialize, ToSchema)]
pub struct OrgReposPageDto {
    /// This page, sorted by name.
    pub repos: Vec<OrgRepoDto>,
    /// How many repositories match the query, across every page.
    pub total: usize,
    /// How many of the org's repositories are enabled, whatever the query.
    pub enabled_total: usize,
    pub page: u32,
    pub per_page: u32,
    /// Does the caller administer the org?
    pub can_administer: bool,
    /// Connections whose repositories could not be listed. Their enabled
    /// repositories are still in the list; the ones not enabled are not.
    pub unlisted: Vec<UnlistedConnectionDto>,
    /// Does `/webhooks/forgejo` take deliveries: `SCARAB_FORGEJO_WEBHOOK_SECRET`
    /// is set and the endpoint has not closed? A repository whose `webhook`
    /// is `shared` is then a security exposure (flow audit M1): anyone
    /// holding the secret can sign a push for it and start a Run there.
    pub shared_webhook_open: bool,
    /// Unix ms: when `/webhooks/forgejo` closes, or closed, seven days after
    /// the upgrade that gave each Forgejo connection its own endpoint; after
    /// it, a delivery there is refused with 410. `null` when unknown.
    pub shared_webhook_closes_at: Option<i64>,
}

/// The repositories of an org, one page at a time: every enabled one (a
/// Project) and every one the org's connections reach that is not enabled.
///
/// Enabling a repository is opt-in, so this is the list an admin enables
/// from (`POST /v1/connections/{id}/repos`) and disables from (`DELETE
/// /v1/connections/{id}/repos/{owner}/{name}`). The forge is asked live, as
/// the bind pick-list is (`…/available-repos`); no list of
/// available repositories is stored. The forge port returns a connection's
/// whole list, so the server pages the merged result.
///
/// Read on the org may list it; `can_change` says per row whether the caller
/// may also act on it.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/repos",
    summary = "An org's repositories, enabled and not, one page at a time",
    params(
        ("org" = String, Path, description = "org"),
        ("page" = Option<u32>, Query, description = "1-based page (default 1)"),
        ("per_page" = Option<u32>, Query, description = "repositories per page (default 25, max 100)"),
        ("q" = Option<String>, Query, description = "only names containing this text, ignoring case"),
        ("connection" = Option<String>, Query, description = "only repositories of this connection id")
    ),
    responses(
        (status = 200, body = OrgReposPageDto),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "no connection registry wired")
    )
)]
pub(crate) async fn org_repos(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<OrgReposQuery>,
) -> Result<Json<OrgReposPageDto>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let scope = scarab_identity::Scope::Org(org.clone());
    if !caller.may_globally(Action::Read) && !caller.may(&st, Action::Read, &scope).await? {
        return Err(ApiError::Forbidden);
    }
    let global_admin = caller.may_globally(Action::Administer);
    let can_administer = global_admin || caller.may(&st, Action::Administer, &scope).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    let registry = |e: scarab_forge::RegistryError| ApiError::BadRequest(e.to_string());
    let config_owned: std::collections::BTreeSet<String> = connections
        .config_owned_connection_ids()
        .await
        .map_err(registry)?
        .into_iter()
        .collect();
    let cutoff = connections.shared_hook_cutoff().await.map_err(registry)?;

    // May the caller bind and unbind through `conn` for this org? The same
    // rule the bind and unbind endpoints apply, so a row never offers an
    // action that answers 403, 404 or 409.
    let mut may_change: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let all = connections.list_connections().await.map_err(registry)?;
    for conn in &all {
        let ok = can_administer
            && !config_owned.contains(&conn.id)
            && conn.org.as_deref().is_none_or(|o| o == org)
            && may_administer_connection(&st, &caller, global_admin, conn).await?;
        may_change.insert(conn.id.clone(), ok);
    }

    // Keyed by (name, owner): sorted by name, one row per repository.
    let mut rows: std::collections::BTreeMap<(String, String), OrgRepoDto> =
        std::collections::BTreeMap::new();
    // Every Project homed in this org, whichever connection it is bound through.
    for conn in &all {
        for repo in connections.repos_of(&conn.id).await.map_err(registry)? {
            let Some(resolved) = connections.resolve(&repo).await.map_err(registry)? else {
                continue;
            };
            if resolved.org != org {
                continue;
            }
            rows.insert(
                (repo.name.clone(), repo.owner.clone()),
                OrgRepoDto {
                    repo_url: web_repo_url(conn.kind, &conn.base_url, &repo.owner, &repo.name),
                    owner: repo.owner,
                    name: repo.name,
                    enabled: true,
                    project: Some(resolved.project),
                    unreachable_since: resolved.unreachable_since,
                    reach_unproven_from: resolved.reach_unproven_from,
                    connection_id: conn.id.clone(),
                    kind: conn.kind.as_str().to_string(),
                    can_change: may_change.get(&conn.id).copied().unwrap_or(false),
                    managed_by_config: config_owned.contains(&conn.id),
                    webhook: RepoWebhookDto::of(conn.kind, resolved.hook),
                },
            );
        }
    }
    let enabled_total = rows.len();

    // What each connection serving the org reaches, owned by the org: only
    // those can be bound through it (git-bug 19b0a45).
    let mut unlisted = Vec::new();
    // With `?connection=`, only that connection's forge is asked.
    let only = q.connection.as_deref();
    for conn in all
        .iter()
        .filter(|c| c.org.as_deref() == Some(org.as_str()) && only.is_none_or(|id| c.id == id))
    {
        let reported =
            match connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), conn).await {
                Ok(forge) => forge.list_accessible_repos().await,
                Err(_) => Err(scarab_forge::ForgeError::Api(
                    "no forge adapter is wired for this connection".into(),
                )),
            };
        let reported = match reported {
            Ok(repos) => repos,
            Err(scarab_forge::ForgeError::Unsupported(_)) => {
                unlisted.push(UnlistedConnectionDto {
                    connection_id: conn.id.clone(),
                    reason: format!(
                        "{} cannot list its repositories, so only the enabled ones are listed",
                        conn.kind.as_str()
                    ),
                });
                continue;
            }
            Err(e) => {
                unlisted.push(UnlistedConnectionDto {
                    connection_id: conn.id.clone(),
                    reason: e.to_string(),
                });
                continue;
            }
        };
        for repo in reported.into_iter().filter(|r| r.owner == org) {
            rows.entry((repo.name.clone(), repo.owner.clone()))
                .or_insert_with(|| OrgRepoDto {
                    repo_url: web_repo_url(conn.kind, &conn.base_url, &repo.owner, &repo.name),
                    owner: repo.owner,
                    name: repo.name,
                    enabled: false,
                    project: None,
                    unreachable_since: None,
                    reach_unproven_from: None,
                    connection_id: conn.id.clone(),
                    kind: conn.kind.as_str().to_string(),
                    can_change: may_change.get(&conn.id).copied().unwrap_or(false),
                    managed_by_config: config_owned.contains(&conn.id),
                    webhook: None,
                });
        }
    }

    let needle =
        q.q.as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_lowercase);
    let matching: Vec<OrgRepoDto> = rows
        .into_values()
        .filter(|r| {
            only.is_none_or(|id| r.connection_id == id)
                && needle
                    .as_deref()
                    .is_none_or(|n| r.name.to_lowercase().contains(n))
        })
        .collect();
    let total = matching.len();
    let per_page = q
        .per_page
        .unwrap_or(DEFAULT_ORG_REPOS_PER_PAGE)
        .clamp(1, MAX_ORG_REPOS_PER_PAGE);
    let page = q.page.unwrap_or(1).max(1);
    let skip = (page as usize - 1).saturating_mul(per_page as usize);
    let repos = matching
        .into_iter()
        .skip(skip)
        .take(per_page as usize)
        .collect();
    Ok(Json(OrgReposPageDto {
        repos,
        total,
        enabled_total,
        page,
        per_page,
        can_administer,
        unlisted,
        shared_webhook_open: st
            .forgejo_webhook_secret
            .as_ref()
            .is_some_and(|s| !s.is_empty())
            && !cutoff.as_ref().is_some_and(|c| c.closed),
        shared_webhook_closes_at: cutoff.map(|c| c.closes_at),
    }))
}

/// Bind a repo to this connection — **which is how a Project comes into being**
/// (ADR-0060 part C).
///
/// There is no `projects` table: a Project *is* a `forge_repos` binding,
/// so this endpoint is the repo→Project onboarding flow — "Enable"
/// on the org's repositories page — for every forge. After it, the repo appears on `GET /v1/repos`, can hold
/// Environments and secrets, and its pushes resolve to a tenant. A GitHub
/// installation makes its repos available but binds none of them, so this is
/// the GitHub path too.
///
/// Registration is attempted **after** the binding lands and its failure is
/// *reported, not rolled back*: the binding is the durable governance fact, a
/// hook is a remote side effect on a system that may be momentarily unreachable,
/// and unbinding on a failed hook call would delete a Project an admin just
/// asked for. `POST …/repos/{owner}/{name}/webhook` retries.
#[utoipa::path(
    post,
    path = "/v1/connections/{id}/repos",
    summary = "Bind a repo to a connection, creating its Project, and register its webhook",
    params(("id" = String, Path, description = "connection id")),
    request_body = BindRepoRequest,
    responses(
        (status = 200, body = BindRepoResultDto),
        (status = 400, description = "missing owner/name, or a repo not owned by the connection's org"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or no registry wired"),
        (status = 409, description = "the repo is already bound to a different connection, or the org already has the Project under another case-spelling")
    )
)]
pub(crate) async fn bind_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    StrictJson(req): StrictJson<BindRepoRequest>,
) -> Result<Json<BindRepoResultDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    deny_if_config_owned(connections, &id, "its set of repositories").await?;
    let repo = scarab_forge::RepoRef {
        owner: req.owner.trim().to_string(),
        name: req.name.trim().to_string(),
    };
    if repo.owner.is_empty() || repo.name.is_empty() {
        return Err(ApiError::BadRequest("owner and name are required".into()));
    }
    refuse_reserved_org(&repo.owner, "own a bound repo")?;
    // A connection binds only its own Org's repos (git-bug 19b0a45): the
    // Project lands in the Org named by the repo's owner, and that must be
    // the Org whose admin is acting.
    if let Some(org) = conn.org.as_deref() {
        if repo.owner != org {
            return Err(ApiError::BadRequest(format!(
                "connection `{id}` serves org `{org}`; `{}/{}` is owned by `{}`, so it cannot \
                 be bound through it",
                repo.owner, repo.name, repo.owner
            )));
        }
    }

    // `bind_repo` upserts, so re-binding a repo owned by ANOTHER connection would
    // silently re-home a live Project onto a different forge account. A v1
    // `RepoRef` is globally unique across connections (ADR-0046), so this is a
    // conflict, not a move — except off a connection that does not serve
    // the repo's owner (unassigned, or another Org's), the one move the
    // registry allows (git-bug 19b0a45), which is how a repo leaves a legacy
    // connection for its own Org's. The registry checks the same rule in the
    // write itself, so a concurrent bind is refused too.
    let existing = connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if let Some(existing) = &existing {
        if existing.connection.id != id
            && existing.connection.org.as_deref() == Some(repo.owner.as_str())
        {
            return Err(ApiError::Conflict(format!(
                "{}/{} is already bound to connection `{}`; unbind it there first",
                repo.owner, repo.name, existing.connection.id
            )));
        }
    }
    // A repository that moves here off another Forgejo connection keeps
    // that connection's hook, whose endpoint now answers "repository not
    // enabled" to every event: the registration replaces it, as a re-sync's
    // move does (pre-release review 0.14.0 C-7).
    let former_hooks: Vec<String> = existing
        .filter(|e| e.connection.id != id && e.connection.kind == scarab_forge::ForgeKind::Forgejo)
        .map(|e| {
            crate::base::forge::hooks::connection_webhook_url(&st.public_url, &e.connection.id)
        })
        .into_iter()
        .collect();

    // A Project is one repository whatever the case of its name (flow audit
    // B16): a second spelling of a bound one would be a second Project
    // sharing the first one's overlays and Policies. Checked here for the
    // message, and again in the write under the Org's lock, which every bind
    // path goes through (flow audit L29).
    if let Some(bound) = connections
        .project_named(&repo.owner, &repo.name)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
    {
        if bound != repo.name {
            return Err(ApiError::Conflict(format!(
                "{}/{bound} is already enabled; a repository's name is matched ignoring case, \
                 so {}/{} is the same Project. Disable {}/{bound} first to enable it under \
                 another spelling",
                repo.owner, repo.owner, repo.name, repo.owner
            )));
        }
    }

    // Project name = repo name, org = repo owner — the mapping every bind uses
    // (and that GitHub installations used when they bound repos), so a Project
    // bound here is indistinguishable from an older auto-registered one.
    connections
        .bind_repo(&id, &repo, &repo.owner, &repo.name)
        .await
        .map_err(|e| match e {
            scarab_forge::RegistryError::BoundElsewhere { .. }
            | scarab_forge::RegistryError::SpelledOtherwise { .. } => {
                ApiError::Conflict(e.to_string())
            }
            e => ApiError::BadRequest(e.to_string()),
        })?;
    // Which repository on the forge this Project is (flow audit B11),
    // recorded now when none is. A Forgejo hook's registration reads it
    // itself, before it makes the hook.
    if conn.kind != scarab_forge::ForgeKind::Forgejo || !req.register_webhook {
        if let Ok(forge) =
            connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), &conn).await
        {
            pin_repo_identity(
                identity_ports(&st, connections.as_ref()),
                forge.as_ref(),
                &conn,
                &repo,
                scarab_forge::ForgeIdRead::ByAdmin,
            )
            .await;
        }
    }
    let hook = if req.register_webhook {
        Some(try_register_webhook(&st, &conn, &repo, former_hooks).await)
    } else {
        None
    };
    let schedules_error = index_schedules(&st, connections.as_ref(), &conn, &repo).await;
    Ok(Json(BindRepoResultDto::new(
        repo.owner,
        repo.name,
        hook,
        schedules_error,
    )))
}

/// Index the `on: cron` schedules of `repo`, just enabled through `conn`
/// (flow audit 0.18.0 M3), as a push to its default branch would. Why they
/// could not be read, when they could not; logged too. A server with no
/// schedule store indexes nothing and reports nothing.
async fn index_schedules(
    st: &AppState,
    connections: &dyn scarab_forge::ForgeConnectionStore,
    conn: &scarab_forge::ForgeConnection,
    repo: &scarab_forge::RepoRef,
) -> Option<String> {
    let store = st.schedules.as_deref()?;
    let result = async {
        let forge = connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), conn)
            .await
            .map_err(|_| "no forge adapter is wired for this connection".to_string())?;
        let bound = connections
            .resolve(repo)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "the repository is no longer enabled".to_string())?;
        index_enabled_repo(
            identity_ports(st, connections),
            forge.as_ref(),
            store,
            &bound,
            repo,
        )
        .await
    }
    .await;
    match result {
        Ok(count) => {
            tracing::info!(
                org = %repo.owner,
                project = %repo.name,
                schedules = count,
                "cron: indexed the schedules of an enabled repository"
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                org = %repo.owner,
                project = %repo.name,
                "cron: the schedules of an enabled repository could not be read; the next push \
                 to its default branch indexes them: {e}"
            );
            Some(e)
        }
    }
}

/// Register (or re-register) a bound repo's webhook — the retry for the one step
/// of onboarding that depends on the forge being reachable *right now*.
///
/// Only for a repo this connection already governs: registering a hook that
/// points at Scarab for a repo Scarab has no Project for would produce deliveries
/// that resolve to nothing.
#[utoipa::path(
    post,
    path = "/v1/connections/{id}/repos/{owner}/{name}/webhook",
    summary = "Register the forge-side webhook for a bound repo",
    params(
        ("id" = String, Path, description = "connection id"),
        ("owner" = String, Path, description = "repo owner"),
        ("name" = String, Path, description = "repo name")
    ),
    responses(
        (status = 200, body = BindRepoResultDto),
        (status = 400, description = "the forge rejected the registration"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or the repo is not bound to it")
    )
)]
pub(crate) async fn register_repo_webhook(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, owner, name)): Path<(String, String, String)>,
) -> Result<Json<BindRepoResultDto>, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    deny_if_config_owned(
        connections,
        &id,
        "webhook registration for its repositories",
    )
    .await?;
    let repo = scarab_forge::RepoRef { owner, name };
    let resolved = connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .filter(|r| r.connection.id == id)
        .ok_or(ApiError::NotFound)?;

    let hook = try_register_webhook(&st, &conn, &repo, Vec::new()).await;
    if let Some(e) = hook.failure() {
        return Err(ApiError::BadRequest(e.to_string()));
    }
    Ok(Json(BindRepoResultDto::new(
        resolved.org,
        resolved.project,
        Some(hook),
        None,
    )))
}

/// Unbind a repo — **which removes its Project** (ADR-0060 part C).
///
/// The inverse of the bind above: the binding is the Project, so the repo
/// stops running. Only the binding is deleted: the Project's overlays,
/// privilege grants, scoped secrets and role bindings are keyed by its name
/// and stay, and apply again if the repo (or a new one of that name) is bound
/// later (flow audit B10). Re-sync never does this on a forge's say-so; this is
/// an explicit, human-addressed endpoint. It is permanent: no installation
/// delivery or re-sync binds the repo again; only another explicit bind does.
///
/// The forge-side webhook is deliberately **left in place**. Deleting hooks is
/// not in the forge port (it exposes registration only), and a stale hook is
/// harmless: an unbound repo's deliveries resolve to nothing and are dropped.
#[utoipa::path(
    delete,
    path = "/v1/connections/{id}/repos/{owner}/{name}",
    summary = "Unbind a repo from a connection, removing its Project",
    params(
        ("id" = String, Path, description = "connection id"),
        ("owner" = String, Path, description = "repo owner"),
        ("name" = String, Path, description = "repo name")
    ),
    responses(
        (status = 204, description = "repo unbound"),
        (status = 403, description = "requires Administer on the org"),
        (status = 404, description = "no such connection, or the repo is not bound to it")
    )
)]
pub(crate) async fn unbind_repo(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((id, owner, name)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let conn = authorize_connection(&st, &headers, &id).await?;
    let connections = st.connections.as_ref().ok_or(ApiError::NotFound)?;
    deny_if_config_owned(connections, &id, "its set of repositories").await?;
    let repo = scarab_forge::RepoRef { owner, name };
    // A connection that serves an Org governs that Org's repos only
    // (git-bug 19b0a45): another owner's binding on it is not its admin's
    // to remove, whatever the row says.
    if conn.org.as_deref().is_some_and(|org| org != repo.owner) {
        return Err(ApiError::NotFound);
    }
    // 404 rather than a silent 204 for a repo this connection does not govern: an
    // unbind aimed at the wrong connection must not read as "already gone".
    connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?
        .filter(|r| r.connection.id == id)
        .ok_or(ApiError::NotFound)?;
    connections
        .unbind_repo(&id, &repo)
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    // A Diagnosis of the Project closes with it.
    crate::api::forge::repo_identity::sweep_diagnoses(&st).await;
    Ok(StatusCode::NO_CONTENT)
}
