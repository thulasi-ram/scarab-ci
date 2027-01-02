//! `SCARAB_CLIENT_IP_HEADER` and `SCARAB_TRUSTED_PROXIES`: which address a
//! per-client limit counts a request against, and
//! `SCARAB_AUDIT_CLIENT_ADDRESS`: whether it is written down.
//!
//! By default it is the connection's peer IP. Behind a proxy or an ingress
//! that is the proxy's address, so every viewer shares it. An operator whose
//! proxy writes the client's address into a header names that header and
//! lists the proxy's address ranges; the address is read from the header
//! only on a connection from one of those ranges. Anything else that
//! reaches the server directly (a step Pod) could write the header too, so
//! its requests count against their own peer IP.
//!
//! `Forwarded:` (RFC 7239) is not read.

use std::net::{IpAddr, SocketAddr};
use std::sync::Once;

use axum::extract::connect_info::ConnectInfo;
use axum::http::{Extensions, HeaderMap, HeaderName};

use crate::base::config::error::ConfigError;

/// Where a request's client address is read from: the connection's peer, or
/// a header the deployment's proxy sets.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientAddresses {
    /// `None`: the peer IP only, and no header is read.
    header: Option<HeaderName>,
    /// The peers whose `header` is read: the proxy's address ranges.
    trusted_proxies: Vec<AddressRange>,
    /// Whether sign-ins and sensitive reads are recorded with the address.
    recorded: bool,
}

/// An address range in CIDR notation (`10.0.0.0/8`, `2001:db8::/32`, or one
/// address).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AddressRange {
    network: IpAddr,
    prefix: u8,
}

impl AddressRange {
    fn parse(raw: &str) -> Option<Self> {
        let (address, prefix) = match raw.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (raw, None),
        };
        let network = address.parse::<IpAddr>().ok()?.to_canonical();
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => {
                p.parse::<u8>().ok().filter(|p| *p <= max)?
            }
            Some(_) => return None,
        };
        Some(Self { network, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        let masked = |bits: u128, width: u32| {
            let shift = width - u32::from(self.prefix);
            bits.checked_shr(shift).unwrap_or(0)
        };
        match (self.network, ip.to_canonical()) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                masked(u32::from(n).into(), 32) == masked(u32::from(a).into(), 32)
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                masked(u128::from(n), 128) == masked(u128::from(a), 128)
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for AddressRange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.network, self.prefix)
    }
}

/// The once-per-process warning that the named header held something that
/// is not an address.
static UNPARSABLE_HEADER_WARNED: Once = Once::new();

impl ClientAddresses {
    /// Read the client address from `header` on a connection from one of
    /// `trusted_proxies` (CIDR ranges), which the proxy in front of the
    /// server sets or appends to. `None` when a range is not CIDR notation.
    pub fn from_header<'a>(
        header: HeaderName,
        trusted_proxies: impl IntoIterator<Item = &'a str>,
    ) -> Option<Self> {
        let trusted_proxies = trusted_proxies
            .into_iter()
            .map(AddressRange::parse)
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            header: Some(header),
            trusted_proxies,
            recorded: false,
        })
    }

    /// The same, with the address written down.
    pub fn recorded(self) -> Self {
        Self {
            recorded: true,
            ..self
        }
    }

    /// `SCARAB_CLIENT_IP_HEADER` and `SCARAB_TRUSTED_PROXIES`. The header
    /// unset or blank is the peer IP. A value that is not a header name, a
    /// range that is not CIDR notation, or a header with no trusted proxy
    /// refuses the boot. Trusted proxies with no header are not used.
    /// `recorded` is `SCARAB_AUDIT_CLIENT_ADDRESS`: unset or blank is off.
    pub(super) fn resolve(
        header: Option<String>,
        trusted_proxies: Option<String>,
        recorded: Option<String>,
    ) -> Result<Self, ConfigError> {
        let recorded = match recorded.as_deref().unwrap_or_default().trim() {
            "" | "false" => false,
            "true" => true,
            other => return Err(ConfigError::InvalidAuditClientAddress(other.to_string())),
        };
        let trusted_proxies = trusted_proxies
            .as_deref()
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(|r| {
                AddressRange::parse(r).ok_or_else(|| ConfigError::InvalidTrustedProxy(r.into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let header = match header.filter(|v| !v.trim().is_empty()) {
            None => {
                return Ok(Self {
                    recorded,
                    ..Self::default()
                })
            }
            Some(v) => HeaderName::from_bytes(v.trim().as_bytes())
                .map_err(|_| ConfigError::InvalidClientIpHeader(v))?,
        };
        if trusted_proxies.is_empty() {
            return Err(ConfigError::ClientIpHeaderWithoutTrustedProxies);
        }
        Ok(Self {
            header: Some(header),
            trusted_proxies,
            recorded,
        })
    }

    /// The client address of a request with `headers` and `extensions`.
    ///
    /// With a header named and the peer in a trusted proxy range, the last
    /// entry of the header's last line: a proxy that appends
    /// (`X-Forwarded-For`) adds its entry at the end, so entries before it
    /// may come from the client and are never read. A port and IPv6
    /// brackets are stripped (`203.0.113.9:443`, `[2001:db8::1]:443`). When
    /// that entry is missing or is not an IP address, the peer IP. Any
    /// other peer, or no header named: the peer IP. `unknown` when there is
    /// no peer IP either (a test that calls the router with no connection).
    /// An IPv6 address is given as its /64 (see [`counted_as`]).
    pub fn of(&self, headers: &HeaderMap, extensions: &Extensions) -> String {
        self.address(headers, extensions)
            .map_or_else(|| "unknown".to_string(), counted_as)
    }

    /// The same address whole, to be written down; `None` unless the operator
    /// asked for that (`SCARAB_AUDIT_CLIENT_ADDRESS`).
    pub(crate) fn to_record(&self, headers: &HeaderMap, extensions: &Extensions) -> Option<String> {
        if !self.recorded {
            return None;
        }
        let address = self.address(headers, extensions)?;
        Some(address.to_canonical().to_string())
    }

    /// What to log at start when addresses are recorded and may be those of a
    /// proxy: the chart can only see its own Ingress.
    pub fn warning(&self) -> Option<&'static str> {
        (self.recorded && self.header.is_none()).then_some(
            "SCARAB_AUDIT_CLIENT_ADDRESS is on and SCARAB_CLIENT_IP_HEADER is not set: the \
             address of each connection is recorded. Behind an ingress, a gateway or another \
             proxy that is the proxy's address, the same for everybody",
        )
    }

    fn address(&self, headers: &HeaderMap, extensions: &Extensions) -> Option<IpAddr> {
        let peer = extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(a)| a.ip().to_canonical());
        match (&self.header, peer) {
            (Some(name), Some(peer)) if self.trusted_proxies.iter().any(|r| r.contains(peer)) => {
                Some(header_address(name, headers).unwrap_or(peer))
            }
            _ => peer,
        }
    }
}

/// The address in the last entry of `name`'s last line, if it is one.
/// Warns once per process when the header is there but that entry is
/// not an address; the value is not logged.
fn header_address(name: &HeaderName, headers: &HeaderMap) -> Option<IpAddr> {
    let line = headers.get_all(name).iter().next_back()?;
    let parsed = line
        .to_str()
        .ok()
        .and_then(|l| l.rsplit(',').next())
        .and_then(|last| entry_address(last.trim()));
    if parsed.is_none() {
        UNPARSABLE_HEADER_WARNED.call_once(|| {
            tracing::warn!(
                header = %name,
                "the client-IP header's last entry is not an IP address; using the \
                 connection's address (warned once per process)"
            )
        });
    }
    parsed
}

/// The IP address of one header entry: an address, an address with a port
/// (`203.0.113.9:443`, `[2001:db8::1]:443`), or a bracketed IPv6 address.
fn entry_address(entry: &str) -> Option<IpAddr> {
    entry
        .parse::<IpAddr>()
        .ok()
        .or_else(|| entry.parse::<SocketAddr>().ok().map(|s| s.ip()))
        .or_else(|| {
            entry
                .strip_prefix('[')?
                .strip_suffix(']')?
                .parse::<IpAddr>()
                .ok()
        })
}

/// The key an address is counted under. An IPv6 client usually holds a
/// whole /64 and can pick a new address in it for each request, so IPv6
/// addresses count by their /64; an IPv4-mapped IPv6 address counts as the
/// IPv4 address.
fn counted_as(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
    }
}

/// What the startup report says.
impl std::fmt::Display for ClientAddresses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.recorded {
            true => "recorded with sign-ins and sensitive reads; ",
            false => "not recorded; ",
        })?;
        match &self.header {
            Some(h) => {
                let ranges: Vec<String> =
                    self.trusted_proxies.iter().map(|r| r.to_string()).collect();
                write!(
                    f,
                    "the last entry of header `{h}` on a connection from {}, else the \
                     connection's address",
                    ranges.join(", ")
                )
            }
            None => f.write_str(
                "the connection's address (behind a proxy, set SCARAB_CLIENT_IP_HEADER and \
                 SCARAB_TRUSTED_PROXIES)",
            ),
        }
    }
}
