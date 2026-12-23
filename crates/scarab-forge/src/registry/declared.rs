//! The forge connections a deployment's configuration declares (ADR-0060
//! part D): what the registry has of them, what makes a block refused, and
//! the store that writes a whole block or none of it.

use std::collections::BTreeSet;

use async_trait::async_trait;

use crate::forge_kind::ForgeKind;
use crate::refs::RepoRef;
use crate::registry::{ForgeConnection, ForgeConnectionStore, RegistryError};

/// One connection of the block. Every repository is owned by `org`, which
/// is not a reserved name: the reader of the block checks both.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredConnection {
    pub id: String,
    pub kind: ForgeKind,
    pub base_url: String,
    pub credential_ref: String,
    pub org: String,
    pub installation_id: Option<u64>,
    pub repos: Vec<RepoRef>,
}

impl DeclaredConnection {
    /// The registry's row of it. The store keeps an account it knows, which
    /// configuration does not.
    pub fn row(&self) -> ForgeConnection {
        ForgeConnection {
            id: self.id.clone(),
            kind: self.kind,
            base_url: self.base_url.clone(),
            credential_ref: self.credential_ref.clone(),
            org: Some(self.org.clone()),
            installation_id: self.installation_id,
            account_id: None,
            account_login: None,
        }
    }
}

/// What the registry has of a connection the block declares, or that an
/// earlier one declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredConnection {
    pub connection: ForgeConnection,
    pub owned_by_config: bool,
    /// The repositories bound through it, each with the Org it is bound in.
    pub bound: Vec<(RepoRef, String)>,
}

/// Why a block is refused, whole.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DeclaredRefusal {
    #[error(
        "forge connection `{id}` was not made by `connections:` but in the UI, the API or by the \
         GitHub App, and a connection has one owner; take it out of `connections:`, or delete it \
         in Settings first"
    )]
    OwnershipCollision { id: String },

    /// Its Projects belong to the Org it serves (git-bug 19b0a45), so
    /// configuration does not move it.
    #[error(
        "forge connection `{id}` serves org `{from}`, and `connections:` now says `org: {to}`; to \
         move it, remove `{id}` from the config, unbind its repositories, and add it again with \
         the new org"
    )]
    OrgChanged {
        id: String,
        from: String,
        to: String,
    },

    #[error(
        "forge connection `{id}` holds `{repo}`, which is not a repository of `{org}`, the org \
         `connections:` gives it; unbind `{repo}` from it first, or remove `{id}` from the config"
    )]
    ForeignBinding {
        id: String,
        org: String,
        repo: String,
    },
}

/// What applying a block does to the connections, compared with the
/// registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredPlan {
    /// Every reason to refuse. When there is one, nothing is written.
    pub refused: Vec<DeclaredRefusal>,
    /// Ids the registry does not have yet.
    pub created: Vec<String>,
    /// Ids whose `base_url` changes: another host, on which nothing of the
    /// old one's webhooks, webhook secret and repository ids is true.
    pub rehosted: Vec<String>,
    /// Ids configuration owned and no longer declares. They stay, and the
    /// database owns them again.
    pub released: Vec<String>,
}

impl DeclaredPlan {
    pub fn new(declared: &[DeclaredConnection], registered: &[RegisteredConnection]) -> Self {
        let mut plan = DeclaredPlan::default();
        for d in declared {
            let Some(r) = registered.iter().find(|r| r.connection.id == d.id) else {
                plan.created.push(d.id.clone());
                continue;
            };
            plan.refused.extend(refusal(d, r));
            if r.connection.base_url.trim_end_matches('/') != d.base_url.trim_end_matches('/') {
                plan.rehosted.push(d.id.clone());
            }
        }
        let ids: BTreeSet<&str> = declared.iter().map(|d| d.id.as_str()).collect();
        plan.released = registered
            .iter()
            .filter(|r| r.owned_by_config && !ids.contains(r.connection.id.as_str()))
            .map(|r| r.connection.id.clone())
            .collect();
        plan
    }
}

fn refusal(d: &DeclaredConnection, r: &RegisteredConnection) -> Option<DeclaredRefusal> {
    if !r.owned_by_config {
        return Some(DeclaredRefusal::OwnershipCollision { id: d.id.clone() });
    }
    match r.connection.org.as_deref() {
        // Compared exactly: `Acme` is another Org than `acme`.
        Some(from) => (from != d.org).then(|| DeclaredRefusal::OrgChanged {
            id: d.id.clone(),
            from: from.to_string(),
            to: d.org.clone(),
        }),
        // Unassigned (an upgrade leaves a connection whose bindings span
        // owners so): assigned only when everything bound is the Org's.
        None => r
            .bound
            .iter()
            .find(|(repo, org)| repo.owner != d.org || *org != d.org)
            .map(|(repo, _)| DeclaredRefusal::ForeignBinding {
                id: d.id.clone(),
                org: d.org.clone(),
                repo: format!("{}/{}", repo.owner, repo.name),
            }),
    }
}

/// What applying a block did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredApplied {
    pub plan: DeclaredPlan,
    /// The repositories bound, new or as before.
    pub bound: Vec<RepoRef>,
    /// Repositories left unbound because their Org has another spelling of
    /// them ([`RegistryError::SpelledOtherwise`]): `(declared, bound)`.
    pub refused_spellings: Vec<(String, String)>,
    /// Repositories another connection of their Org holds, as a move leaves
    /// them ([`RegistryError::BoundElsewhere`]): `(declared, connection)`.
    pub declared_elsewhere: Vec<(String, String)>,
}

impl DeclaredApplied {
    /// Record what binding `repo` answered. Only another error stops the
    /// block: a refused spelling would keep every server from starting on a
    /// block no server is left to repair, and a move is the newer decision.
    pub fn note_bind(
        &mut self,
        repo: &RepoRef,
        answer: Result<(), RegistryError>,
    ) -> Result<(), RegistryError> {
        let declared = || format!("{}/{}", repo.owner, repo.name);
        match answer {
            Ok(()) => self.bound.push(repo.clone()),
            Err(RegistryError::SpelledOtherwise { bound, .. }) => {
                self.refused_spellings.push((declared(), bound))
            }
            Err(RegistryError::BoundElsewhere { connection, .. }) => {
                self.declared_elsewhere.push((declared(), connection))
            }
            Err(e) => return Err(e),
        }
        Ok(())
    }
}

/// Why a block was not applied. Nothing of it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotApplied {
    /// Every reason.
    Refused(Vec<DeclaredRefusal>),
    /// The webhook secret the old host of `id` knows could not be deleted.
    OldSecret { id: String, message: String },
}

/// Where the webhook secrets of connections are kept.
#[async_trait]
pub trait WebhookSecretStore: Send + Sync {
    /// Delete the webhook secret of `connection`; one that is gone already
    /// is not an error.
    async fn delete_webhook_secret(&self, connection: &str) -> Result<(), String>;
}

/// The registry's side of a block.
#[async_trait]
pub trait DeclaredConnectionStore: ForgeConnectionStore {
    /// What [`apply_declared`](Self::apply_declared) would do. Writes
    /// nothing and takes no lock a server waits for.
    async fn plan_declared(
        &self,
        declared: &[DeclaredConnection],
    ) -> Result<DeclaredPlan, RegistryError>;

    /// Make the registry what `declared` says, all in one step, or refuse
    /// and write nothing (git-bug 1231d53): each connection's row and its
    /// bindings, `owned_by_config` on it, and off a connection no longer
    /// declared. A connection moved to another host forgets where its
    /// repositories' webhooks are and the forge's ids of them, which the
    /// new host does not know.
    ///
    /// The old host knows a moved connection's webhook secret, so it is
    /// deleted from `secrets`: under the locks, after the last write that
    /// can fail and before the commit. A block that is refused deletes
    /// none; a second server that starts at the same time waits, finds the
    /// connection moved, and leaves the new secret alone; and a start that
    /// is killed after the delete still finds the old URL and does it again
    /// (pre-release review 0.14.0 C-1).
    async fn apply_declared(
        &self,
        declared: &[DeclaredConnection],
        secrets: &dyn WebhookSecretStore,
    ) -> Result<Result<DeclaredApplied, NotApplied>, RegistryError>;
}
