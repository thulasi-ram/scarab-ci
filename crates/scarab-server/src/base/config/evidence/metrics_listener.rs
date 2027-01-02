//! `SCARAB_METRICS_ADDR`: a listener of its own for `/metrics`.

use std::net::SocketAddr;

use crate::base::config::error::ConfigError;
use crate::base::config::plugins::{listeners_clash, PluginsConfig};

/// The address, or `None` while `/metrics` stays on the API's.
///
/// A server that is told nothing keeps it there, while the chart names a port.
/// Outside the chart nobody has said that a second port is free, and one that is
/// taken stops the server; a chart from before the setting scrapes the API's.
/// The startup report says which of the two it is.
///
/// It must not be
/// another listener's: the second of the two to bind would stop the server with
/// an error that names neither setting.
pub(in crate::base::config) fn from_env(
    env: &impl Fn(&str) -> Option<String>,
    api_addr: &str,
    plugins: &PluginsConfig,
) -> Result<Option<String>, ConfigError> {
    let set = env("SCARAB_METRICS_ADDR").map(|addr| addr.trim().to_string());
    let Some(addr) = set.filter(|addr| !addr.is_empty()) else {
        return Ok(None);
    };
    let refused = |why: String| Err(ConfigError::InvalidMetricsAddr(why));
    if addr.parse::<SocketAddr>().is_err() {
        return refused(format!("want an `ip:port` address, got {addr:?}"));
    }
    if listeners_clash(&addr, api_addr) {
        return refused(format!("{addr} is the API's own address (SCARAB_ADDR)"));
    }
    if plugins.enabled && listeners_clash(&addr, &plugins.broker_addr) {
        return refused(format!(
            "{addr} is the broker's address (SCARAB_BROKER_ADDR)"
        ));
    }
    Ok(Some(addr))
}
