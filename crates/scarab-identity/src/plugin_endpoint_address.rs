//! PluginEndpointAddresses (ADR-0102): a label of an Org that points at one
//! endpoint of one of its PluginInstallations. It is a resource that OAuth
//! grants are made for, so it is kept, moved and stopped beside them.

use async_trait::async_trait;
use thiserror::Error;

use crate::SecurityEvent;

/// One endpoint of one installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginEndpointTarget {
    pub installation_id: String,
    pub endpoint_path: String,
}

/// An address as its org's admins see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginEndpointAddress {
    pub label: String,
    /// What it points at, or last pointed at once `ended_at` is set.
    pub target: PluginEndpointTarget,
    /// The target installation's name, also after it was uninstalled.
    pub installation_name: String,
    /// Counts each change: a change names the version it was judged against.
    pub version: i64,
    /// The Principal who pointed it there, and when (Unix-ms).
    pub set_by: String,
    pub set_at: i64,
    /// Since when it answers nothing (Unix-ms): an admin stopped it, or its
    /// installation was uninstalled. `None` while it is in use.
    pub ended_at: Option<i64>,
    /// How many different people hold a live grant for it; once it ended, how
    /// many did when it ended.
    pub people: i64,
}

/// A change of an address: the address it is about, the version the caller
/// judged it against (0: it does not exist yet), and the path of its URL. Its
/// grants name that URL on whichever host the server had when each was made.
#[derive(Debug, Clone, Copy)]
pub struct PluginEndpointAddressChange<'a> {
    pub org: &'a str,
    pub label: &'a str,
    pub expected_version: i64,
    pub url_path: &'a str,
}

/// Why an address was not changed. Nothing was written.
#[derive(Debug, Error)]
pub enum PluginEndpointAddressError {
    /// The org has no such installation, or its manifest does not register
    /// the endpoint.
    #[error("the org has no installation with that endpoint")]
    NoSuchEndpoint,
    /// It changed since the caller read it.
    #[error("the address changed since it was read; reload and choose again")]
    Changed,
    /// The endpoint has another address, named here.
    #[error("the endpoint already has the address `{0}`; stop using that one first")]
    EndpointHasOne(String),
    /// It answers nothing already.
    #[error("the address is not in use")]
    NotInUse,
    #[error("plugin endpoint address store: {0}")]
    Store(String),
}

/// Where PluginEndpointAddresses are kept.
#[async_trait]
pub trait PluginEndpointAddressStore: Send + Sync {
    /// What `org`'s `label` points at now: read on every use, never cached,
    /// so a move is seen by the next request on every server. `None` for an
    /// address nobody made, one an admin stopped, and one whose installation
    /// was uninstalled.
    async fn address_target(
        &self,
        org: &str,
        label: &str,
    ) -> Result<Option<PluginEndpointTarget>, PluginEndpointAddressError>;

    /// `org`'s addresses, by label. `url_prefix` and the label make the URL
    /// that the grants counted in `people` name.
    async fn addresses(
        &self,
        org: &str,
        url_prefix: &str,
        now_ms: i64,
    ) -> Result<Vec<PluginEndpointAddress>, PluginEndpointAddressError>;

    /// Create the address, or point it elsewhere, and in the same transaction
    /// revoke every live grant made at it, on any host, with their access
    /// tokens, drop its codes, and record `event`, its detail given the number
    /// of `grants_revoked`. The target
    /// is checked under its installation's lock, so an uninstall or an
    /// upgrade is either seen here or waits.
    async fn set_address(
        &self,
        change: PluginEndpointAddressChange<'_>,
        target: &PluginEndpointTarget,
        event: &SecurityEvent,
    ) -> Result<(), PluginEndpointAddressError>;

    /// Stop using the address: it stays the org's and answers nothing. Grants
    /// and `event` as in [`Self::set_address`].
    async fn stop_address(
        &self,
        change: PluginEndpointAddressChange<'_>,
        event: &SecurityEvent,
    ) -> Result<(), PluginEndpointAddressError>;
}
