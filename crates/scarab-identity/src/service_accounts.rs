//! Service accounts (ADR-0110): a Principal of one org, for an agent or a
//! service that acts for no one person.
//!
//! Its roles are its own and live on its record, apart from the role
//! bindings people hold: whatever reads a binding never finds one, so a
//! service account is not a member, an approver or an owner by accident.

use async_trait::async_trait;

use crate::{Role, Scope, SecurityEvent};

/// The provider part of every service account's handle. No login provider may
/// have this id, or it could mint a person who reads as a service account.
pub const SERVICE_ACCOUNT_HANDLE_PROVIDER: &str = "service";

/// The prefix of a `service` PrincipalToken's value.
pub const SERVICE_ACCOUNT_TOKEN_PREFIX: &str = "scarab_sat_";

/// The highest role a service account acts with. A role stored above it, by a
/// later version, counts as this one.
pub const MAX_SERVICE_ACCOUNT_ROLE: Role = Role::Viewer;

/// The ApiOperations a service account's token may name: reads only.
/// `run.files.read` is left out, because the files people give a Run stay
/// with people and their own apps.
pub const SERVICE_ACCOUNT_OPERATIONS: [&str; 6] = [
    "account.read",
    "repo.read",
    "run.artifacts.read",
    "run.read",
    "step.logs.read",
    "step.workspace.read",
];

/// The most characters a service account's name may have.
pub const MAX_SERVICE_ACCOUNT_NAME_CHARS: usize = 64;

/// What a Principal is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    #[default]
    Person,
    ServiceAccount,
}

impl PrincipalKind {
    /// The stored and wire name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::ServiceAccount => "service_account",
        }
    }

    /// The kind a stored name reads as. A name this binary does not know is
    /// not a person: such a Principal cannot be named where people are.
    pub fn parse(name: &str) -> Self {
        match name {
            "person" => Self::Person,
            _ => Self::ServiceAccount,
        }
    }
}

/// The handle of `org`'s service account `name`: `service:acme/claude-payments`.
pub fn service_account_handle(org: &str, name: &str) -> String {
    format!("{SERVICE_ACCOUNT_HANDLE_PROVIDER}:{org}/{name}")
}

/// A typed service account name, or why it cannot be one.
pub fn service_account_name(typed: &str) -> Result<String, String> {
    let name = typed.trim();
    let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if name.is_empty() || name.len() > MAX_SERVICE_ACCOUNT_NAME_CHARS {
        return Err(format!(
            "a service account's name has 1 to {MAX_SERVICE_ACCOUNT_NAME_CHARS} characters"
        ));
    }
    if !name.chars().all(allowed) || name.starts_with('-') || name.ends_with('-') {
        return Err(format!(
            "`{name}` cannot name a service account: use lowercase letters, digits and `-`, \
             and begin and end with a letter or a digit"
        ));
    }
    Ok(name.to_string())
}

/// A role a service account holds, on its org or on one repository of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAccountRole {
    /// The repository; `None` for the whole org.
    pub project: Option<String>,
    pub role: Role,
    /// The id of the admin who gave it.
    pub given_by: String,
    /// Unix ms.
    pub given_at: i64,
}

/// A service account of an org.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceAccount {
    /// Its Principal's id.
    pub id: String,
    pub org: String,
    pub name: String,
    /// Whom to ask about it: a person's id or a member group's. It gives the
    /// contact nothing, and the service account nothing of theirs.
    pub contact: String,
    pub created_by: String,
    pub created_at: i64,
    /// Since when its tokens are refused, until it is enabled again.
    pub disabled_at: Option<i64>,
    /// Set for good: the record stays so that history shows its name.
    pub deleted_at: Option<i64>,
    pub roles: Vec<ServiceAccountRole>,
}

impl ServiceAccount {
    pub fn handle(&self) -> String {
        service_account_handle(&self.org, &self.name)
    }

    /// May its tokens authenticate?
    pub fn is_live(&self) -> bool {
        self.disabled_at.is_none() && self.deleted_at.is_none()
    }

    /// The roles it acts with: in its own org only, and none above
    /// [`MAX_SERVICE_ACCOUNT_ROLE`].
    pub fn bound_roles(&self) -> Vec<(Scope, Role)> {
        self.roles
            .iter()
            .map(|r| {
                let scope = match &r.project {
                    None => Scope::Org(self.org.clone()),
                    Some(name) => Scope::Project {
                        org: self.org.clone(),
                        name: name.clone(),
                    },
                };
                (scope, r.role.min(MAX_SERVICE_ACCOUNT_ROLE))
            })
            .collect()
    }
}

/// Why a service account was not written.
#[derive(Debug, thiserror::Error)]
pub enum ServiceAccountError {
    /// The org has none with that id, or it was deleted.
    #[error("no such service account")]
    NotFound,
    /// Its handle was given out before, to one that may be deleted since.
    #[error("`{0}` is taken: a service account's name is never given out again")]
    NameTaken(String),
    #[error("{0}")]
    Store(String),
}

/// Where service accounts are kept. Each write appends its security event in
/// its own transaction: neither happens without the other, except that what
/// takes access away stands when the log cannot take the event.
#[async_trait]
pub trait ServiceAccountStore: Send + Sync {
    /// `org`'s service accounts that were not deleted, by name.
    async fn service_accounts(&self, org: &str)
        -> Result<Vec<ServiceAccount>, ServiceAccountError>;
    /// The service account whose Principal is `id`, deleted ones included.
    async fn service_account(
        &self,
        id: &str,
    ) -> Result<Option<ServiceAccount>, ServiceAccountError>;
    /// Create one with no role: its Principal and its record. The answer has
    /// the id the store gave it.
    async fn create_service_account(
        &self,
        org: &str,
        name: &str,
        contact: &str,
        event: &SecurityEvent,
    ) -> Result<ServiceAccount, ServiceAccountError>;
    /// Change whom to ask about it.
    async fn set_service_account_contact(
        &self,
        org: &str,
        id: &str,
        contact: &str,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError>;
    /// Give it `role` on `project`, or on the org; the one it had there is
    /// replaced.
    async fn give_service_account_role(
        &self,
        org: &str,
        id: &str,
        role: &ServiceAccountRole,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError>;
    /// Take its role on `project`, or on the org, away.
    /// [`ServiceAccountError::NotFound`] when it has none there.
    async fn remove_service_account_role(
        &self,
        org: &str,
        id: &str,
        project: Option<&str>,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError>;
    /// Refuse its tokens from now on, or accept them again. `false`, with
    /// nothing written, when it is that way already.
    async fn set_service_account_disabled(
        &self,
        org: &str,
        id: &str,
        disabled: bool,
        event: &SecurityEvent,
    ) -> Result<bool, ServiceAccountError>;
    /// Delete it: its roles go, its tokens are revoked, and its record stays.
    async fn delete_service_account(
        &self,
        org: &str,
        id: &str,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError>;
    /// Store a token of it under `hash`, unless it was deleted since the
    /// caller read it.
    async fn put_service_account_token(
        &self,
        token: &crate::PrincipalToken,
        hash: &str,
        event: &SecurityEvent,
    ) -> Result<(), ServiceAccountError>;
}

/// The highest role `bound` gives in `scope`, the org's inherited by its
/// repositories.
pub fn bound_role_in(bound: &[(Scope, Role)], scope: &Scope) -> Option<Role> {
    let org = Scope::Org(scope.org().to_string());
    bound
        .iter()
        .filter(|(held, _)| held.is(scope) || *held == org)
        .map(|(_, role)| *role)
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Action;

    fn account(roles: &[(Option<&str>, Role)]) -> ServiceAccount {
        ServiceAccount {
            id: "p_1".into(),
            org: "acme".into(),
            name: "claude-payments".into(),
            contact: "p_2".into(),
            created_by: "p_2".into(),
            created_at: 1,
            disabled_at: None,
            deleted_at: None,
            roles: roles
                .iter()
                .map(|(project, role)| ServiceAccountRole {
                    project: project.map(Into::into),
                    role: *role,
                    given_by: "p_2".into(),
                    given_at: 1,
                })
                .collect(),
        }
    }

    /// Kills: a role row written by a later version, or by hand, that lets a
    /// service account of this version write; and one that reaches another org.
    #[test]
    fn a_stored_role_counts_as_reader_at_most_and_in_its_own_org() {
        let bound = account(&[(Some("web"), Role::Owner)]).bound_roles();
        let project = |org: &str, name: &str| Scope::Project {
            org: org.into(),
            name: name.into(),
        };
        let role = bound_role_in(&bound, &project("acme", "Web"));
        assert_eq!(role, Some(Role::Viewer));
        assert!(!role.unwrap().allows(Action::Write));
        assert_eq!(bound_role_in(&bound, &project("acme", "api")), None);
        assert_eq!(bound_role_in(&bound, &project("globex", "web")), None);
        assert_eq!(bound_role_in(&bound, &Scope::Org("acme".into())), None);

        let whole_org = account(&[(None, Role::Viewer)]).bound_roles();
        for reached in [project("acme", "api"), Scope::Org("acme".into())] {
            assert_eq!(bound_role_in(&whole_org, &reached), Some(Role::Viewer));
        }
        assert_eq!(bound_role_in(&whole_org, &project("globex", "web")), None);
    }

    #[test]
    fn a_name_cannot_leave_its_handles_shape() {
        for bad in ["", "-a", "a-", "A", "a/b", "a:b", "a~2", "a b", "ä"] {
            assert!(service_account_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(service_account_name(" claude-2 ").unwrap(), "claude-2");
    }
}
