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
//! per `(kind, subject)`: seeing the same condition again (the same
//! [`fingerprint`](DiagnosisFacts::fingerprint)) refreshes it, another
//! condition for the subject replaces it.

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

/// What a Diagnosis is about, as stored: one open Diagnosis per key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosisKey {
    /// The kind's name, as stored and as the API names it.
    pub kind: &'static str,
    /// What the kind is about (for a repository, its `owner/name`).
    pub subject: String,
}

impl DiagnosisKey {
    /// The key of a Diagnosis of a repository created again, bound as `repo`.
    pub fn repository_recreated(repo: &RepoRef) -> Self {
        Self {
            kind: "repository_recreated",
            subject: format!("{}/{}", repo.owner, repo.name),
        }
    }
}

impl DiagnosisFacts {
    /// What the Diagnosis is about.
    pub fn key(&self) -> DiagnosisKey {
        match self {
            Self::RepositoryRecreated(f) => DiagnosisKey::repository_recreated(&f.repo()),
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

impl DiagnosisState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Repaired => "repaired",
            Self::Cleared => "cleared",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "open" => Self::Open,
            "repaired" => Self::Repaired,
            "cleared" => Self::Cleared,
            _ => return None,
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
}

impl ClearedBecause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ConditionGone => "condition_gone",
            Self::Superseded => "superseded",
            Self::ProjectDisabled => "project_disabled",
            Self::ProjectMoved => "project_moved",
            Self::RepositoryGone => "repository_gone",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "condition_gone" => Self::ConditionGone,
            "superseded" => Self::Superseded,
            "project_disabled" => Self::ProjectDisabled,
            "project_moved" => Self::ProjectMoved,
            "repository_gone" => Self::RepositoryGone,
            _ => return None,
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

impl Observation {
    /// The key of the Diagnosis the observation is about.
    pub fn key(&self) -> DiagnosisKey {
        match self {
            Self::RepositoryId { repo, .. } | Self::RepositoryGone { repo } => {
                DiagnosisKey::repository_recreated(repo)
            }
        }
    }
}

/// How a Repair is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairHow {
    /// Who applies it: a Principal id, or `operator:repair`.
    pub by: String,
    /// Whether the forge confirmed the stored facts just now, while a
    /// person acted (the API reads the forge again; the operator command
    /// cannot). Only then, and only when the new repository's owner is the
    /// connection's known account, does the new id count as read by an
    /// admin for the Forgejo account proof.
    pub confirmed_on_forge: bool,
    /// Apply even when the new repository's owner cannot be compared with
    /// the connection's account (either is unknown). The new id is then
    /// marked unproven: no later read makes it proof of the account.
    pub owner_unchecked: bool,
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
