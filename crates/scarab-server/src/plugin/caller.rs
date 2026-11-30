//! Who calls the CredentialBroker's listener ([`crate::serve::broker`]): the path
//! prefix every broker route lives under, and the caller the broker's
//! authentication hands each route.

use scarab_plugin::PluginInstallation;

/// The reserved path prefix every broker route lives under.
pub const BROKER_PREFIX: &str = "/_scarab/plugin/v1";

/// The authenticated caller: the installation its token maps to, as read
/// from the database on this request.
#[derive(Debug, Clone)]
pub struct PluginCaller(pub PluginInstallation);
