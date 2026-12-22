//! Where plugin state lives, as every plugin surface reaches it: the
//! registry's errors as API errors, the secret scope PluginConnection
//! credentials are written under, and what an installation's connection
//! slots hold (ADR 0097 §3, §5) with the rule that says whether a slot
//! serves a gate's chosen name. Run creation (`launch::connections`)
//! decides each gate's choice with that rule; the executor asks
//! [`unbound_choice`] each time a plugin gate is reached.

use std::collections::{BTreeMap, BTreeSet};

use axum::http::StatusCode;
use scarab_engine::{Db, DbError, StepRun};
use scarab_plugin::{
    PluginInstallation, PluginStore, PluginStoreError, StoredInstallation, DEFAULT_CONNECTION,
};

use crate::base::error::ApiError;

/// The reserved secret-scope org PluginConnection credentials live under
/// (ADR-0072 §5), beside forge credentials' `_forge`: a connection row holds
/// only its key there (`pc-<uuid>`), and the broker reads the bytes at use.
pub const PLUGIN_CONNECTION_CREDENTIALS_ORG: &str = "_plugin_connections";

/// [`PLUGIN_CONNECTION_CREDENTIALS_ORG`] as a secret scope.
pub fn plugin_connection_secret_scope() -> scarab_secrets::SecretScope {
    scarab_secrets::SecretScope::Org {
        org: PLUGIN_CONNECTION_CREDENTIALS_ORG.to_string(),
    }
}

/// `org`'s installation `id`. The org is compared first: another org's is not
/// found, whether or not this server can read it.
pub(crate) async fn installation_of_org(
    plugins: &dyn PluginStore,
    org: &str,
    id: &str,
) -> Result<PluginInstallation, ApiError> {
    match plugins
        .stored_installation_by_id(id)
        .await
        .map_err(plugin_store_api_error)?
    {
        Some(StoredInstallation::Readable(i)) if i.org == org => Ok(*i),
        Some(StoredInstallation::Unreadable(u)) if u.org == org => {
            Err(plugin_store_api_error(u.into()))
        }
        _ => Err(ApiError::NotFound),
    }
}

/// A [`PluginStoreError`] as the API answers it.
pub(crate) fn plugin_store_api_error(e: PluginStoreError) -> ApiError {
    match e {
        PluginStoreError::Invalid(m) => ApiError::BadRequest(m),
        e @ (PluginStoreError::NameTaken(_)
        | PluginStoreError::NameRetired(_)
        | PluginStoreError::Changed(_)
        | PluginStoreError::Conflict(_)) => ApiError::Conflict(e.to_string()),
        PluginStoreError::NotFound => ApiError::NotFound,
        e @ PluginStoreError::Killed => ApiError::Denied(e.to_string()),
        // It may be readable on another replica, or after an upgrade.
        e @ (PluginStoreError::Unreadable(_) | PluginStoreError::UnreadableConnection { .. }) => {
            ApiError::Coded {
                status: StatusCode::SERVICE_UNAVAILABLE,
                code: "plugin_unreadable",
                message: e.to_string(),
            }
        }
        // Busy reaches here only from the public API's own pool; the broker
        // answers it 503 itself.
        e
        @ (PluginStoreError::IdTaken | PluginStoreError::Busy(_) | PluginStoreError::Store(_)) => {
            ApiError::Db(DbError::Other(e.to_string()))
        }
    }
}

/// One installation, and the connection names each of its slots holds.
pub(crate) struct InstalledConnections {
    installation: PluginInstallation,
    bound: BTreeMap<String, BTreeSet<String>>,
}

impl InstalledConnections {
    /// The installation `name` of `org` and its connections; `None` when it
    /// is not installed.
    pub(crate) async fn read(
        store: &dyn PluginStore,
        org: &str,
        name: &str,
    ) -> Result<Option<Self>, PluginStoreError> {
        match store.installation(org, name).await? {
            Some(installation) => Self::of(store, installation).await.map(Some),
            None => Ok(None),
        }
    }

    /// `installation` and the connections it holds now.
    pub(crate) async fn of(
        store: &dyn PluginStore,
        installation: PluginInstallation,
    ) -> Result<Self, PluginStoreError> {
        let mut bound: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for c in store.connections(&installation.id).await? {
            bound.entry(c.slot).or_default().insert(c.name);
        }
        Ok(Self {
            installation,
            bound,
        })
    }

    /// The installation's name.
    pub(crate) fn name(&self) -> &str {
        &self.installation.name
    }

    /// The connection slots the installation's manifest declares, in order.
    pub(crate) fn slot_names(&self) -> impl Iterator<Item = &str> {
        self.installation
            .manifest
            .connections
            .iter()
            .map(|s| s.name.as_str())
    }

    /// Whether `slot` holds a connection named `name`.
    pub(crate) fn holds(&self, slot: &str, name: &str) -> bool {
        self.bound.get(slot).is_some_and(|h| h.contains(name))
    }

    /// Whether `slot` serves `name`: it holds it, or `name` is `default`
    /// and the slot holds nothing (the plugin may not use that slot; a call
    /// through it is refused at the broker).
    pub(crate) fn serves(&self, slot: &str, name: &str) -> bool {
        self.holds(slot, name)
            || (name == DEFAULT_CONNECTION && self.bound.get(slot).is_none_or(BTreeSet::is_empty))
    }

    /// The first slot of the manifest, with the name, whose choice in
    /// `stored` (a gate's stored choice, read through
    /// [`scarab_plugin::chosen_connections`]) the slot does not
    /// [`serve`](Self::serves); `None` when every slot serves its choice.
    pub(crate) fn unserved(
        &self,
        stored: Option<&BTreeMap<String, String>>,
    ) -> Option<(String, String)> {
        scarab_plugin::chosen_connections(&self.installation.manifest, stored)
            .into_iter()
            .find(|(slot, connection)| !self.serves(slot, connection))
    }

    /// The names `slot` holds, in order.
    pub(crate) fn names<'a>(&'a self, slot: &str) -> impl Iterator<Item = &'a str> {
        self.bound
            .get(slot)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }
}

/// Why plugin gate `gate` may not open a new wait: a connection it chose
/// is not served in its slot ([`InstalledConnections::unserved`]). The
/// choice is the one Run creation stored, `default` in a slot it holds none
/// for. A Rerun or a Retry reaches the
/// gate again with the same names, and a gate behind other Steps is reached
/// after an admin may have removed one; no plugin can answer such a wait,
/// so the scheduler fails the gate with this reason (git-bug 5a5a191).
///
/// `Ok(None)` too for a gate whose installation is no longer installed: the
/// wait opens and expires, as before. And for one this server cannot read:
/// what the gate chose cannot be checked, so the wait opens and stays open
/// (a server that cannot read the plugin takes no answer from it). An `Err`
/// is a store failure.
pub(crate) async fn unbound_choice(
    db: &dyn Db,
    plugins: &dyn PluginStore,
    gate: &StepRun,
) -> Result<Option<String>, String> {
    let store = |e: DbError| format!("run store: {e}");
    let Some((org, _)) = db.run_tenant(&gate.run).await.map_err(store)? else {
        return Ok(None);
    };
    let ir = db.run_ir(&gate.run).await.map_err(store)?;
    let name = ir
        .as_ref()
        .and_then(|ir| ir.get("steps"))
        .and_then(|s| s.as_array())
        .and_then(|steps| {
            steps
                .iter()
                .find(|s| s.get("id").and_then(|i| i.as_str()) == Some(gate.step.0.as_str()))
        })
        .and_then(|s| s.pointer("/plugin_gate/installation"))
        .and_then(|n| n.as_str());
    let Some(name) = name else {
        return Ok(None);
    };
    let installed = match InstalledConnections::read(plugins, &org, name).await {
        Ok(Some(installed)) => installed,
        Ok(None) => return Ok(None),
        Err(e) => {
            let Some(why) = e.unreadable() else {
                return Err(format!("plugin store: {e}"));
            };
            tracing::warn!(run = %gate.run.0, step = %gate.step.0, plugin = name, %why,
                "a plugin gate opens unchecked: this server cannot read its plugin");
            return Ok(None);
        }
    };
    let stored = db
        .gate_connections(&gate.run, &gate.step)
        .await
        .map_err(store)?;
    Ok(installed
        .unserved(stored.as_ref())
        .map(|(slot, connection)| {
            format!(
                "connection `{connection}` of slot `{slot}`, which this gate chose, is no longer \
             bound in plugin `{name}`; bind `{connection}` again, then rerun the gate"
            )
        }))
}
