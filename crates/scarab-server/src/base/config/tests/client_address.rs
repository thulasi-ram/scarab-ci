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

/// `X-Forwarded-For`, read on connections from 10.0.0.0/8.
fn x_forwarded_for() -> ClientAddresses {
    ClientAddresses::from_header(HeaderName::from_static("x-forwarded-for"), ["10.0.0.0/8"])
        .unwrap()
}

fn from_peer_at(peer: &str) -> Extensions {
    let mut e = Extensions::new();
    e.insert(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
    e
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
    let real_ip =
        ClientAddresses::from_header(HeaderName::from_static("x-real-ip"), ["10.0.0.7"]).unwrap();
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
        "203.0.113.9:",
        "[203.0.113.9",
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

/// A port and IPv6 brackets around the entry are stripped.
#[test]
fn a_port_and_brackets_are_stripped() {
    for (value, want) in [
        ("203.0.113.9:5678", "203.0.113.9"),
        ("198.51.100.1, 203.0.113.9:443", "203.0.113.9"),
        ("[2001:db8:1:2::1]:443", "2001:db8:1:2::/64"),
        ("[2001:db8:1:2::1]", "2001:db8:1:2::/64"),
    ] {
        let h = headers(&[("x-forwarded-for", value)]);
        assert_eq!(x_forwarded_for().of(&h, &from_peer()), want, "{value:?}");
    }
}

/// The header is read only on a connection from a trusted proxy range:
/// anything else that reaches the server (a step Pod) counts as its own
/// address, whatever it writes. An IPv4 proxy seen as an IPv4-mapped IPv6
/// peer (a dual-stack listener) is still in its IPv4 range.
#[test]
fn the_header_is_read_only_from_a_trusted_proxy() {
    let h = headers(&[("x-forwarded-for", "203.0.113.9")]);
    let xff = x_forwarded_for();
    assert_eq!(xff.of(&h, &from_peer_at("10.200.0.1:40000")), "203.0.113.9");
    assert_eq!(
        xff.of(&h, &from_peer_at("[::ffff:10.0.0.7]:40000")),
        "203.0.113.9"
    );
    assert_eq!(
        xff.of(&h, &from_peer_at("192.168.1.5:40000")),
        "192.168.1.5"
    );
    assert_eq!(xff.of(&h, &from_peer_at("11.0.0.1:40000")), "11.0.0.1");
    // No peer: nothing is trusted, so the header is not read.
    assert_eq!(xff.of(&h, &Extensions::new()), "unknown");

    let v6 =
        ClientAddresses::from_header(HeaderName::from_static("x-real-ip"), ["2001:db8:aa::/48"])
            .unwrap();
    let h = headers(&[("x-real-ip", "203.0.113.9")]);
    assert_eq!(
        v6.of(&h, &from_peer_at("[2001:db8:aa:1::5]:443")),
        "203.0.113.9"
    );
    assert_eq!(
        v6.of(&h, &from_peer_at("[2001:db8:ab::5]:443")),
        "2001:db8:ab:0::/64"
    );
    for bad in [
        "10.0.0.0/33",
        "10.0.0.0/",
        "10.0.0.0/+8",
        "not-a-range",
        "::/129",
    ] {
        assert!(
            ClientAddresses::from_header(HeaderName::from_static("x-real-ip"), [bad]).is_none(),
            "{bad}"
        );
    }
}

/// `SCARAB_CLIENT_IP_HEADER` is unset by default; a header name is taken
/// (case does not matter) with `SCARAB_TRUSTED_PROXIES`, and a value that
/// is not a header name, a header without trusted proxies, or a range that
/// is not CIDR refuses to start.
#[test]
fn client_ip_header_is_unset_by_default_and_refuses_an_invalid_name() {
    let url = Some("postgres://localhost/scarab");
    let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
    assert_eq!(c.client_addresses, ClientAddresses::default());
    let c = Config::resolve_from(&cli(url), dev_env(&[("SCARAB_CLIENT_IP_HEADER", "  ")])).unwrap();
    assert_eq!(c.client_addresses, ClientAddresses::default());
    let c = Config::resolve_from(
        &cli(url),
        dev_env(&[
            ("SCARAB_CLIENT_IP_HEADER", "X-Real-IP"),
            ("SCARAB_TRUSTED_PROXIES", " 10.42.0.0/16, ,192.168.0.9 "),
        ]),
    )
    .unwrap();
    assert_eq!(
        c.client_addresses,
        ClientAddresses::from_header(
            HeaderName::from_static("x-real-ip"),
            ["10.42.0.0/16", "192.168.0.9"]
        )
        .unwrap()
    );
    // A header with no trusted proxy refuses to start.
    for proxies in [None, Some(""), Some(" , ")] {
        let mut pairs = vec![("SCARAB_CLIENT_IP_HEADER", "X-Real-IP")];
        pairs.extend(proxies.map(|p| ("SCARAB_TRUSTED_PROXIES", p)));
        let pairs: &'static [(&'static str, &'static str)] = Box::leak(pairs.into_boxed_slice());
        let err = Config::resolve_from(&cli(url), dev_env(pairs)).unwrap_err();
        assert!(
            matches!(err, ConfigError::ClientIpHeaderWithoutTrustedProxies),
            "{proxies:?}: {err}"
        );
    }
    // A range that is not CIDR refuses to start.
    let err = Config::resolve_from(
        &cli(url),
        dev_env(&[
            ("SCARAB_CLIENT_IP_HEADER", "X-Real-IP"),
            ("SCARAB_TRUSTED_PROXIES", "10.42.0.0/16, 10.0.0.0/40"),
        ]),
    )
    .unwrap_err();
    assert!(
        matches!(err, ConfigError::InvalidTrustedProxy(ref r) if r == "10.0.0.0/40"),
        "{err}"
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

/// Kills: an address written down by an install that asked for none; a switch
/// that is taken for off without a word; no warning where a proxy's address may be
/// kept for everybody's, or one on every start; a notice that would be a script or a
/// page anybody on the way can change; the value, which can hold a password, in
/// the message.
#[test]
fn an_address_is_recorded_only_when_asked_and_a_notice_is_https() {
    let read = |vars: &[(&'static str, &'static str)]| {
        let vars: &'static [(&'static str, &'static str)] = Box::leak(vars.to_vec().into());
        Config::resolve_from(&cli(Some("postgres://localhost/scarab")), dev_env(vars))
    };
    let recorded = |vars: &[(&'static str, &'static str)]| {
        let c = read(vars).unwrap();
        c.client_addresses
            .to_record(&HeaderMap::new(), &from_peer())
    };
    const KEEP: &str = "SCARAB_AUDIT_CLIENT_ADDRESS";
    assert_eq!(recorded(&[]), None);
    assert_eq!(recorded(&[(KEEP, "false")]), None);
    assert_eq!(recorded(&[(KEEP, "true")]).as_deref(), Some(PEER));
    for bad in ["full", "1", "on"] {
        let err = read(&[(KEEP, bad)]).unwrap_err();
        assert_eq!(err, ConfigError::InvalidAuditClientAddress(bad.into()));
    }
    const HEADER: [(&str, &str); 2] = [
        ("SCARAB_CLIENT_IP_HEADER", "X-Real-IP"),
        ("SCARAB_TRUSTED_PROXIES", "192.0.2.16/28"),
    ];
    for (vars, warns) in [
        (vec![], false),
        (vec![(KEEP, "true")], true),
        (vec![(KEEP, "true"), HEADER[0], HEADER[1]], false),
    ] {
        let c = read(&vars).unwrap();
        assert_eq!(c.client_addresses.warning().is_some(), warns, "{vars:?}");
    }

    const NOTICE: &str = "SCARAB_PRIVACY_NOTICE_URL";
    assert_eq!(read(&[(NOTICE, " ")]).unwrap().privacy_notice_url, None);
    let good = "https://acme.example/privacy?lang=de";
    let c = read(&[(NOTICE, good)]).unwrap();
    assert_eq!(c.privacy_notice_url.as_deref(), Some(good));
    for bad in [
        "http://acme.example/privacy",
        "javascript:alert(1)",
        "acme.example/privacy",
        "https://amy:hunter2@acme.example/privacy",
    ] {
        let err = read(&[(NOTICE, bad)]).unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidPrivacyNoticeUrl(_)),
            "{bad}: {err}"
        );
        assert!(!err.to_string().contains(bad), "{err}");
    }
}
