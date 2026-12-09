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

use std::sync::Arc;

use scarab_forge::{
    github_app_of, ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind,
    ForgePort, GithubAppStore, RepoHook, RepoRef, ResolvedRepo, UnprovenReach,
};
use scarab_project::repair::ConnectionMove;
use scarab_secrets::SecretProvider;

use super::connections_config::{connection_adapter, is_config_owned};
use super::hooks::{connection_webhook_url, put_hook, shared_webhook_url};

/// What a move reads and writes on the forge, and what it reads of the
/// registry.
#[derive(Clone, Copy)]
pub struct MovePorts<'a> {
    pub connections: &'a dyn ForgeConnectionStore,
    /// The GitHub Apps Orgs registered; `None` where none are kept.
    pub github_apps: Option<&'a dyn GithubAppStore>,
    /// The repo-routed forge, used when no per-connection factory is wired.
    pub forge: Option<&'a Arc<dyn ForgePort>>,
    pub adapters: Option<&'a dyn ForgeAdapters>,
    /// Where a Forgejo connection's webhook secret is; `None`: no hook can
    /// be put, and a move to a Forgejo connection is refused.
    pub secrets: Option<&'a dyn SecretProvider>,
    pub public_url: &'a str,
}

/// Why a move is refused; nothing was stored or changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveRefusal {
    /// `not_found`, `connection_mismatch`, `app_webhook_unconfirmed`,
    /// `ids_differ`, `owner_differs`, `not_reached`, `forge_unread` or
    /// `hook_failed`.
    pub code: &'static str,
    pub message: String,
}

fn refuse<T>(code: &'static str, message: String) -> Result<T, MoveRefusal> {
    Err(MoveRefusal { code, message })
}

fn label(repo: &RepoRef) -> String {
    format!("{}/{}", repo.owner, repo.name)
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
    let store = |e: scarab_forge::RegistryError| MoveRefusal {
        code: "forge_unread",
        message: format!("the registry could not be read: {e}"),
    };
    let binding = ports
        .connections
        .resolve(repo)
        .await
        .map_err(store)?
        .filter(|b| b.org == org);
    let Some(binding) = binding else {
        return refuse("not_found", format!("{org} has no Project {}", label(repo)));
    };
    let to = ports
        .connections
        .get_connection(to_connection_id)
        .await
        .map_err(store)?
        .filter(|c| c.org.as_deref() == Some(org));
    let Some(to) = to else {
        return refuse(
            "not_found",
            format!("{org} has no connection `{to_connection_id}`"),
        );
    };
    Ok((binding, to))
}

/// Whether `from` and `to` both serve `org` on one forge and one known
/// account; that account's id.
fn same_account(
    org: &str,
    from: &ForgeConnection,
    to: &ForgeConnection,
) -> Result<u64, MoveRefusal> {
    let mismatch = |why: String| refuse("connection_mismatch", why);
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
            code: "forge_unread",
            message: format!("the registered GitHub Apps could not be read: {e}"),
        })?,
        None => None,
    };
    match registered {
        Some(a) if a.org != org => refuse(
            "connection_mismatch",
            format!(
                "GitHub App {app} of `{}` is registered for another Org",
                to.id
            ),
        ),
        Some(a) if !a.hook_confirmed => refuse(
            "app_webhook_unconfirmed",
            format!(
                "GitHub has not confirmed the webhook of App {app} ({}): its deliveries would \
                 not verify. Rotate its webhook secret in Settings > GitHub Apps first",
                a.name
            ),
        ),
        Some(_) => Ok(()),
        None => refuse(
            "connection_mismatch",
            format!("GitHub App {app} of `{}` is not registered", to.id),
        ),
    }
}

async fn adapter(
    ports: MovePorts<'_>,
    conn: &ForgeConnection,
) -> Result<Arc<dyn ForgePort>, MoveRefusal> {
    connection_adapter(ports.forge, ports.adapters, conn)
        .await
        .map_err(|e| MoveRefusal {
            code: "forge_unread",
            message: match e {
                crate::base::error::ApiError::BadRequest(why) => {
                    format!("no forge adapter for connection `{}`: {why}", conn.id)
                }
                _ => format!("no forge adapter is wired for connection `{}`", conn.id),
            },
        })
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
                "not_reached",
                format!(
                    "through `{}` the forge has no repository {}",
                    to.id,
                    label(repo)
                ),
            )
        }
        Err(e) => {
            return refuse(
                "forge_unread",
                format!("the forge could not be read through `{}`: {e}", to.id),
            )
        }
    };
    if answer.id != recorded {
        return refuse(
            "ids_differ",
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
            "owner_differs",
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
                    "not_reached",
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
                    "not_reached",
                    format!("`{}` cannot prove it reaches {}: {why}", to.id, label(repo)),
                )
            }
            Err(e) => {
                return refuse(
                    "forge_unread",
                    format!("GitHub did not answer through `{}`: {e}", to.id),
                )
            }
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
            "connection_mismatch",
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
    let notes = notes(ports, &facts, false).await;
    Ok(Checked { facts, notes })
}

/// Read `f` on the forge again: the connections still match, and through
/// the target the forge answers the same id and owner and the reach proof
/// holds. Changes nothing. The target connection.
async fn verify(
    ports: MovePorts<'_>,
    org: &str,
    f: &ConnectionMove,
) -> Result<ForgeConnection, MoveRefusal> {
    let read = |id: &str| {
        let id = id.to_string();
        async move {
            ports
                .connections
                .get_connection(&id)
                .await
                .map_err(|e| MoveRefusal {
                    code: "forge_unread",
                    message: format!("the registry could not be read: {e}"),
                })
        }
    };
    let (Some(from), Some(to)) = (
        read(&f.from_connection_id).await?,
        read(&f.to_connection_id).await?,
    ) else {
        return refuse(
            "diagnosis_stale",
            "a connection of the move is gone; nothing was changed".to_string(),
        );
    };
    if to.org.as_deref() != Some(org) {
        return refuse(
            "diagnosis_stale",
            format!("`{}` no longer serves {org}; nothing was changed", to.id),
        );
    }
    let account = same_account(org, &from, &to).map_err(|r| MoveRefusal {
        code: "diagnosis_stale",
        message: format!("{}; nothing was changed", r.message),
    })?;
    if account != f.account_id {
        return refuse(
            "diagnosis_stale",
            "the connections serve another account than when the move was checked; check it \
             again"
                .to_string(),
        );
    }
    target_app(ports, org, &to).await?;
    let repo = f.repo();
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
    (blocked, notes(ports, f, false).await)
}

/// [`verify`] `f`, for its Repair by an org admin or an operator. For a
/// Forgejo target the connection's webhook is then put on the repository,
/// beside the old one, and `true` says so: the binding records it in the
/// Repair's transaction, and [`finish`] removes the old one once the Repair
/// is applied ([`withdraw`] removes the new one when it was refused).
pub async fn confirm(
    ports: MovePorts<'_>,
    org: &str,
    f: &ConnectionMove,
) -> Result<bool, MoveRefusal> {
    let to = verify(ports, org, f).await?;
    let repo = f.repo();
    if to.kind != ForgeKind::Forgejo {
        return Ok(false);
    }
    let Some(secrets) = ports.secrets else {
        return refuse(
            "hook_failed",
            "the server has no secret store for the connection's webhook secret".to_string(),
        );
    };
    let forge = adapter(ports, &to).await?;
    put_hook(
        secrets,
        forge.as_ref(),
        ports.public_url,
        &to.id,
        &repo,
        Vec::new(),
    )
    .await
    .map_err(|e| MoveRefusal {
        code: "hook_failed",
        message: format!(
            "the webhook of `{}` could not be put on {}: {e}. Nothing was changed",
            to.id,
            label(&repo)
        ),
    })?;
    Ok(true)
}

/// After the Repair of `f`, whose [`confirm`] answered `hook_put`: when it
/// was `applied`, remove the old connection's webhook and say what is left
/// for a person ([`finish`]); when it was refused, remove the new webhook
/// [`confirm`] put, whose endpoint refuses the repository ([`withdraw`]).
pub async fn settle(
    ports: MovePorts<'_>,
    f: &ConnectionMove,
    hook_put: bool,
    applied: bool,
) -> Vec<String> {
    match (applied, hook_put) {
        (true, _) => finish(ports, f).await,
        (false, true) => {
            withdraw(ports, f).await;
            Vec::new()
        }
        (false, false) => Vec::new(),
    }
}

/// Remove the target's webhook [`confirm`] put on the repository, when the
/// Repair was refused after it: the binding did not move, so the hook posts
/// to an endpoint that refuses the repository. Best effort.
async fn withdraw(ports: MovePorts<'_>, f: &ConnectionMove) {
    let Ok(Some(to)) = ports.connections.get_connection(&f.to_connection_id).await else {
        return;
    };
    let Ok(forge) = adapter(ports, &to).await else {
        return;
    };
    let url = connection_webhook_url(ports.public_url, &to.id);
    if let Err(e) = forge.remove_webhooks(&f.repo(), &[url]).await {
        tracing::warn!(repo = %label(&f.repo()), error = %e, "the webhook put for a refused move was not removed; its endpoint refuses the repository");
    }
}

/// What is left after the Repair of `f` was applied, one line each for a
/// person. For a Forgejo target, the old connection's webhook is removed
/// now (its endpoint refuses the repository already).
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
                .map_err(|e| e.to_string()),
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
    lines.extend(notes(ports, f, true).await);
    lines
}

/// What a person should know of the move of `f` beside what it changes:
/// what stays on the old connection, and what configuration says of either
/// connection. `applied`: written for after the Repair.
async fn notes(ports: MovePorts<'_>, f: &ConnectionMove, applied: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let repo = label(&f.repo());
    let from = ports
        .connections
        .get_connection(&f.from_connection_id)
        .await
        .ok()
        .flatten();
    if from.as_ref().is_some_and(|c| c.kind == ForgeKind::GitHub) {
        lines.push(format!(
            "The installation of `{}` keeps its access to {repo} on GitHub: remove the \
             repository from it there if it should not have it. A branch protection rule that \
             requires a status from that App's checks waits until it names the new App",
            f.from_connection_id
        ));
    }
    lines.push(
        "An event the forge sends within seconds of the move may be taken twice or not at all; \
         a push or a Rerun starts a missed one. A delivery taken through the old connection \
         that a redelivery was to finish is not taken again"
            .to_string(),
    );
    for (id, side) in [(&f.from_connection_id, "from"), (&f.to_connection_id, "to")] {
        if is_config_owned(ports.connections, id)
            .await
            .unwrap_or(false)
        {
            lines.push(match side {
                "from" => format!(
                    "`{id}` is declared in configuration: remove {repo} from its `repos:`. Until \
                     then the server's start warns that it is bound elsewhere"
                ),
                _ => format!(
                    "`{id}` is declared in configuration: add {repo} to its `repos:`. Until then \
                     only the configuration can disable the Project"
                ),
            });
        }
    }
    if applied {
        let left = ports
            .connections
            .repo_count_of(&f.from_connection_id)
            .await
            .unwrap_or(1);
        if left == 0 {
            lines.push(format!(
                "`{}` serves no Project now; delete it in Settings > Connections if it is not \
                 needed",
                f.from_connection_id
            ));
        }
    }
    lines
}

/// Prove that a binding an operator moved without reading the forge is
/// reached by its connection, and clear its mark when it is: a token GitHub
/// mints for the repository's id, or the connection's webhook put on a
/// Forgejo repository (replacing the old connection's). `Ok(false)`: the
/// forge refused; the mark stays.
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
            let Some(secrets) = ports.secrets else {
                return Err("no secret store for the connection's webhook secret".into());
            };
            let old = vec![
                connection_webhook_url(ports.public_url, &u.moved_from),
                shared_webhook_url(ports.public_url),
            ];
            put_hook(
                secrets,
                forge.as_ref(),
                ports.public_url,
                &conn.id,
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
