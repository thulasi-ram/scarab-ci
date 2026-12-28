//! The persistence port for PluginInstallations, their PluginConnections and
//! link bindings, and the broker journal (ADR-0072 §5, §10).

use std::collections::BTreeMap;

use async_trait::async_trait;
use scarab_identity::ChangeRecord;

use crate::{
    BrokerJournalEntry, BrokerJournalFilter, BrokerJournalRecord, ConnectionSuspension,
    InstallationState, Installations, LinkKey, LinkSlotState, PluginConnection, PluginInstallation,
    PluginLinkBinding, PluginManifest, PluginStorage, PluginStorageState, RuntimeStatus,
    StoredInstallation, UnreadableInstallation,
};

/// A list read's page size when none is asked for, and the most one page
/// returns. Lists are keyset-paged: the next page starts after the last
/// row's key, so a row added between pages is neither skipped nor repeated.
pub const PAGE_DEFAULT_LIMIT: usize = 500;
pub const PAGE_MAX_LIMIT: usize = 1000;

/// A bound connection's credential key and where it is bound. Read from the
/// binding alone, whatever the installation's manifest says or a newer
/// server's binding holds beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundCredential {
    pub installation_id: String,
    /// The installation's name.
    pub installation: String,
    pub slot: String,
    /// The connection's name in the slot.
    pub name: String,
    pub base_url: String,
    pub credential_ref: String,
}

/// What an uninstall removed with the installation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginUninstall {
    /// The SecretProvider keys of its PluginConnections' credentials. The
    /// rows went with the installation; the caller deletes the secrets, which
    /// live in another store (ADR-0072 §5).
    pub connection_credential_refs: Vec<String>,
}

/// What an upgrade approves (ADR-0072 §10): a new image and manifest for an
/// installation that keeps its id, name, config (less the keys the new
/// manifest no longer declares), storage, state and connections (less the
/// slots it no longer declares).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginUpgrade {
    pub image: String,
    pub manifest: PluginManifest,
    pub manifest_sha256: String,
    /// The source the new manifest was read from, as read.
    pub source: String,
    pub source_connection: Option<String>,
    /// The Principal subject that approved the upgrade, and when (Unix-ms).
    pub approved_by: String,
    pub approved_at: i64,
    /// The StepUpConfirmation that authorised it; `None` for a same-or-
    /// narrower upgrade, which needs none.
    pub step_up_ref: Option<String>,
}

/// The version an upgrade was judged against: the installed manifest and
/// image the caller read, and the source and connection recorded for them.
/// Whether the upgrade needed a step-up was decided from all four (an
/// upgrade to the version installed that records another source asks for
/// one), so the store writes only over all four.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeBase {
    pub manifest_sha256: String,
    pub image: String,
    pub source: Option<String>,
    pub source_connection: Option<String>,
}

impl UpgradeBase {
    /// The version `installation` runs, and where it was read.
    pub fn of(installation: &PluginInstallation) -> Self {
        Self {
            manifest_sha256: installation.manifest_sha256.clone(),
            image: installation.image.clone(),
            source: installation.source.clone(),
            source_connection: installation.source_connection.clone(),
        }
    }
}

/// What an upgrade stored, and what it unbound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginUpgraded {
    pub installation: PluginInstallation,
    /// Whether another image or manifest replaced the installed one. An
    /// upgrade to the version installed replaces nothing: at most it records
    /// the source it was read from, and it does not restart the plugin.
    pub replaced: bool,
    /// The SecretProvider keys of the connections bound to slots the new
    /// manifest no longer declares: those rows went with the upgrade, and
    /// the caller deletes the secrets.
    pub connection_credential_refs: Vec<String>,
}

/// A version an installation ran before an upgrade replaced it: the history
/// an upgrade records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginInstallationVersion {
    pub installation_id: String,
    pub image: String,
    pub manifest: PluginManifest,
    pub manifest_sha256: String,
    pub source: Option<String>,
    pub source_connection: Option<String>,
    pub approved_by: String,
    pub approved_at: i64,
    /// Who upgraded it away, when, and the step-up that authorised that, if
    /// one did.
    pub replaced_by: String,
    pub replaced_at: i64,
    pub step_up_ref: Option<String>,
}

/// A [`PluginStore`] failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PluginStoreError {
    #[error("{0}")]
    Invalid(String),
    /// An installation by that name exists in the Org.
    #[error("plugin installation `{0}` already exists")]
    NameTaken(String),
    /// The name belonged to an installation that was uninstalled. Names are
    /// never reused within an Org: a new installation would otherwise inherit
    /// the old one's journal and anything else still naming it.
    #[error(
        "plugin installation name `{0}` was used by an uninstalled installation and is \
         retired; choose another name"
    )]
    NameRetired(String),
    /// The minted id collided with another installation's; mint another.
    #[error("installation id collision")]
    IdTaken,
    /// No such installation (it was uninstalled, or never existed).
    #[error("no such plugin installation")]
    NotFound,
    /// The installation is killed; nothing it sends is accepted.
    #[error("plugin installation is killed")]
    Killed,
    /// The row changed between the caller's read and its conditional write
    /// (another admin's edit landed first). Nothing was written.
    #[error("plugin installation `{0}` changed meanwhile; reload it and try again")]
    Changed(String),
    /// Refused by what is stored (ADR 0097 §8): a connection past a slot's
    /// [`MAX_CONNECTIONS_PER_SLOT`](crate::MAX_CONNECTIONS_PER_SLOT), or an
    /// upgrade that drops a slot's `multiple` while the slot holds a
    /// connection other than [`DEFAULT_CONNECTION`](crate::DEFAULT_CONNECTION).
    /// The message names what is in the way. Nothing was written.
    #[error("{0}")]
    Conflict(String),
    /// The store is saturated: no connection was free in time, or a lock
    /// wait passed its timeout. Nothing was recorded; retry later.
    #[error("plugin store busy: {0}")]
    Busy(String),
    /// The installation is stored, and this server cannot read it. It is
    /// not uninstalled, and nothing may act for it. Nothing was written.
    #[error("{}", .0.reason())]
    Unreadable(Box<UnreadableInstallation>),
    /// A connection is bound with an auth scheme this server does not know
    /// (a newer server bound it). It is bound, and nothing may use it.
    #[error(
        "this server cannot read connection `{name}` of slot `{slot}`: it is bound with the \
         auth scheme `{auth_scheme}`"
    )]
    UnreadableConnection {
        slot: String,
        name: String,
        auth_scheme: String,
    },
    /// The backing store failed, or held a row this binary cannot read.
    #[error("plugin store: {0}")]
    Store(String),
}

impl PluginStoreError {
    /// Why nothing may act for the installation asked for, when this server
    /// cannot read it or a connection it needs. `None` for every other
    /// error. A caller that reads several installations goes on with the
    /// others then.
    pub fn unreadable(&self) -> Option<String> {
        match self {
            Self::Unreadable(_) | Self::UnreadableConnection { .. } => Some(self.to_string()),
            _ => None,
        }
    }
}

impl From<Box<UnreadableInstallation>> for PluginStoreError {
    fn from(u: Box<UnreadableInstallation>) -> Self {
        Self::Unreadable(u)
    }
}

/// Durable PluginInstallations, keyed by `(org, name)` and by `id`.
#[async_trait]
pub trait PluginStore: Send + Sync {
    /// Record a new installation. Refuses a name already in use
    /// ([`PluginStoreError::NameTaken`]), one used before
    /// ([`PluginStoreError::NameRetired`]) and a colliding id
    /// ([`PluginStoreError::IdTaken`]); nothing is stored then.
    async fn install(
        &self,
        installation: &PluginInstallation,
    ) -> Result<PluginInstallation, PluginStoreError>;

    /// [`PluginStoreError::Unreadable`] when it is stored and this server
    /// cannot read it ([`Self::stored_installation`] returns it then); so
    /// for every method here that returns an installation or reads its
    /// manifest.
    async fn installation(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<PluginInstallation>, PluginStoreError>;

    /// By server-minted id — what a verified ServiceAccount maps to. Read on
    /// every broker request: this is the kill switch's check.
    async fn installation_by_id(
        &self,
        id: &str,
    ) -> Result<Option<PluginInstallation>, PluginStoreError>;

    /// Every installation in `org`, each group by name.
    async fn installations(&self, org: &str) -> Result<Installations, PluginStoreError>;

    /// Every installation in every Org, each group by id — what the plugin
    /// runtime reconciles workloads against. Only the runtime reads it: an id
    /// absent from both groups is an uninstalled installation whose workload
    /// must go.
    async fn all_installations(&self) -> Result<Installations, PluginStoreError>;

    /// Kill or re-enable. Killing records who and when; enabling clears it.
    /// Re-enabling a killed installation also resets its runtime record to
    /// `pending` with no `probe_passed_at`, so the runtime probes isolation
    /// again before it starts the workload (ADR-0072 §9: "at every start").
    /// Works on one this server cannot read too: the kill switch does not
    /// depend on the manifest. `None` if there is no such installation.
    /// `record` is written with the change, when the state changes: a second
    /// kill writes none.
    async fn set_installation_state(
        &self,
        org: &str,
        name: &str,
        state: InstallationState,
        by: &str,
        at: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<StoredInstallation>, PluginStoreError>;

    /// Set (`Some`) or remove (`None`) the installation's storage claim
    /// (ADR-0074 §7) — **only if its storage still stands as `expected`**,
    /// current and last alike, what the caller read and judged the change
    /// against; [`PluginStoreError::Changed`] otherwise, read under the
    /// installation's lock with the write. A set remembers the storage as the
    /// last; a removal keeps the removed storage as the last
    /// ([`PluginStorageState::Removed`]) until the installation is
    /// uninstalled. `None` if there is no such installation.
    async fn set_installation_storage(
        &self,
        org: &str,
        name: &str,
        storage: Option<&PluginStorage>,
        expected: &PluginStorageState,
    ) -> Result<Option<PluginInstallation>, PluginStoreError>;

    /// Where the installation's storage stands: set, removed with its last
    /// storage, or never set. `None` if there is no such installation.
    async fn storage_state(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<PluginStorageState>, PluginStoreError>;

    /// Upgrade the installation to `upgrade`'s image and manifest — **only if
    /// its manifest and image are still `expected`'s**, the version the
    /// caller read and judged the upgrade against ([`PluginStoreError::Changed`]
    /// otherwise; nothing is written). An upgrade to the image and manifest
    /// installed replaces nothing: it records the source and connection it
    /// was read through when they differ, and keeps who approved the
    /// installation, its versions and its runtime record. Otherwise, in one
    /// transaction: the version it
    /// replaces is recorded ([`Self::installation_versions`]); config keys,
    /// connection slots and link bindings the new manifest does not declare
    /// are dropped, and so are the connections
    /// [`connections_an_upgrade_deletes`](crate::connections_an_upgrade_deletes)
    /// names (every connection of a dropped slot, and one whose auth scheme
    /// its slot no longer allows), with their stored
    /// credential and the link bindings made for them, last base URLs and
    /// all (a dropped link slot keeps its last base URL, as a clear does:
    /// [`LinkSlotState::Cleared`]);
    /// the state version is bumped and the runtime record reset to `pending`
    /// with no probe, so the runtime proves isolation again before the new
    /// image starts and a status decided for the old one never lands.
    /// [`PluginStoreError::Conflict`] when a slot the new manifest keeps
    /// without `multiple` holds a connection other than
    /// [`DEFAULT_CONNECTION`](crate::DEFAULT_CONNECTION), or a link slot it
    /// keeps no longer binds per the same connection slot while it holds a
    /// binding for another name
    /// ([`link_bindings_an_upgrade_blocks`](crate::link_bindings_an_upgrade_blocks)),
    /// checked under the installation's lock (so a bind cannot slip in);
    /// nothing is written. `None` if there is no such installation.
    async fn upgrade_installation(
        &self,
        org: &str,
        name: &str,
        expected: &UpgradeBase,
        upgrade: &PluginUpgrade,
    ) -> Result<Option<PluginUpgraded>, PluginStoreError>;

    /// The versions upgrades replaced, oldest first.
    async fn installation_versions(
        &self,
        installation_id: &str,
    ) -> Result<Vec<PluginInstallationVersion>, PluginStoreError>;

    /// Record what the plugin runtime observed of installation `id`'s
    /// workload — written **only if the installation is still in
    /// `decided_in` at `decided_at_version`**, the state and state version
    /// the runtime read before acting. A kill or enable that lands while the
    /// runtime was probing or applying is then never overwritten by a status
    /// decided for the old state, even a kill and re-enable that leave the
    /// state as it was (git-bug da0af59); the next pass decides again.
    /// Returns whether a row was written.
    async fn set_runtime_status(
        &self,
        id: &str,
        decided_in: InstallationState,
        decided_at_version: i64,
        status: RuntimeStatus,
        message: &str,
        probe_passed_at: Option<i64>,
    ) -> Result<bool, PluginStoreError>;

    /// Uninstall: remove the installation, its PluginConnections and its
    /// link bindings, revoke every OAuth grant for its endpoints with their
    /// access tokens, and retire its name in the Org for good — atomically.
    /// Works on one this server cannot read too.
    /// Returns what it removed; `None` if there was no such installation.
    /// `record` is written with the removal.
    async fn uninstall(
        &self,
        org: &str,
        name: &str,
        by: &str,
        at: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<PluginUninstall>, PluginStoreError>;

    /// Bind (or re-bind) the connection `(slot, name)` of a
    /// PluginConnection, replacing that connection's previous binding whole.
    /// Returns the previous binding's `credential_ref`, whose secret the
    /// caller now deletes. Checked under the installation's lock, against
    /// the manifest read there (so an upgrade that lands first is seen):
    /// [`PluginStoreError::NotFound`] if the installation is gone (an
    /// uninstall won the race) or its manifest declares no such slot (an
    /// upgrade that dropped it won the race);
    /// [`PluginStoreError::Invalid`] for a name that is not a connection
    /// name ([`crate::validate_connection_name`]) or a name other than
    /// [`DEFAULT_CONNECTION`](crate::DEFAULT_CONNECTION) on a slot without
    /// `multiple`; [`PluginStoreError::Conflict`] for a new name on a slot
    /// that holds [`MAX_CONNECTIONS_PER_SLOT`](crate::MAX_CONNECTIONS_PER_SLOT)
    /// already. Nothing is stored on an error.
    async fn put_connection(
        &self,
        connection: &PluginConnection,
    ) -> Result<Option<String>, PluginStoreError>;

    /// The credential key of every connection bound in `org`, or in every
    /// Org: those of installations and with auth schemes this server cannot
    /// read included.
    async fn bound_credentials(
        &self,
        org: Option<&str>,
    ) -> Result<Vec<BoundCredential>, PluginStoreError>;

    /// The installation's PluginConnections, by slot, then by name.
    async fn connections(
        &self,
        installation_id: &str,
    ) -> Result<Vec<PluginConnection>, PluginStoreError>;

    /// One connection, by slot and name — what the broker reads on every
    /// proxied request, and re-reads while a response streams, so a re-bind
    /// or unbind reaches a stream already open. Never another name's row.
    async fn connection(
        &self,
        installation_id: &str,
        slot: &str,
        name: &str,
    ) -> Result<Option<PluginConnection>, PluginStoreError>;

    /// Unbind one connection of a slot, the slot's other connections kept,
    /// and forget the link bindings made for it
    /// ([`link_bindings_of_connections`](crate::link_bindings_of_connections))
    /// with their last base URLs, so a connection bound later under the same
    /// name starts with no link history, in one transaction under the
    /// installation's lock. Returns the removed
    /// binding (its secret is the caller's to delete); `None` if it was not
    /// bound.
    async fn delete_connection(
        &self,
        installation_id: &str,
        slot: &str,
        name: &str,
    ) -> Result<Option<PluginConnection>, PluginStoreError>;

    /// Suspend (`Some`) or resume (`None`) the connection `(slot, name)`
    /// (ADR 0097 §7). Suspending one already suspended keeps who suspended
    /// it first, and when. Returns the connection as it now stands; `None`
    /// if it is not bound. The row is locked first: a bind, a remove or
    /// another suspend of it waits. `record` is written with the change, when
    /// there is one: suspending one already suspended writes none.
    async fn set_connection_suspended(
        &self,
        installation_id: &str,
        slot: &str,
        name: &str,
        suspended: Option<&ConnectionSuspension>,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<PluginConnection>, PluginStoreError>;

    /// When each of the installation's bound connections was last called
    /// through the broker, keyed by `(slot, name)`: the `started_at`
    /// (Unix-ms) of its newest `head` journal row, a request forwarded to
    /// it. A refused request does not count: it never reached the
    /// connection. A connection never called is absent.
    async fn connection_last_calls(
        &self,
        installation_id: &str,
    ) -> Result<BTreeMap<(String, String), i64>, PluginStoreError>;

    /// Bind (or re-bind) a link slot, for one connection, to its base URL,
    /// replacing that binding, and remember it as its last base URL —
    /// **only if it still stands as `expected`**
    /// ([`LinkSlotState::same_as`]), what the caller read and judged the
    /// change against; [`PluginStoreError::Changed`] otherwise, read under
    /// the same locks as the write. Checked against the manifest read under
    /// the installation's lock (so an upgrade that lands first is seen):
    /// [`PluginStoreError::NotFound`] if the installation is gone, its
    /// manifest does not declare the slot, or the slot is bound per
    /// connection (`per_connection_of`) and that connection is not bound;
    /// [`PluginStoreError::Invalid`] for an empty slot, a base URL that is
    /// not `http(s)://`, a connection that is not a connection name, or one
    /// other than [`DEFAULT_CONNECTION`](crate::DEFAULT_CONNECTION) on a
    /// slot without `per_connection_of`. Nothing is stored on an error.
    async fn put_link_binding(
        &self,
        binding: &PluginLinkBinding,
        expected: &LinkSlotState,
    ) -> Result<(), PluginStoreError>;

    /// The installation's link bindings, by slot, then by connection.
    async fn link_bindings(
        &self,
        installation_id: &str,
    ) -> Result<Vec<PluginLinkBinding>, PluginStoreError>;

    /// Where each link binding of the installation stands that was ever
    /// set, by (link slot, connection): set, or cleared with its last base
    /// URL. A key missing from the map was never set. Slots the manifest no
    /// longer declares are included.
    async fn link_slot_states(
        &self,
        installation_id: &str,
    ) -> Result<BTreeMap<LinkKey, LinkSlotState>, PluginStoreError>;

    /// Clear a link slot's binding for one connection, whether or not the
    /// manifest still declares the slot; it keeps the removed base URL as
    /// its last ([`LinkSlotState::Cleared`]). Returns the removed binding;
    /// `None` if it was not bound.
    async fn delete_link_binding(
        &self,
        installation_id: &str,
        slot: &str,
        connection: &str,
    ) -> Result<Option<PluginLinkBinding>, PluginStoreError>;

    /// Append broker journal entries (ADR-0072 §5), in order.
    async fn append_broker_journal(
        &self,
        entries: &[BrokerJournalEntry],
    ) -> Result<(), PluginStoreError>;

    /// The installation's journal rows `filter` selects, newest first, in
    /// one read. A row's id is the keyset: pass the last id of a page as
    /// `before` to read the next, older one.
    async fn broker_journal(
        &self,
        installation_id: &str,
        filter: &BrokerJournalFilter,
    ) -> Result<Vec<BrokerJournalRecord>, PluginStoreError>;

    /// Drop journal entries started before `started_before`. Returns how many
    /// went.
    async fn prune_broker_journal(&self, started_before: i64) -> Result<u64, PluginStoreError>;
}

impl<'a> dyn PluginStore + 'a {
    /// The installation `name` of `org`, readable or not.
    pub async fn stored_installation(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<StoredInstallation>, PluginStoreError> {
        readable_or_not(self.installation(org, name).await)
    }

    /// The installation `id`, readable or not.
    pub async fn stored_installation_by_id(
        &self,
        id: &str,
    ) -> Result<Option<StoredInstallation>, PluginStoreError> {
        readable_or_not(self.installation_by_id(id).await)
    }

    /// The retention sweep (ADR-0072 §5): drop the broker journal entries
    /// older than [`BROKER_JOURNAL_RETENTION_MS`](crate::BROKER_JOURNAL_RETENTION_MS)
    /// at `now_ms`. Returns how many went.
    pub async fn expire_broker_journal(&self, now_ms: i64) -> Result<u64, PluginStoreError> {
        self.prune_broker_journal(now_ms - crate::BROKER_JOURNAL_RETENTION_MS)
            .await
    }
}

fn readable_or_not(
    read: Result<Option<PluginInstallation>, PluginStoreError>,
) -> Result<Option<StoredInstallation>, PluginStoreError> {
    match read {
        Ok(found) => Ok(found.map(|i| StoredInstallation::Readable(Box::new(i)))),
        Err(PluginStoreError::Unreadable(u)) => Ok(Some(StoredInstallation::Unreadable(u))),
        Err(e) => Err(e),
    }
}
