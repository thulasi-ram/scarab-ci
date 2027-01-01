//! The identity stores of the plugin endpoints.

/// `DelegatedCallStore` (ADR-0086 §3, §4): PluginApi's handles and its
/// journal of delegated calls.
mod delegated_calls;
/// `PluginEndpointAddressStore` (ADR-0102): the readable addresses of Plugin
/// endpoints.
mod endpoint_addresses;
/// `PluginFrameSessionStore`: the sessions a browser shows a Plugin's UI
/// page in a frame with.
mod frame_sessions;
