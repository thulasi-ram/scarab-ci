//! The maintainers of an Environment (ADR-0103): people an org admin lets
//! change its protection rules, and nothing else about it.
//!
//! A grant names the Environment by its id, so one made again under the same
//! name has none. It counts only while the person holds a role on the Org
//! itself and has not left it since. A write that ends that deletes the
//! grant with an event, so it never comes back by itself.

use async_trait::async_trait;
use scarab_identity::SecurityEvent;

use crate::{EnvironmentProtectionRules, OrgEnvironment, OrgEnvironmentError};

/// One grant that counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentMaintainer {
    /// The person's Principal id.
    pub principal: String,
    /// The Principal id of the admin who made them one.
    pub granted_by: String,
    /// Unix ms.
    pub granted_at: i64,
}

/// What [`EnvironmentMaintainerStore::grant_maintainer`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintainerGrant {
    Granted,
    /// Nothing written: the person holds no role on the Org itself.
    NoOrgRole,
}

/// Who maintains which Environment, and the one write a maintainer makes.
/// Each change is written with its event, in one transaction.
#[async_trait]
pub trait EnvironmentMaintainerStore: Send + Sync {
    /// Whether `principal` maintains `environment`. `false` for an
    /// Environment that does not exist.
    async fn maintains(
        &self,
        org: &str,
        environment: &str,
        principal: &str,
    ) -> Result<bool, OrgEnvironmentError>;

    /// The Environments `principal` maintains, as `(org, name)`, sorted. What
    /// a page shows; a write asks [`maintains`](Self::maintains). It does not
    /// read the log for a leave an older server handled.
    async fn maintained_by(
        &self,
        principal: &str,
    ) -> Result<Vec<(String, String)>, OrgEnvironmentError>;

    /// The maintainers of `environment`, longest first.
    async fn maintainers(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<EnvironmentMaintainer>, OrgEnvironmentError>;

    /// Make `maintainer` one of `environment`. A second grant renews the
    /// first. Refused for an Environment the Helm chart owns.
    async fn grant_maintainer(
        &self,
        org: &str,
        environment: &str,
        maintainer: &EnvironmentMaintainer,
        event: &SecurityEvent,
    ) -> Result<MaintainerGrant, OrgEnvironmentError>;

    /// `false`, and no event, when `principal` had no grant. The revoke
    /// stands when the log does not take `event`.
    async fn revoke_maintainer(
        &self,
        org: &str,
        environment: &str,
        principal: &str,
        event: &SecurityEvent,
    ) -> Result<bool, OrgEnvironmentError>;

    /// Write `rules` as `maintainer`, if the baseline is still `expected`.
    /// The grant is checked again and held in the transaction that writes.
    /// `None`, and nothing written, when they do not maintain it (any more).
    #[allow(clippy::too_many_arguments)]
    async fn change_baseline_as_maintainer(
        &self,
        org: &str,
        environment: &str,
        maintainer: &str,
        rules: &EnvironmentProtectionRules,
        expected: &EnvironmentProtectionRules,
        now_ms: i64,
        event: &SecurityEvent,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError>;
}
