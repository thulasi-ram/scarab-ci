//! A Project's move to another connection of its Org (git-bug ea2fa30):
//! what the forge must confirm through the connection it moves to, before
//! the move is stored as a Diagnosis, again before its Repair is applied,
//! and what is done on the forge around the Repair. The database side, one
//! transaction under the locks of both connections and the binding, is the
//! `DiagnosisStore`'s.
//!
//! Through the target connection the forge must answer, for the Project's
//! `owner/name`, the repository id the Project records, owned by the
//! account both connections serve, and the connection must reach that
//! repository the way the server uses it. Reading a repository is not that
//! proof (any credential reads a public one). A GitHub App connection
//! proves it by minting a token on its installation for that repository id
//! ([`ForgePort::prove_reach`]); a Forgejo connection by putting its
//! webhook on the repository, which the Repair does before the binding
//! moves, so no event falls between two hooks.
//!
//! The org admin's API, the operator's command and the hourly repository
//! check all come here; it reads no `AppState`.

use std::future::Future;
use std::sync::Arc;

use tokio::time::Instant;

use scarab_forge::{
    github_app_of, ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind,
    ForgePort, GithubAppStore, RepoHook, RepoRef, ResolvedRepo, UnprovenReach,
};
use scarab_project::repair::ConnectionMove;
use scarab_secrets::SecretProvider;

use super::hooks::{connection_webhook_url, put_hook, shared_webhook_url};
use super::{logged_call, registry_words};

/// What a move reads and writes on the forge, and what it reads of the
/// registry.
#[derive(Clone, Copy)]
pub struct MovePorts<'a> {
    pub connections: &'a dyn ForgeConnectionStore,
    /// The GitHub Apps Orgs registered; `None` where none are kept.
    pub github_apps: Option<&'a dyn GithubAppStore>,
    /// The per-connection adapters. A move reads the forge through the
    /// connection it moves to, never through the binding's routing (which
    /// picks the connection it leaves): without them every move is refused.
    pub adapters: Option<&'a dyn ForgeAdapters>,
    /// Where a Forgejo connection's webhook secret is; `None`: no hook can
    /// be put, and a move to a Forgejo connection is refused.
    pub secrets: Option<&'a dyn SecretProvider>,
    pub public_url: &'a str,
}

/// Why a move is refused, as the API answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalCode {
    /// No such Project or connection in the Org.
    NotFound,
    /// The connections are not of one forge and one known account, or the
    /// target's App is another Org's or not registered.
    ConnectionMismatch,
    /// GitHub has not confirmed the target App's webhook.
    AppWebhookUnconfirmed,
    /// Through the target the forge answers another repository id.
    IdsDiffer,
    /// Through the target the repository's owner is another account.
    OwnerDiffers,
    /// The target does not reach the repository (no token for its id, or no
    /// such repository through it).
    NotReached,
    /// The forge or the registry could not be read; nothing is known.
    ForgeUnread,
    /// As [`ForgeUnread`](Self::ForgeUnread), and asking for another
    /// repository now would end the same way: the forge is limiting the
    /// server's requests, or did not answer in the time a request may take.
    /// Whoever checks or moves several Projects stops here.
    ForgeBusy,
    /// The target's webhook could not be put on the repository.
    HookFailed,
    /// The Project or a connection changed since the move was checked.
    DiagnosisStale,
}

impl RefusalCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::ConnectionMismatch => "connection_mismatch",
            Self::AppWebhookUnconfirmed => "app_webhook_unconfirmed",
            Self::IdsDiffer => "ids_differ",
            Self::OwnerDiffers => "owner_differs",
            Self::NotReached => "not_reached",
            Self::ForgeUnread | Self::ForgeBusy => "forge_unread",
            Self::HookFailed => "hook_failed",
            Self::DiagnosisStale => "diagnosis_stale",
        }
    }
}

/// Why a move is refused; nothing was stored or changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveRefusal {
    pub code: RefusalCode,
    pub message: String,
}

fn refuse<T>(code: RefusalCode, message: String) -> Result<T, MoveRefusal> {
    Err(MoveRefusal { code, message })
}

fn unread(e: scarab_forge::RegistryError) -> MoveRefusal {
    MoveRefusal {
        code: RefusalCode::ForgeUnread,
        message: registry_words(&e),
    }
}

fn label(repo: &RepoRef) -> String {
    format!("{}/{}", repo.owner, repo.name)
}

/// The connection `id` of `org`. Another Org's is `not_found`, as one that
/// does not exist: its id is not disclosed.
async fn org_connection(
    ports: MovePorts<'_>,
    org: &str,
    id: &str,
) -> Result<ForgeConnection, MoveRefusal> {
    let found = ports
        .connections
        .get_connection(id)
        .await
        .map_err(unread)?
        .filter(|c| c.org.as_deref() == Some(org));
    match found {
        Some(c) => Ok(c),
        None => refuse(
            RefusalCode::NotFound,
            format!("{org} has no connection `{id}`"),
        ),
    }
}

/// The binding of `repo` in `org` and the connection `to_connection_id` of
/// `org`. Another Org's binding or connection is `not_found`, as one that
/// does not exist: its id is not disclosed.
async fn locate(
    ports: MovePorts<'_>,
    org: &str,
    repo: &RepoRef,
    to_connection_id: &str,
) -> Result<(ResolvedRepo, ForgeConnection), MoveRefusal> {
    let binding = ports
        .connections
        .resolve(repo)
        .await
        .map_err(unread)?
        .filter(|b| b.org == org);
    let Some(binding) = binding else {
        return refuse(
            RefusalCode::NotFound,
            format!("{org} has no Project {}", label(repo)),
        );
    };
    let to = org_connection(ports, org, to_connection_id).await?;
    Ok((binding, to))
}

/// Whether `from` and `to` both serve `org` on one forge and one known
/// account; that account's id.
fn same_account(
    org: &str,
    from: &ForgeConnection,
    to: &ForgeConnection,
) -> Result<u64, MoveRefusal> {
    let mismatch = |why: String| refuse(RefusalCode::ConnectionMismatch, why);
    if from.id == to.id {
        return mismatch(format!("the Project is bound through `{}` already", to.id));
    }
    if from.org.as_deref() != Some(org) {
        return mismatch(format!(
            "connection `{}` does not serve {org}: re-sync `{}`, which moves {org}'s Projects \
             off connections that do not serve it",
            from.id, to.id
        ));
    }
    if from.kind != to.kind
        || from.base_url.trim_end_matches('/') != to.base_url.trim_end_matches('/')
    {
        return mismatch(format!(
            "`{}` ({} at {}) and `{}` ({} at {}) are not the same forge",
            from.id,
            from.kind.as_str(),
            from.base_url,
            to.id,
            to.kind.as_str(),
            to.base_url
        ));
    }
    let remedy = |c: &ForgeConnection| match c.kind {
        ForgeKind::GitHub => format!(
            "GitHub reports the account of `{}` with its installation's next delivery",
            c.id
        ),
        _ => format!("re-sync `{}` so its account is recorded", c.id),
    };
    match (from.account_id, to.account_id) {
        (Some(a), Some(b)) if a == b => {}
        (Some(a), Some(b)) => {
            return mismatch(format!(
                "`{}` serves account {a} and `{}` serves account {b}: a Project moves only \
                 between connections of one account",
                from.id, to.id
            ))
        }
        (None, _) => {
            return mismatch(format!(
                "the account `{}` serves is not known yet; {}",
                from.id,
                remedy(from)
            ))
        }
        (_, None) => {
            return mismatch(format!(
                "the account `{}` serves is not known yet; {}",
                to.id,
                remedy(to)
            ))
        }
    }
    if to.kind == ForgeKind::GitHub && to.installation_id.is_none() {
        return mismatch(format!(
            "`{}` is not pinned to a GitHub installation",
            to.id
        ));
    }
    Ok(to.account_id.unwrap_or_default())
}

/// The target's registered GitHub App must be `org`'s, with a webhook
/// GitHub confirmed (its deliveries would not verify otherwise).
async fn target_app(
    ports: MovePorts<'_>,
    org: &str,
    to: &ForgeConnection,
) -> Result<(), MoveRefusal> {
    let Some(app) = github_app_of(to) else {
        return Ok(());
    };
    let registered = match ports.github_apps {
        Some(apps) => apps.github_app(app).await.map_err(|e| MoveRefusal {
            code: RefusalCode::ForgeUnread,
            message: registry_words(&e),
        })?,
        None => None,
    };
    match registered {
        Some(a) if a.org != org => refuse(
            RefusalCode::ConnectionMismatch,
            format!(
                "GitHub App {app} of `{}` is registered for another Org",
                to.id
            ),
        ),
        Some(a) if !a.hook_confirmed => refuse(
            RefusalCode::AppWebhookUnconfirmed,
            format!(
                "GitHub has not confirmed the webhook of App {app} ({}): its deliveries would \
                 not verify. Rotate its webhook secret in Settings > GitHub Apps first",
                a.name
            ),
        ),
        Some(_) => Ok(()),
        None => refuse(
            RefusalCode::ConnectionMismatch,
            format!("GitHub App {app} of `{}` is not registered", to.id),
        ),
    }
}

/// The adapter of connection `conn` itself. Without a per-connection
/// factory there is none: the repo-routed port would read through the
/// connection the binding is on, not `conn`.
async fn adapter(
    ports: MovePorts<'_>,
    conn: &ForgeConnection,
) -> Result<Arc<dyn ForgePort>, MoveRefusal> {
    let Some(adapters) = ports.adapters else {
        return refuse(
            RefusalCode::ForgeUnread,
            format!(
                "this server has no forge adapter per connection, so it cannot read the forge \
                 through `{}`",
                conn.id
            ),
        );
    };
    adapters
        .adapter_for_connection(conn)
        .await
        .map_err(|e| MoveRefusal {
            code: RefusalCode::ForgeUnread,
            message: logged_call(&e, &format!("use connection `{}`", conn.id)),
        })
}

/// A forge error as a refusal: the forge did not answer, or is limiting
/// the server's requests.
fn forge_unread(to: &ForgeConnection, e: ForgeError) -> MoveRefusal {
    MoveRefusal {
        code: match e {
            ForgeError::RateLimited { .. } => RefusalCode::ForgeBusy,
            _ => RefusalCode::ForgeUnread,
        },
        message: match e {
            ForgeError::RateLimited {
                retry_after_secs, ..
            } => format!(
                "the forge is limiting the server's requests through `{}`; try again{}",
                to.id,
                retry_after_secs.map_or_else(String::new, |s| format!(" in {s} seconds"))
            ),
            e => logged_call(&e, &format!("read the repository through `{}`", to.id)),
        },
    }
}

/// Read `repo` through `to`: the id must be `recorded`, the owner
/// `account`, and a GitHub connection must prove it reaches that id. The
/// owner's login, as the forge answered.
async fn read_through(
    ports: MovePorts<'_>,
    to: &ForgeConnection,
    repo: &RepoRef,
    recorded: u64,
    account: u64,
) -> Result<Option<String>, MoveRefusal> {
    let forge = adapter(ports, to).await?;
    let answer = match forge.repository_identity(repo).await {
        Ok(a) => a,
        Err(ForgeError::NotFound(_)) => {
            return refuse(
                RefusalCode::NotReached,
                format!(
                    "through `{}` the forge has no repository {}",
                    to.id,
                    label(repo)
                ),
            )
        }
        Err(e) => return Err(forge_unread(to, e)),
    };
    if answer.id != recorded {
        return refuse(
            RefusalCode::IdsDiffer,
            format!(
                "through `{}` the forge answers id {} for {}; the Project records {recorded}. If \
                 the repository was deleted and created again, its Diagnosis is on the Repairs \
                 page after the next repository check",
                to.id,
                answer.id,
                label(repo)
            ),
        );
    }
    if answer.owner_id != Some(account) {
        return refuse(
            RefusalCode::OwnerDiffers,
            format!(
                "through `{}` the forge says {} is owned by {}, not by account {account}, the \
                 one both connections serve",
                to.id,
                label(repo),
                answer.owner_id.map_or_else(
                    || "an account it did not name".to_string(),
                    |o| format!("account {o}")
                )
            ),
        );
    }
    if to.kind == ForgeKind::GitHub {
        match forge.prove_reach(repo, recorded).await {
            Ok(true) => {}
            Ok(false) => {
                return refuse(
                    RefusalCode::NotReached,
                    format!(
                        "GitHub refused `{}` a token for {} (id {recorded}): add the \
                         repository to the App's installation on GitHub, and check the App may \
                         read contents and write commit statuses",
                        to.id,
                        label(repo)
                    ),
                )
            }
            Err(ForgeError::Unsupported(why)) => {
                return refuse(
                    RefusalCode::NotReached,
                    format!("`{}` cannot prove it reaches {}: {why}", to.id, label(repo)),
                )
            }
            Err(e) => return Err(forge_unread(to, e)),
        }
    }
    Ok(answer.owner_login)
}

/// A move checked on the forge: the facts a Diagnosis of it stores, and
/// what a person should know of it beside what it changes.
pub struct Checked {
    pub facts: ConnectionMove,
    pub notes: Vec<String>,
}

/// Check the move of `repo`, a Project of `org`, to connection
/// `to_connection_id` of `org` (an org admin asked for it): both
/// connections serve `org` on one forge and one known account, and through
/// the target the forge answers the id the Project records, owned by that
/// account, and the reach proof holds. Stores nothing.
pub async fn check(
    ports: MovePorts<'_>,
    org: &str,
    repo: &RepoRef,
    to_connection_id: &str,
) -> Result<Checked, MoveRefusal> {
    let (binding, to) = locate(ports, org, repo, to_connection_id).await?;
    let Some(recorded) = binding.forge_repo_id else {
        return refuse(
            RefusalCode::ConnectionMismatch,
            format!(
                "the Project {} has no repository id recorded yet; its next delivery or the \
                 hourly repository check records it",
                label(repo)
            ),
        );
    };
    let repo = repo.clone();
    let account = same_account(org, &binding.connection, &to)?;
    target_app(ports, org, &to).await?;
    let login = read_through(ports, &to, &repo, recorded, account).await?;
    let facts = ConnectionMove {
        owner: repo.owner,
        name: repo.name,
        from_connection_id: binding.connection.id.clone(),
        to_connection_id: to.id.clone(),
        forge_repo_id: recorded,
        account_id: account,
        account_login: login,
        to_installation_id: to.installation_id,
        to_github_app_id: github_app_of(&to),
    };
    let notes = notes(ports, Moving::one(&facts), false).await;
    Ok(Checked { facts, notes })
}

/// `read`, a read of the forge through connection `to`, unless it takes
/// longer than `by`: an adapter waits minutes for a forge that limits its
/// requests, and a request that asks about many repositories cannot. A read
/// given up on changes nothing.
async fn answered<T>(
    by: Instant,
    to: &str,
    read: impl Future<Output = Result<T, MoveRefusal>>,
) -> Result<T, MoveRefusal> {
    match tokio::time::timeout_at(by, read).await {
        Ok(answer) => answer,
        Err(_) => refuse(
            RefusalCode::ForgeBusy,
            format!(
                "the forge did not answer through `{to}` in time; it may be limiting the \
                 server's requests. Try again later"
            ),
        ),
    }
}

/// The Projects of `org` bound through connection `from`, by name, when a
/// move of them to connection `to` can be checked at all: both connections
/// are `org`'s, on one forge and one known account, and the target's App is
/// `org`'s. The forge is not read. Another Org's connection is `not_found`,
/// and a repository of another Org is not listed.
pub async fn projects_to_move(
    ports: MovePorts<'_>,
    org: &str,
    from: &str,
    to: &str,
) -> Result<Vec<RepoRef>, MoveRefusal> {
    let from = org_connection(ports, org, from).await?;
    let to = org_connection(ports, org, to).await?;
    same_account(org, &from, &to)?;
    target_app(ports, org, &to).await?;
    let mut projects = ports.connections.repos_of(&from.id).await.map_err(unread)?;
    // A binding's Org is its owner; the store refuses to move any other.
    projects.retain(|r| r.owner == org);
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(projects)
}

/// [`check`] one of the [`projects_to_move`] from connection `from`, giving
/// up on the forge at `by`. Refused when the Project is bound through
/// another connection by now.
pub async fn check_from(
    ports: MovePorts<'_>,
    org: &str,
    repo: &RepoRef,
    from: &str,
    to: &str,
    by: Instant,
) -> Result<Checked, MoveRefusal> {
    let checked = answered(by, to, check(ports, org, repo, to)).await?;
    if checked.facts.from_connection_id != from {
        return refuse(
            RefusalCode::DiagnosisStale,
            format!("{} is no longer bound through `{from}`", label(repo)),
        );
    }
    Ok(checked)
}

/// Read `f` on the forge again: the Project is still bound through the
/// connection it moves from, recording the id the move names; the
/// connections still match; and through the target the forge answers the
/// same id and owner and the reach proof holds. Changes nothing. The target
/// connection.
async fn verify(
    ports: MovePorts<'_>,
    org: &str,
    f: &ConnectionMove,
) -> Result<ForgeConnection, MoveRefusal> {
    let stale = |why: String| refuse(RefusalCode::DiagnosisStale, why);
    let repo = f.repo();
    let binding = ports.connections.resolve(&repo).await.map_err(unread)?;
    match binding {
        Some(b)
            if b.org == org
                && b.connection.id == f.from_connection_id
                && b.forge_repo_id == Some(f.forge_repo_id) => {}
        Some(b) if b.org == org && b.connection.id == f.to_connection_id => {
            return stale(format!(
                "{} is bound through `{}` already; nothing was changed",
                label(&repo),
                f.to_connection_id
            ))
        }
        Some(_) => {
            return stale(format!(
                "{} is no longer bound through `{}` with repository id {}; nothing was changed",
                label(&repo),
                f.from_connection_id,
                f.forge_repo_id
            ))
        }
        None => {
            return stale(format!(
                "{} is not enabled now; nothing was changed",
                label(&repo)
            ))
        }
    }
    let read = |id: &str| {
        let id = id.to_string();
        async move { ports.connections.get_connection(&id).await.map_err(unread) }
    };
    let (Some(from), Some(to)) = (
        read(&f.from_connection_id).await?,
        read(&f.to_connection_id).await?,
    ) else {
        return stale("a connection of the move is gone; nothing was changed".to_string());
    };
    if to.org.as_deref() != Some(org) {
        return stale(format!(
            "`{}` no longer serves {org}; nothing was changed",
            to.id
        ));
    }
    let account = same_account(org, &from, &to).map_err(|r| MoveRefusal {
        code: RefusalCode::DiagnosisStale,
        message: format!("{}; nothing was changed", r.message),
    })?;
    if account != f.account_id {
        return stale(
            "the connections serve another account than when the move was checked; check it \
             again"
                .to_string(),
        );
    }
    target_app(ports, org, &to).await?;
    read_through(ports, &to, &repo, f.forge_repo_id, f.account_id).await?;
    Ok(to)
}

/// What an open move's review shows: why its Repair would be refused now,
/// and what to know beside what it changes. Reads the forge, changes
/// nothing on it.
pub async fn review(
    ports: MovePorts<'_>,
    org: &str,
    f: &ConnectionMove,
) -> (Option<String>, Vec<String>) {
    let blocked = verify(ports, org, f).await.err().map(|r| r.message);
    (blocked, notes(ports, Moving::one(f), false).await)
}

/// [`verify`] `f`, for its Repair by an org admin or an operator. For a
/// Forgejo target the connection's webhook is then put on the repository,
/// beside the old one, and `true` says so: the binding records it in the
/// Repair's transaction, and [`settle`] removes the old one once the Repair
/// is applied, or the new one when it was refused.
pub async fn confirm(
    ports: MovePorts<'_>,
    org: &str,
    f: &ConnectionMove,
) -> Result<bool, MoveRefusal> {
    let to = verify(ports, org, f).await?;
    put_target_hook(ports, &to, f).await
}

/// [`confirm`] `f` as one of several moves in one request: the forge is
/// read until `by` at most, before anything is changed on it.
pub async fn confirm_by(
    ports: MovePorts<'_>,
    org: &str,
    f: &ConnectionMove,
    by: Instant,
) -> Result<bool, MoveRefusal> {
    let to = answered(by, &f.to_connection_id, verify(ports, org, f)).await?;
    put_target_hook(ports, &to, f).await
}

/// For a Forgejo target `to`, put its webhook on the repository of `f`:
/// `true` when it was put.
async fn put_target_hook(
    ports: MovePorts<'_>,
    to: &ForgeConnection,
    f: &ConnectionMove,
) -> Result<bool, MoveRefusal> {
    let repo = f.repo();
    if to.kind != ForgeKind::Forgejo {
        return Ok(false);
    }
    let hook_failed = |why: String| {
        refuse(
            RefusalCode::HookFailed,
            format!(
                "the webhook of `{}` could not be put on {}: {why}. Nothing was changed",
                to.id,
                label(&repo)
            ),
        )
    };
    let Some(secrets) = ports.secrets else {
        return hook_failed("the server has no secret store for its webhook secret".into());
    };
    let forge = adapter(ports, to).await?;
    if let Err(why) = put_hook(
        ports.connections,
        secrets,
        forge.as_ref(),
        ports.public_url,
        to,
        &repo,
        Vec::new(),
    )
    .await
    {
        return hook_failed(why);
    }
    Ok(true)
}

/// What [`settle`] did after a Repair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Settled {
    /// What is left for a person, one line each.
    pub follow_up: Vec<String>,
    /// For a Repair not applied after [`confirm`] put the target's webhook:
    /// whether that webhook was removed again. `None` when none was put or
    /// the Repair was applied.
    pub hook_withdrawn: Option<bool>,
}

/// After the Repair of `f`, whose [`confirm`] answered `hook_put`. When it
/// was `applied`, remove the old connection's webhook, and say so when it
/// could not be ([`left_after`] has the rest a person should know). When it
/// was not, the new webhook [`confirm`] put is removed only when the Project
/// is not bound through the target: a concurrent Repair of the same move, an
/// enable on the target meanwhile, or a store error after the commit all
/// leave the Project there, and that webhook is then the one its events
/// arrive through.
pub async fn settle(
    ports: MovePorts<'_>,
    f: &ConnectionMove,
    hook_put: bool,
    applied: bool,
) -> Settled {
    if applied {
        return Settled {
            follow_up: finish(ports, f).await,
            hook_withdrawn: None,
        };
    }
    if !hook_put {
        return Settled::default();
    }
    let withdrawn = withdraw(ports, f).await;
    let removed = withdrawn == Ok(true);
    let follow_up = match withdrawn {
        Ok(true) => Vec::new(),
        Ok(false) => vec![format!(
            "{} is bound through `{}`: its webhook stays on the repository",
            label(&f.repo()),
            f.to_connection_id
        )],
        Err(why) => vec![format!(
            "The webhook of `{}` put on {} for this Repair is still there ({why}). Its endpoint \
             refuses the repository's events while the Project is bound elsewhere; remove it in \
             the repository's settings on the forge",
            f.to_connection_id,
            label(&f.repo())
        )],
    };
    Settled {
        follow_up,
        hook_withdrawn: Some(removed),
    }
}

/// Remove the target's webhook [`confirm`] put on the repository, unless
/// the Project is bound through the target (or that cannot be read):
/// `Ok(true)` removed, `Ok(false)` kept on purpose.
///
/// The binding is read without its lock, which the forge call cannot be
/// held under. Another Repair of the same move that commits between that
/// read and the removal leaves the Project bound through the target with
/// no webhook. For that, this Repair must have been refused for a reason
/// the other's passes milliseconds later: a Diagnosis of the repository
/// created again that is closed in that time, or a database error that
/// ends. A refusal because the move was repaired or closed reads the
/// binding after that commit and keeps the webhook. The Settings tab's
/// Register webhook puts it back.
async fn withdraw(ports: MovePorts<'_>, f: &ConnectionMove) -> Result<bool, String> {
    let repo = f.repo();
    let bound = ports
        .connections
        .resolve(&repo)
        .await
        .map_err(|e| registry_words(&e))?;
    if bound.is_some_and(|b| b.connection.id == f.to_connection_id) {
        return Ok(false);
    }
    let to = ports
        .connections
        .get_connection(&f.to_connection_id)
        .await
        .map_err(|e| registry_words(&e))?
        .ok_or_else(|| format!("`{}` is gone", f.to_connection_id))?;
    let forge = adapter(ports, &to).await.map_err(|r| r.message)?;
    let url = connection_webhook_url(ports.public_url, &to.id);
    forge
        .remove_webhooks(&repo, &[url])
        .await
        .map_err(|e| logged_call(&e, "remove the webhook"))?;
    Ok(true)
}

/// Remove the old connection's webhook after the Repair of `f` was applied,
/// for a Forgejo target (its endpoint refuses the repository already). One
/// line for a person when it could not be.
async fn finish(ports: MovePorts<'_>, f: &ConnectionMove) -> Vec<String> {
    let mut lines = Vec::new();
    let repo = f.repo();
    let to = ports
        .connections
        .get_connection(&f.to_connection_id)
        .await
        .ok()
        .flatten();
    if let Some(to) = to.as_ref().filter(|c| c.kind == ForgeKind::Forgejo) {
        let old = [
            connection_webhook_url(ports.public_url, &f.from_connection_id),
            shared_webhook_url(ports.public_url),
        ];
        let removed = match adapter(ports, to).await {
            Ok(forge) => forge
                .remove_webhooks(&repo, &old)
                .await
                .map_err(|e| logged_call(&e, "remove the webhook")),
            Err(r) => Err(r.message),
        };
        if let Err(e) = removed {
            lines.push(format!(
                "The webhook of `{}` is still on {} ({e}). Its endpoint refuses the \
                 repository's events; remove it in the repository's settings on the forge",
                f.from_connection_id,
                label(&repo)
            ));
        }
    }
    lines
}

/// Whether each connection of the move is declared in configuration, for
/// the move's record.
pub async fn config_detail(
    connections: &dyn ForgeConnectionStore,
    f: &ConnectionMove,
) -> serde_json::Value {
    let (from, to) = declared(connections, &f.from_connection_id, &f.to_connection_id).await;
    serde_json::json!({
        "from_managed_by_config": from,
        "to_managed_by_config": to,
    })
}

/// Whether configuration declares connections `from` and `to`.
async fn declared(connections: &dyn ForgeConnectionStore, from: &str, to: &str) -> (bool, bool) {
    let owned = connections
        .config_owned_connection_ids()
        .await
        .unwrap_or_default();
    let declared = |id: &str| owned.iter().any(|o| o == id);
    (declared(from), declared(to))
}

/// What the notes of a move are about.
struct Moving {
    from: String,
    to: String,
    /// The repository as the notes name it: `acme/app`, or `each moved
    /// repository` for several.
    repo: String,
}

impl Moving {
    fn one(f: &ConnectionMove) -> Self {
        Self {
            from: f.from_connection_id.clone(),
            to: f.to_connection_id.clone(),
            repo: label(&f.repo()),
        }
    }
}

/// What a person should know after the Repair of `f` was applied, beside
/// what [`settle`] says.
pub async fn left_after(ports: MovePorts<'_>, f: &ConnectionMove) -> Vec<String> {
    notes(ports, Moving::one(f), true).await
}

/// What a person should know of moving several Projects from connection
/// `from` to `to`, said once for all of them. `applied`: written for after
/// the Repairs.
pub async fn notes_for_several(
    ports: MovePorts<'_>,
    from: &str,
    to: &str,
    applied: bool,
) -> Vec<String> {
    let moving = Moving {
        from: from.to_string(),
        to: to.to_string(),
        repo: "each moved repository".to_string(),
    };
    notes(ports, moving, applied).await
}

/// What a person should know of a move beside what it changes: what stays
/// on the old connection, and what configuration says of either connection.
/// `applied`: written for after the Repair.
async fn notes(ports: MovePorts<'_>, moving: Moving, applied: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let Moving { from, to, repo } = moving;
    let old = ports.connections.get_connection(&from).await.ok().flatten();
    if old.as_ref().is_some_and(|c| c.kind == ForgeKind::GitHub) {
        lines.push(format!(
            "The installation of `{from}` keeps its access to {repo} on GitHub: remove the \
             repository from it there if it should not have it. A branch protection rule that \
             requires a status from that App's checks waits until it names the new App"
        ));
    }
    lines.push(
        "An event the forge sends within seconds of the move may be taken twice or not at all; \
         a push or a Rerun starts a missed one. A delivery taken through the old connection \
         that a redelivery was to finish is not taken again"
            .to_string(),
    );
    let (from_declared, to_declared) = declared(ports.connections, &from, &to).await;
    if from_declared {
        lines.push(format!(
            "`{from}` is declared in configuration: remove {repo} from its `repos:`. Until then \
             the server's start warns that it is bound elsewhere"
        ));
    }
    if to_declared {
        lines.push(format!(
            "`{to}` is declared in configuration: add {repo} to its `repos:`. Until then only \
             the configuration can disable the Project"
        ));
    }
    if applied {
        let left = ports.connections.repo_count_of(&from).await.unwrap_or(1);
        if left == 0 {
            lines.push(format!(
                "`{from}` serves no Project now; delete it in Settings > Connections if it is \
                 not needed"
            ));
        }
    }
    lines
}

/// Prove that a binding an operator moved without reading the forge is
/// reached by its connection, and clear its mark when it is. GitHub: a
/// token minted for the repository's id. Forgejo: through the connection
/// the forge answers the recorded id (a repository created again under the
/// name is no proof), owned by the connection's account (none known: no
/// proof); then the connection's webhook is put on the repository, replacing the
/// old connection's. `Ok(false)`: the forge refused; the mark stays.
pub async fn prove_moved_reach(ports: MovePorts<'_>, u: &UnprovenReach) -> Result<bool, String> {
    let Some(conn) = ports
        .connections
        .get_connection(&u.connection_id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(false);
    };
    let forge = adapter(ports, &conn).await.map_err(|r| r.message)?;
    let reached = match conn.kind {
        ForgeKind::Forgejo => {
            let answer = match forge.repository_identity(&u.repo).await {
                Ok(a) => a,
                Err(ForgeError::NotFound(_)) => return Ok(false),
                Err(e) => return Err(e.to_string()),
            };
            let owner_holds = match (conn.account_id, answer.owner_id) {
                (Some(account), Some(owner)) => account == owner,
                // As at the check: an owner is proven only against a
                // known account.
                (_, None) | (None, _) => false,
            };
            if answer.id != u.forge_repo_id || !owner_holds {
                return Ok(false);
            }
            let Some(secrets) = ports.secrets else {
                return Err("no secret store for the connection's webhook secret".into());
            };
            let old = vec![
                connection_webhook_url(ports.public_url, &u.moved_from),
                shared_webhook_url(ports.public_url),
            ];
            put_hook(
                ports.connections,
                secrets,
                forge.as_ref(),
                ports.public_url,
                &conn,
                &u.repo,
                old,
            )
            .await?;
            ports
                .connections
                .set_repo_hook(&conn.id, &u.repo, RepoHook::Own)
                .await
                .map_err(|e| e.to_string())?;
            true
        }
        _ => match forge.prove_reach(&u.repo, u.forge_repo_id).await {
            Ok(reached) => reached,
            Err(ForgeError::Unsupported(_)) => false,
            Err(e) => return Err(e.to_string()),
        },
    };
    if !reached {
        return Ok(false);
    }
    ports
        .connections
        .prove_repo_reach(&conn.id, &u.repo, u.forge_repo_id)
        .await
        .map_err(|e| e.to_string())
}
