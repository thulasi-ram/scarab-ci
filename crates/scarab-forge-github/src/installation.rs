//! Installation webhooks to registry sync: which repos a GitHub App
//! installation covers, and applying a change in that reach to bound repos.

use scarab_forge::{RepoRef, WebhookDelivery};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Installation webhooks → registry sync (pure)
// ---------------------------------------------------------------------------

/// What a GitHub `installation` / `installation_repositories` webhook says
/// changed: the repos the installation now covers (`added`) and the ones it
/// no longer covers (`removed`). Installing the App registers its connection;
/// a covered repo becomes a Project only when an admin enables it, so the
/// webhook route binds none of `added`. It applies the change in reach to
/// the repos already bound, via [`apply_installation_reach`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationSync {
    /// The GitHub App installation the delivery belongs to.
    pub installation_id: u64,
    /// The account (user/org login) the App was installed on: the Scarab Org
    /// its connection serves.
    pub account: String,
    /// The account's immutable GitHub id (`installation.account.id`): a
    /// login can be renamed and taken by another account, this id cannot
    /// (git-bug 19b0a45). `None` when the delivery does not carry it.
    pub account_id: Option<u64>,
    pub added: Vec<RepoRef>,
    pub removed: Vec<RepoRef>,
    /// The installation reaches nothing any more: the App was uninstalled
    /// (`deleted`) or suspended. Every repo bound through it is unreachable,
    /// whether or not the delivery lists it.
    pub covers_nothing: bool,
}

/// Parse an installation-lifecycle delivery into its registry effect. `None`
/// for deliveries that are not installation events. Pure — unit-testable
/// without a network.
pub fn installation_sync(delivery: &WebhookDelivery) -> Option<InstallationSync> {
    let p = &*scarab_forge::without_nul(&delivery.payload);
    let installation_id = p.pointer("/installation/id").and_then(Value::as_u64)?;
    let account = p
        .pointer("/installation/account/login")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let account_id = p
        .pointer("/installation/account/id")
        .and_then(Value::as_u64);
    let repos_at = |ptr: &str| -> Vec<RepoRef> {
        p.pointer(ptr)
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|r| {
                        // Installation payloads carry `full_name` ("owner/name").
                        let full = r.get("full_name").and_then(Value::as_str)?;
                        let (owner, name) = full.split_once('/')?;
                        Some(RepoRef {
                            owner: owner.to_string(),
                            name: name.to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    match delivery.event.as_str() {
        "installation" => {
            let action = p.get("action").and_then(Value::as_str).unwrap_or_default();
            let repos = repos_at("/repositories");
            match action {
                "created" | "unsuspend" => Some(InstallationSync {
                    installation_id,
                    account,
                    account_id,
                    added: repos,
                    removed: vec![],
                    covers_nothing: false,
                }),
                "deleted" | "suspend" => Some(InstallationSync {
                    installation_id,
                    account,
                    account_id,
                    added: vec![],
                    removed: repos,
                    covers_nothing: true,
                }),
                _ => None,
            }
        }
        "installation_repositories" => Some(InstallationSync {
            installation_id,
            account,
            account_id,
            added: repos_at("/repositories_added"),
            removed: repos_at("/repositories_removed"),
            covers_nothing: false,
        }),
        _ => None,
    }
}

/// What [`apply_installation_reach`] changed: how many bound repos it marked
/// unreachable, and how many marks it cleared.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReachChange {
    pub marked: usize,
    pub cleared: usize,
}

/// Apply a parsed [`InstallationSync`] to the repos bound through
/// `connection_id`. Nothing is bound or unbound: a repo the installation no
/// longer covers (or every bound repo, when the App was uninstalled or
/// suspended) is marked unreachable since `now`, and keeps its Project; a
/// bound repo the installation covers again has its mark cleared. Only an
/// admin's unbind removes a Project. Idempotent: a replayed delivery
/// re-applies harmlessly, and a repeated mark keeps its first time.
///
/// Additions that are not bound are not applied: such a repo is available
/// to enable, and becomes a Project only through an explicit bind.
pub async fn apply_installation_reach(
    store: &dyn scarab_forge::ForgeConnectionStore,
    connection_id: &str,
    sync: &InstallationSync,
    now: i64,
) -> Result<ReachChange, scarab_forge::RegistryError> {
    let bound: std::collections::BTreeSet<RepoRef> =
        store.repos_of(connection_id).await?.into_iter().collect();
    let mut change = ReachChange::default();
    let gone: Vec<&RepoRef> = if sync.covers_nothing {
        bound.iter().collect()
    } else {
        sync.removed.iter().filter(|r| bound.contains(*r)).collect()
    };
    for repo in gone {
        store
            .mark_repo_unreachable(connection_id, repo, now)
            .await?;
        change.marked += 1;
    }
    for repo in sync.added.iter().filter(|r| bound.contains(*r)) {
        store.clear_repo_unreachable(connection_id, repo).await?;
        change.cleared += 1;
    }
    Ok(change)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn delivery(event: &str, payload: Value) -> WebhookDelivery {
        WebhookDelivery {
            id: "d1".into(),
            event: event.into(),
            signature: None,
            payload,
        }
    }

    /// Kills: an account or a repository stored with a NUL from the payload.
    #[test]
    fn a_nul_in_an_installation_is_dropped() {
        let created = |account: &str, repo: &str| {
            installation_sync(&delivery(
                "installation",
                json!({
                    "action": "created",
                    "installation": { "id": 77, "account": { "login": account, "id": 4321 } },
                    "repositories": [{ "full_name": repo }]
                }),
            ))
            .unwrap()
        };
        assert_eq!(created("ac\0me", "acme/w\0eb"), created("acme", "acme/web"));
    }

    #[test]
    fn installation_webhooks_parse_to_registry_sync() {
        // App installed with two repos.
        let created = delivery(
            "installation",
            json!({
                "action": "created",
                "installation": { "id": 77, "account": { "login": "acme", "id": 4321 } },
                "repositories": [
                    { "full_name": "acme/web" },
                    { "full_name": "acme/api" },
                ]
            }),
        );
        assert_eq!(
            installation_sync(&created).unwrap(),
            InstallationSync {
                installation_id: 77,
                account: "acme".into(),
                account_id: Some(4321),
                added: vec![
                    RepoRef {
                        owner: "acme".into(),
                        name: "web".into()
                    },
                    RepoRef {
                        owner: "acme".into(),
                        name: "api".into()
                    },
                ],
                removed: vec![],
                covers_nothing: false,
            }
        );

        // Repos added/removed after installation.
        let delta = delivery(
            "installation_repositories",
            json!({
                "action": "added",
                "installation": { "id": 77 },
                "repositories_added": [{ "full_name": "acme/new" }],
                "repositories_removed": [{ "full_name": "acme/api" }]
            }),
        );
        let sync = installation_sync(&delta).unwrap();
        assert_eq!(
            sync.added,
            vec![RepoRef {
                owner: "acme".into(),
                name: "new".into()
            }]
        );
        assert_eq!(
            sync.removed,
            vec![RepoRef {
                owner: "acme".into(),
                name: "api".into()
            }]
        );

        // Uninstalling (or suspending) covers nothing any more.
        let deleted = delivery(
            "installation",
            json!({
                "action": "deleted",
                "installation": { "id": 77 },
                "repositories": [{ "full_name": "acme/web" }]
            }),
        );
        let sync = installation_sync(&deleted).unwrap();
        assert!(sync.added.is_empty());
        assert_eq!(sync.removed.len(), 1);
        assert!(sync.covers_nothing);
        let suspended = delivery(
            "installation",
            json!({ "action": "suspend", "installation": { "id": 77 } }),
        );
        assert!(installation_sync(&suspended).unwrap().covers_nothing);

        // Non-installation deliveries are not registry events.
        assert!(installation_sync(&delivery("push", json!({}))).is_none());
    }
}
