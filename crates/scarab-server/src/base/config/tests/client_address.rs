use std::net::SocketAddr;

use axum::extract::connect_info::ConnectInfo;
use axum::http::{Extensions, HeaderMap, HeaderName, HeaderValue};

use super::{cli, dev_env};
use crate::base::config::error::ConfigError;
use crate::base::config::{ClientAddresses, Config};

const PEER: &str = "10.0.0.7";

fn from_peer() -> Extensions {
    let mut e = Extensions::new();
    e.insert(ConnectInfo(SocketAddr::from(([10, 0, 0, 7], 41234))));
    e
}

fn headers(lines: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (name, value) in lines {
        h.append(*name, HeaderValue::from_static(value));
    }
    h
}

fn x_forwarded_for() -> ClientAddresses {
    ClientAddresses::from_header(HeaderName::from_static("x-forwarded-for"))
}

/// No header named: the peer IP, whatever headers the request carries.
#[test]
fn unset_reads_the_peer_and_no_header() {
    let h = headers(&[
        ("x-forwarded-for", "203.0.113.9"),
        ("x-real-ip", "203.0.113.9"),
    ]);
    assert_eq!(ClientAddresses::default().of(&h, &from_peer()), PEER);
    assert_eq!(
        ClientAddresses::default().of(&HeaderMap::new(), &Extensions::new()),
        "unknown"
    );
}

/// A header named: its value, or the last entry of a list, trimmed.
#[test]
fn set_reads_the_last_entry_of_the_header() {
    let real_ip = ClientAddresses::from_header(HeaderName::from_static("x-real-ip"));
    let h = headers(&[("x-real-ip", "203.0.113.9")]);
    assert_eq!(real_ip.of(&h, &from_peer()), "203.0.113.9");
    let h = headers(&[("x-forwarded-for", "198.51.100.1, 203.0.113.9 ")]);
    assert_eq!(x_forwarded_for().of(&h, &from_peer()), "203.0.113.9");
    let h = headers(&[("x-forwarded-for", " 2001:db8::1")]);
    assert_eq!(x_forwarded_for().of(&h, &from_peer()), "2001:db8:0:0::/64");
}

/// An IPv6 client picks any address in its /64, so every address of one
/// /64 is one count; an IPv4-mapped address counts as its IPv4 address.
#[test]
fn ipv6_addresses_count_by_their_64() {
    let a = headers(&[("x-forwarded-for", "2001:db8:1:2::1")]);
    let b = headers(&[("x-forwarded-for", "2001:db8:1:2:ffff:ffff:ffff:fffe")]);
    let other = headers(&[("x-forwarded-for", "2001:db8:1:3::1")]);
    let xff = x_forwarded_for();
    assert_eq!(xff.of(&a, &from_peer()), xff.of(&b, &from_peer()));
    assert_ne!(xff.of(&a, &from_peer()), xff.of(&other, &from_peer()));
    let mapped = headers(&[("x-forwarded-for", "::ffff:203.0.113.9")]);
    assert_eq!(xff.of(&mapped, &from_peer()), "203.0.113.9");
}

/// Entries the client wrote before the proxy's are never read, nor is a
/// line of the header the client sent ahead of the proxy's.
#[test]
fn spoofed_leading_entries_are_ignored() {
    let h = headers(&[("x-forwarded-for", "1.1.1.1, 2.2.2.2, 203.0.113.9")]);
    assert_eq!(x_forwarded_for().of(&h, &from_peer()), "203.0.113.9");
    let h = headers(&[
        ("x-forwarded-for", "1.1.1.1"),
        ("x-forwarded-for", "203.0.113.9"),
    ]);
    assert_eq!(x_forwarded_for().of(&h, &from_peer()), "203.0.113.9");
}

/// A missing header, or a last entry that is not an IP address, falls back
/// to the peer; an earlier entry that parses is not used instead.
#[test]
fn an_unparsable_or_missing_header_falls_back_to_the_peer() {
    for value in [
        "",
        "   ",
        "not-an-ip",
        "203.0.113.9, ",
        "203.0.113.9:443",
        "1.1.1.1, unknown",
    ] {
        let h = headers(&[("x-forwarded-for", value)]);
        assert_eq!(x_forwarded_for().of(&h, &from_peer()), PEER, "{value:?}");
    }
    assert_eq!(x_forwarded_for().of(&HeaderMap::new(), &from_peer()), PEER);
    let mut h = HeaderMap::new();
    h.insert(
        "x-forwarded-for",
        HeaderValue::from_bytes(b"203.0.113.9\xff").unwrap(),
    );
    assert_eq!(x_forwarded_for().of(&h, &from_peer()), PEER);
}

/// `SCARAB_CLIENT_IP_HEADER` is unset by default; a header name is taken
/// (case does not matter), and a value that is not a header name refuses
/// to start.
#[test]
fn client_ip_header_is_unset_by_default_and_refuses_an_invalid_name() {
    let url = Some("postgres://localhost/scarab");
    let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
    assert_eq!(c.client_addresses, ClientAddresses::default());
    let c = Config::resolve_from(&cli(url), dev_env(&[("SCARAB_CLIENT_IP_HEADER", "  ")])).unwrap();
    assert_eq!(c.client_addresses, ClientAddresses::default());
    let c = Config::resolve_from(
        &cli(url),
        dev_env(&[("SCARAB_CLIENT_IP_HEADER", "X-Real-IP")]),
    )
    .unwrap();
    assert_eq!(
        c.client_addresses,
        ClientAddresses::from_header(HeaderName::from_static("x-real-ip"))
    );
    for bad in ["X Real IP", "x-real-ip:", "x-forwarded-for,x-real-ip", "é"] {
        let pairs: &'static [(&'static str, &'static str)] =
            Box::leak(Box::new([("SCARAB_CLIENT_IP_HEADER", bad)]));
        let err = Config::resolve_from(&cli(url), dev_env(pairs)).unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidClientIpHeader(_)),
            "{bad}: {err}"
        );
    }
}
