//! `SCARAB_CLIENT_IP_HEADER`: which address a per-client limit counts a
//! request against.
//!
//! By default it is the connection's peer IP. Behind a proxy or an ingress
//! that is the proxy's address, so every viewer shares it. An operator whose
//! proxy writes the client's address into a header names that header, and
//! the address is read from it.

use std::net::{IpAddr, SocketAddr};

use axum::extract::connect_info::ConnectInfo;
use axum::http::{Extensions, HeaderMap, HeaderName};

use crate::base::config::error::ConfigError;

/// Where a request's client address is read from: the connection's peer, or
/// a header the deployment's proxy sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientAddresses {
    /// `None`: the peer IP only, and no header is read.
    header: Option<HeaderName>,
}

impl ClientAddresses {
    /// Read the client address from `header`, which the proxy in front of
    /// the server sets or appends to.
    pub fn from_header(header: HeaderName) -> Self {
        Self {
            header: Some(header),
        }
    }

    /// `SCARAB_CLIENT_IP_HEADER`'s value: unset or blank is the peer IP; a
    /// value that is not a header name refuses the boot.
    pub(super) fn resolve(raw: Option<String>) -> Result<Self, ConfigError> {
        match raw.filter(|v| !v.trim().is_empty()) {
            None => Ok(Self::default()),
            Some(v) => HeaderName::from_bytes(v.trim().as_bytes())
                .map(Self::from_header)
                .map_err(|_| ConfigError::InvalidClientIpHeader(v)),
        }
    }

    /// The client address of a request with `headers` and `extensions`.
    ///
    /// With a header named, the last entry of the header's last line: a
    /// proxy that appends (`X-Forwarded-For`) adds its entry at the end, so
    /// entries before it may come from the client and are never read. When
    /// that entry is missing or is not an IP address, the peer IP. Without a
    /// header named, the peer IP. `unknown` when there is no peer IP either
    /// (a test that calls the router with no connection). An IPv6 address
    /// is given as its /64 (see [`counted_as`]).
    pub fn of(&self, headers: &HeaderMap, extensions: &Extensions) -> String {
        let peer = || {
            extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(a)| a.ip())
        };
        let from_header = |name: &HeaderName| {
            let line = headers.get_all(name).iter().next_back()?;
            let last = line.to_str().ok()?.rsplit(',').next()?;
            last.trim().parse::<IpAddr>().ok()
        };
        let address = match &self.header {
            None => peer(),
            Some(name) => from_header(name).or_else(peer),
        };
        address.map_or_else(|| "unknown".to_string(), counted_as)
    }
}

/// The key an address is counted under. An IPv6 client usually holds a
/// whole /64 and can pick a new address in it for each request, so IPv6
/// addresses count by their /64; an IPv4-mapped IPv6 address counts as the
/// IPv4 address.
fn counted_as(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
    }
}

/// What the startup report says.
impl std::fmt::Display for ClientAddresses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.header {
            Some(h) => write!(
                f,
                "the last entry of header `{h}`, else the connection's address"
            ),
            None => f.write_str(
                "the connection's address (behind a proxy, set SCARAB_CLIENT_IP_HEADER)",
            ),
        }
    }
}
