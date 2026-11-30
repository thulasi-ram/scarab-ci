//! Plugins (ADR-0072, ADR-0086).

/// The org-admin API for PluginInstallations: fetch a manifest to review,
/// install, upgrade, uninstall, the kill switch, connections.
pub mod admin;
/// PluginApi: a Plugin calling core as one caller, on the broker listener.
pub mod api;
pub mod broker_proxy;
/// Who calls the broker listener: its path prefix and authenticated caller.
pub mod caller;
/// The endpoint extension point: an outside request forwarded to a Plugin.
pub mod endpoint;
pub mod endpoint_address;
pub mod gates;
pub mod oauth_server;
pub mod policy;
/// The plugin runtime's leased reconcile loop: namespace baseline,
/// isolation probe, one workload per installation.
pub mod runtime;
pub mod store;
