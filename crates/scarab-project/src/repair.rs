//! Diagnoses and Repairs (CONTEXT §4.5, git-bug 38f1443).
//!
//! A **Diagnosis** is a problem the server found with a Project and will not
//! fix on its own, stored with the facts it saw. A **Repair** is the one fix
//! a Diagnosis kind offers: it applies exactly the facts stored under the
//! Diagnosis's id, and is refused when they no longer hold.
//!
//! A Diagnosis blocks nothing itself. What its problem blocks stays blocked
//! by the check that found it: for a repository created again on the forge,
//! every Run is refused by the comparison of forge ids, whether or not a
//! Diagnosis row exists. The row is the record of what was seen and the
//! handle an admin or operator repairs it by.
//!
//! A kind is a [`DiagnosisFacts`] variant. The store keeps one open Diagnosis
//! per kind and subject (for a repository, its `owner/name`): seeing the same condition again (the same
//! [`fingerprint`](DiagnosisFacts::fingerprint)) refreshes it, another
//! condition for the subject replaces it.
//!
//! Two kinds: a repository created again under a Project's name (found by
//! the server), and a move of a Project to another connection of its Org
//! (found when an org admin asks for it: the forge answered, through that
//! connection, the repository id the Project records and the account both
//! connections serve).

use std::fmt;
use std::str::FromStr;

use async_trait::async_trait;
use scarab_forge::RepoRef;
use serde::{Deserialize, Serialize};

/// What a Diagnosis saw, per kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagnosisFacts {
    /// A repository deleted on the forge and created again under a
    /// Project's name: the forge answers another id for the name than the
    /// one the Project records.
    RepositoryRecreated(RepositoryRecreated),
    /// A Project that can move to another connection of its Org on the same
    /// forge and account: an org admin asked, and the forge answered through
    /// that connection the id the Project records, owned by that account.
    ConnectionMove(ConnectionMove),
}

/// The facts of a Project's move to another connection (git-bug ea2fa30).
/// Every field is what the database and the forge said when an org admin
/// asked; the Repair applies them only while they all still hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionMove {
    /// The repository's owner and name, as the binding stores them.
    pub owner: String,
    pub name: String,
    /// The connection the Project is bound through.
    pub from_connection_id: String,
    /// The connection it moves to.
    pub to_connection_id: String,
    /// The forge id the Project records, and the one the forge answered
    /// for the name through the target connection.
    pub forge_repo_id: u64,
    /// The account both connections serve, and the owner of the repository
    /// as the forge answered through the target connection.
    pub account_id: u64,
    /// That account's login, as the forge answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_login: Option<String>,
    /// GitHub: the target connection's installation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_installation_id: Option<u64>,
    /// GitHub: the registered App the target connection mints with; `None`
    /// for the server's App (and for Forgejo).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_github_app_id: Option<u64>,
}

impl ConnectionMove {
    pub fn repo(&self) -> RepoRef {
        RepoRef {
            owner: self.owner.clone(),
            name: self.name.clone(),
        }
    }
}

/// The facts of a repository created again under a Project's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryRecreated {
    /// The connection the Project is bound through.
    pub connection_id: String,
    /// The repository's owner and name, as the binding stores them.
    pub owner: String,
    pub name: String,
    /// The forge id the Project records.
    pub recorded_id: u64,
    /// The forge id the name answers now.
    pub new_id: u64,
    /// The id of the account that owns the new repository, when the forge
    /// reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_owner_id: Option<u64>,
    /// That account's login, when the forge reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_owner_login: Option<String>,
    /// When the new repository was created (RFC 3339), when the forge
    /// reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_created_at: Option<String>,
}

impl RepositoryRecreated {
    pub fn repo(&self) -> RepoRef {
        RepoRef {
            owner: self.owner.clone(),
            name: self.name.clone(),
        }
    }
}

impl DiagnosisFacts {
    /// The kind, as stored and as the API names it (the serde tag).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RepositoryRecreated(_) => "repository_recreated",
            Self::ConnectionMove(_) => "connection_move",
        }
    }

    /// The repository the Diagnosis is about: its subject.
    pub fn repo(&self) -> RepoRef {
        match self {
            Self::RepositoryRecreated(f) => f.repo(),
            Self::ConnectionMove(f) => f.repo(),
        }
    }

    /// The condition seen, without the details that describe it: two
    /// detections with one fingerprint are the same Diagnosis.
    pub fn fingerprint(&self) -> String {
        match self {
            // The new owner is part of the condition: the same new id under
            // another owner is another problem to review.
            Self::RepositoryRecreated(f) => match f.new_owner_id {
                Some(owner) => format!("{}->{}@{owner}", f.recorded_id, f.new_id),
                None => format!("{}->{}", f.recorded_id, f.new_id),
            },
            // The same move to a connection whose App or installation
            // changed is another decision.
            Self::ConnectionMove(f) => format!(
                "{}->{}#{}@{}/{}/{}",
                f.from_connection_id,
                f.to_connection_id,
                f.forge_repo_id,
                f.account_id,
                f.to_github_app_id
                    .map_or_else(|| "server".to_string(), |a| a.to_string()),
                f.to_installation_id
                    .map_or_else(|| "-".to_string(), |i| i.to_string()),
            ),
        }
    }

    /// One plain line for lists, logs and the operator command.
    pub fn summary(&self) -> String {
        match self {
            Self::RepositoryRecreated(f) => format!(
                "{}/{} was deleted and created again on the forge (id {} when it was enabled, \
                 {} now)",
                f.owner, f.name, f.recorded_id, f.new_id
            ),
            Self::ConnectionMove(f) => format!(
                "{}/{} can move from connection {} to connection {} (repository id {}, account \
                 {})",
                f.owner,
                f.name,
                f.from_connection_id,
                f.to_connection_id,
                f.forge_repo_id,
                f.account_login
                    .clone()
                    .unwrap_or_else(|| f.account_id.to_string())
            ),
        }
    }
}

/// Where a Diagnosis stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosisState {
    Open,
    Repaired,
    Cleared,
}

/// A stored or API name that names no state (or reason).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownName(pub String);

impl fmt::Display for DiagnosisState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Open => "open",
            Self::Repaired => "repaired",
            Self::Cleared => "cleared",
        })
    }
}

impl FromStr for DiagnosisState {
    type Err = UnknownName;

    fn from_str(s: &str) -> Result<Self, UnknownName> {
        Ok(match s {
            "open" => Self::Open,
            "repaired" => Self::Repaired,
            "cleared" => Self::Cleared,
            _ => return Err(UnknownName(s.to_string())),
        })
    }
}

/// Why a Diagnosis was closed without a Repair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearedBecause {
    /// The problem is gone: the forge answers the recorded id again, or the
    /// Project records another id now (it was disabled and enabled).
    ConditionGone,
    /// Another condition was seen for the same subject (the repository was
    /// created again once more); the newer Diagnosis replaces it.
    Superseded,
    /// The Project was disabled.
    ProjectDisabled,
    /// The Project moved to another Org or connection.
    ProjectMoved,
    /// The forge has no repository of that name for the connection any more.
    RepositoryGone,
    /// A move an org admin asked for was not applied within a day.
    Expired,
}

impl fmt::Display for ClearedBecause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ConditionGone => "condition_gone",
            Self::Superseded => "superseded",
            Self::ProjectDisabled => "project_disabled",
            Self::ProjectMoved => "project_moved",
            Self::RepositoryGone => "repository_gone",
            Self::Expired => "expired",
        })
    }
}

impl FromStr for ClearedBecause {
    type Err = UnknownName;

    fn from_str(s: &str) -> Result<Self, UnknownName> {
        Ok(match s {
            "condition_gone" => Self::ConditionGone,
            "superseded" => Self::Superseded,
            "project_disabled" => Self::ProjectDisabled,
            "project_moved" => Self::ProjectMoved,
            "repository_gone" => Self::RepositoryGone,
            "expired" => Self::Expired,
            _ => return Err(UnknownName(s.to_string())),
        })
    }
}

/// A stored Diagnosis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnosis {
    /// `dg_` and 32 hex characters: random, so it can go in a URL.
    pub id: String,
    /// The Org whose admins see and repair it: the Project's.
    pub org: String,
    pub facts: DiagnosisFacts,
    pub state: DiagnosisState,
    /// Set when `state` is [`Cleared`](DiagnosisState::Cleared).
    pub cleared_because: Option<ClearedBecause>,
    /// Who repaired it: a Principal id, or `operator:repair`. Set when
    /// `state` is [`Repaired`](DiagnosisState::Repaired).
    pub repaired_by: Option<String>,
    /// The Diagnosis that replaced this one, when it was
    /// [`Superseded`](ClearedBecause::Superseded).
    pub superseded_by: Option<String>,
    pub opened_at: i64,
    pub last_seen_at: i64,
    pub closed_at: Option<i64>,
}

/// What [`DiagnosisStore::note`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Noted {
    /// A new Diagnosis was opened, with this id.
    Opened(String),
    /// The same condition was open already, under this id.
    Seen(String),
    /// The database does not hold the condition's precondition now (the
    /// Project is gone, moved, or records another id): nothing was written.
    NotHeld,
}

/// What a check of the forge saw of a Diagnosis's subject, for
/// [`DiagnosisStore::observe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    /// The forge answered `id` for the repository bound as `repo`.
    RepositoryId { repo: RepoRef, id: u64 },
    /// The forge has no repository of that name for the connection.
    RepositoryGone { repo: RepoRef },
}

/// How a Repair is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairHow {
    /// Who applies it: a Principal id, or `operator:repair`.
    pub by: String,
    /// Whether the forge confirmed the stored facts just now, while a
    /// person acted. For a repository created again, only the API reads it
    /// again; only then, and only when the new repository's owner is the
    /// connection's known account, does the new id count as read by an
    /// admin for the Forgejo account proof. For a move, the API and the
    /// operator command read it (the target connection reaches the
    /// repository); a move applied without it (`--forge-unchecked`) marks
    /// the binding's reach unproven until the repository check proves it.
    pub confirmed_on_forge: bool,
    /// Apply even when the new repository's owner cannot be compared with
    /// the connection's account (either is unknown). The new id is then
    /// marked unproven: no later read makes it proof of the account.
    pub owner_unchecked: bool,
    /// For a move to a Forgejo connection: its webhook was put on the
    /// repository before the Repair, so the binding records it as the
    /// connection's own. Ignored by the other kind.
    pub hook_ready: bool,
}

/// Why a Repair was refused. Nothing of the Project changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairRefused {
    /// No Diagnosis has the id.
    NotFound,
    /// The Diagnosis is repaired or cleared already.
    NotOpen(Box<Diagnosis>),
    /// Its facts no longer hold in the database; it was cleared for this
    /// reason.
    NoLongerHolds(ClearedBecause),
    /// The facts hold, but the Repair would do harm; the text says why and
    /// what to do instead.
    Blocked(String),
}

/// The errors of a [`DiagnosisStore`]: the database failed.
#[derive(Debug, thiserror::Error)]
#[error("diagnosis store: {0}")]
pub struct RepairError(pub String);

/// The store of Diagnoses, and the one writer of a Repair's changes.
#[async_trait]
pub trait DiagnosisStore: Send + Sync {
    /// Open the Diagnosis `facts` describes, or refresh `last_seen_at` of
    /// the open one with the same fingerprint. An open Diagnosis of the same
    /// subject with another fingerprint is cleared
    /// [`Superseded`](ClearedBecause::Superseded). Writes nothing
    /// ([`Noted::NotHeld`]) when the kind's precondition does not hold in the
    /// database now. The Org is the Project's, read in the same transaction.
    async fn note(&self, facts: &DiagnosisFacts, at: i64) -> Result<Noted, RepairError>;

    /// Clear the open Diagnosis `observation` shows the problem of is gone:
    /// only when the forge answered the id the Diagnosis recorded, or no
    /// repository. An answer of any other id clears nothing. Returns the id
    /// cleared.
    async fn observe(
        &self,
        observation: &Observation,
        at: i64,
    ) -> Result<Option<String>, RepairError>;

    /// Clear every open Diagnosis whose precondition no longer holds in the
    /// database (its Project disabled, moved, or recording another id).
    /// Returns the ids cleared, each with the reason.
    async fn sweep(&self, at: i64) -> Result<Vec<(String, ClearedBecause)>, RepairError>;

    /// The open Diagnosis of the repository bound as `repo` (created
    /// again), if any.
    async fn open_for_repository(&self, repo: &RepoRef) -> Result<Option<Diagnosis>, RepairError>;

    async fn get(&self, id: &str) -> Result<Option<Diagnosis>, RepairError>;

    /// Every open Diagnosis, then the latest `closed_limit` closed ones,
    /// each newest first; of `org`, or of every Org when `None`.
    async fn list(
        &self,
        org: Option<&str>,
        closed_limit: u32,
    ) -> Result<Vec<Diagnosis>, RepairError>;

    /// Apply Diagnosis `id`'s stored facts, and append `event` to the
    /// OrgSecurityEventLog with them in its detail, in one transaction: both
    /// land or neither does. Nothing but the id is taken from the caller.
    async fn apply(
        &self,
        id: &str,
        how: &RepairHow,
        event: &scarab_identity::SecurityEvent,
        at: i64,
    ) -> Result<Result<Diagnosis, RepairRefused>, RepairError>;
}
