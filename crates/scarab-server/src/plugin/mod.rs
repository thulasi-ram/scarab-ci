//! Plugins (ADR-0072, ADR-0086).

/// An installation's manifest hash and the gates it compiles to.
pub mod admin;
/// PluginApi: a Plugin calling core as one caller, on the broker listener,
/// and the DelegatedCallerHandle it presents.
pub mod api;
pub mod broker_proxy;
/// Who calls the broker listener: its path prefix and authenticated caller.
pub mod caller;
/// The endpoint extension point: an outside request forwarded to a Plugin.
pub mod endpoint;
/// A Plugin endpoint's address: its canonical URL and that URL read back.
pub mod endpoint_address;
/// Framed Plugin UI: where a frame shows, its context and its headers.
pub mod frame;
pub mod gates;
pub mod oauth_server;
pub mod policy;
/// The plugin runtime's leased reconcile loop: namespace baseline,
/// isolation probe, one workload per installation.
pub mod runtime;
/// What the Plugin handlers read of the server's state.
pub(crate) mod state;
/// Step credentials (ADR-0090): asking a plugin for a Step's credential,
/// and signing the certificate it exchanges.
pub mod step_credential;
pub mod store;
/// How core reaches an installation's own HTTP server, for its endpoint
/// and its framed UI.
pub(crate) mod upstream;
