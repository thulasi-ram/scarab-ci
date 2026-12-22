//! Where a request goes: the upstream client pinned to the bound destination,
//! the upstream URL built from the binding and the matched path, and the
//! header allowlists both ways.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use axum::http::header::{self, HeaderMap, HeaderName};
use axum::http::StatusCode;

use scarab_plugin::PluginConnection;

use crate::plugin::caller::BROKER_PREFIX;

use crate::plugin::broker_proxy::{
    Refusal, REQUEST_HEADERS, RESPONSE_HEADERS, UPSTREAM_CONNECT_TIMEOUT,
};

/// An upstream client for one connection: no redirects (a 3xx goes back to
/// the Plugin, so the credential is never sent where the admin did not bind
/// it), no environment proxy (the destination is exactly the bound one), and
/// — with a CA — that CA as the ONLY trust anchor. There is no skip-verify.
/// Also what the admin API uses to check a CA before binding it.
pub(crate) fn upstream_client(ca_pem: Option<&str>) -> Result<reqwest::Client, String> {
    upstream_client_with(
        ca_pem,
        LoopbackUpstreams::default(),
        UpstreamHttp::Negotiated,
    )
}

/// Which upstreams on loopback the broker connects to: none, but in a test
/// whose fake upstream listens there. A host name can stand for a port of
/// 127.0.0.1 and for no other address, and only while loopback is allowed
/// at all.
#[derive(Debug, Clone, Default)]
pub(crate) struct LoopbackUpstreams {
    allowed: bool,
    ports: Arc<BTreeMap<String, u16>>,
}

impl LoopbackUpstreams {
    pub(crate) fn new(allowed: bool, ports: BTreeMap<String, u16>) -> Self {
        Self {
            allowed,
            ports: Arc::new(ports),
        }
    }

    /// May the broker connect to `ip` ([`upstream_address_allowed`])?
    pub(super) fn admits(&self, ip: IpAddr) -> bool {
        upstream_address_allowed(ip, self.allowed)
    }

    /// Where the test's upstream for `host` listens. `None` whenever
    /// loopback is not allowed.
    fn stand_in(&self, host: &str) -> Option<SocketAddr> {
        let port = self.ports.get(host).filter(|_| self.allowed)?;
        Some(SocketAddr::from((Ipv4Addr::LOCALHOST, *port)))
    }
}

/// Which HTTP versions an upstream client speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UpstreamHttp {
    /// What TLS negotiates: the read proxy's.
    Negotiated,
    /// HTTP/1.1 only: a step credential exchange's. The plugin signs the
    /// request, its `host` header included, and HTTP/2 sends no such header
    /// (the host travels as `:authority`).
    Http1Only,
}

/// [`upstream_client`], resolving through [`UpstreamResolver`]: it connects
/// only to the addresses it resolved, and never to a link-local address
/// (or to loopback, unless `loopback` allows it).
pub(super) fn upstream_client_with(
    ca_pem: Option<&str>,
    loopback: LoopbackUpstreams,
    http: UpstreamHttp,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(UPSTREAM_CONNECT_TIMEOUT)
        .dns_resolver(UpstreamResolver { loopback });
    if http == UpstreamHttp::Http1Only {
        builder = builder.http1_only();
    }
    if let Some(pem) = ca_pem {
        let certs = reqwest::Certificate::from_pem_bundle(pem.as_bytes())
            .map_err(|e| format!("the CA is not PEM certificates: {e}"))?;
        if certs.is_empty() {
            return Err("the CA holds no PEM certificate".into());
        }
        builder = builder.tls_certs_only(certs);
    }
    builder
        .build()
        .map_err(|e| format!("cannot build a TLS client with this CA: {e}"))
}

/// AWS's instance metadata service on IPv6 (an address in the private
/// fd00::/8 range, so not caught by the link-local rule).
const AWS_METADATA_V6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

/// May the broker connect to `ip`? Never to link-local (169.254.0.0/16 and
/// fe80::/10, where cloud metadata services answer), the unspecified,
/// broadcast or multicast addresses, or AWS's IPv6 metadata address; to
/// loopback only when `loopback_allowed`. Private ranges are allowed: the
/// upstream is usually in the same cluster. An IPv6 address that carries an
/// IPv4 address a translator would reach (IPv4-mapped `::ffff:0:0/96`, the
/// NAT64 prefixes `64:ff9b::/96` and `64:ff9b:1::/48`, the IPv4 address in
/// the last 32 bits) is judged as that IPv4 address; the deprecated
/// IPv4-compatible `::/96` is refused outright.
fn upstream_address_allowed(ip: IpAddr, loopback_allowed: bool) -> bool {
    let ip = match ip {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let last32 = || std::net::Ipv4Addr::from(((s[6] as u32) << 16) | s[7] as u32);
            if let Some(v4) = v6.to_ipv4_mapped() {
                IpAddr::V4(v4)
            } else if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] || s[..3] == [0x64, 0xff9b, 1] {
                IpAddr::V4(last32())
            } else if s[..6] == [0; 6] && !v6.is_loopback() && !v6.is_unspecified() {
                return false;
            } else {
                ip
            }
        }
        v4 => v4,
    };
    match ip {
        IpAddr::V4(v4) => {
            !(v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || (v4.is_loopback() && !loopback_allowed))
        }
        IpAddr::V6(v6) => {
            !((v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6 == AWS_METADATA_V6
                || (v6.is_loopback() && !loopback_allowed))
        }
    }
}

/// A destination the broker will not connect to.
#[derive(Debug)]
struct DeniedDestination(String);

impl std::fmt::Display for DeniedDestination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is or resolves only to addresses the broker does not connect to \
             (link-local, loopback or metadata)",
            self.0
        )
    }
}

impl std::error::Error for DeniedDestination {}

/// Resolves a bound host once for each new connection, and hands the
/// connector only the addresses [`upstream_address_allowed`] accepts, so
/// the address checked is the address connected to: no second lookup a
/// DNS answer could change in between.
#[derive(Debug, Clone)]
struct UpstreamResolver {
    loopback: LoopbackUpstreams,
}

impl reqwest::dns::Resolve for UpstreamResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        if let Some(addr) = self.loopback.stand_in(name.as_str()) {
            return Box::pin(async move { Ok(Box::new(std::iter::once(addr)) as _) });
        }
        let loopback = self.loopback.clone();
        let host = name.as_str().to_string();
        Box::pin(async move {
            let kept: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|a| loopback.admits(a.ip()))
                .collect();
            if kept.is_empty() {
                return Err(Box::new(DeniedDestination(host)) as _);
            }
            Ok(Box::new(kept.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Did `e` come from a [`DeniedDestination`]?
pub(super) fn denied_destination(e: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(s) = source {
        if s.is::<DeniedDestination>() {
            return true;
        }
        source = s.source();
    }
    false
}

pub(super) fn denied_destination_refusal(slot: &str) -> Refusal {
    Refusal::new(
        StatusCode::BAD_GATEWAY,
        "destination denied",
        format!(
            "connection `{slot}`: its destination is or resolves only to addresses the broker \
             does not connect to"
        ),
    )
}

/// What a read-proxy path names: the slot, the connection in it, and the
/// path after them.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct BrokerTarget<'a> {
    pub(super) slot: &'a str,
    /// The connection's name as sent: `default` on the short route.
    pub(super) connection: &'a str,
    /// Whether the path named the connection (the long route). The short
    /// route reaches `default` only, and keeps its 409 when that is unbound.
    pub(super) named: bool,
    /// `/{rest}`, as sent.
    pub(super) path: String,
}

/// `…/connections/{slot}/{rest}` → (`slot`, `default`, `/{rest}`), and
/// `…/slots/{slot}/connections/{name}/{rest}` → (`slot`, `name`,
/// `/{rest}`) (ADR 0097 §6). Every segment stays exactly as sent
/// (percent-encoded): Axum's `Path` would decode them, the matcher must see
/// the raw text to refuse `%2F` and friends, and a name is compared raw, so
/// `%71a` never reaches `qa`. The two prefixes differ in their first
/// segment, so no path reads as both, and the manifest never changes how a
/// path is read. `None` for anything else, an empty slot or name included.
pub(super) fn split_broker_path(path: &str) -> Option<BrokerTarget<'_>> {
    let rest = path.strip_prefix(BROKER_PREFIX)?;
    if let Some(rest) = rest.strip_prefix("/connections/") {
        let (slot, tail) = rest.split_once('/')?;
        return (!slot.is_empty()).then(|| BrokerTarget {
            slot,
            connection: scarab_plugin::DEFAULT_CONNECTION,
            named: false,
            path: format!("/{tail}"),
        });
    }
    let rest = rest.strip_prefix("/slots/")?;
    let (slot, rest) = rest.split_once('/')?;
    let rest = rest.strip_prefix("connections/")?;
    let (connection, tail) = rest.split_once('/')?;
    (!slot.is_empty() && !connection.is_empty()).then(|| BrokerTarget {
        slot,
        connection,
        named: true,
        path: format!("/{tail}"),
    })
}

/// The header names a `Connection` header marks hop-by-hop: dropped even if
/// allowlisted, since they describe one hop, never the message.
fn connection_listed(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

/// The Plugin's headers that travel upstream: [`REQUEST_HEADERS`] only.
/// Everything else — its `Authorization` (the bound credential replaces
/// it), `Cookie`, `Host`, forwarding metadata, and any header an upstream
/// might honour to change the method, path or identity — stays behind.
pub(super) fn forwardable_request_headers(headers: &HeaderMap) -> HeaderMap {
    let listed = connection_listed(headers);
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let n = name.as_str();
        if REQUEST_HEADERS.contains(&n) && !listed.iter().any(|l| l == n) {
            out.append(name.clone(), value.clone());
        }
    }
    out
}

/// The upstream's headers that travel back: [`RESPONSE_HEADERS`] only, and
/// none whose value holds the credential (an upstream that echoes it).
pub(super) fn forwardable_response_headers(headers: &HeaderMap, credential: &[u8]) -> HeaderMap {
    let listed = connection_listed(headers);
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let n = name.as_str();
        if !RESPONSE_HEADERS.contains(&n) || listed.iter().any(|l| l == n) {
            continue;
        }
        if contains(value.as_bytes(), credential) {
            tracing::warn!(
                header = n,
                "broker: an upstream header echoed the credential; dropped"
            );
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// The longest value of a declared response header that travels back, in
/// bytes.
const MAX_DECLARED_HEADER_BYTES: usize = 256;

/// Add to `out` the upstream's `declared` headers, the ones the matched
/// exchange rule asks for, that [`forwardable_response_headers`] did not
/// pass: the first value of each, when it is 1 to
/// [`MAX_DECLARED_HEADER_BYTES`] bytes of printable ASCII and no
/// `Connection` header lists its name.
///
/// A value is not recorded as a string the exchange carried: a document
/// that holds one of 16 bytes or more is refused, so a header is never a
/// source of a credential.
pub(super) fn declared_response_headers(
    headers: &HeaderMap,
    declared: &[String],
    out: &mut HeaderMap,
) {
    let listed = connection_listed(headers);
    for name in declared {
        let Some((name, value)) = HeaderName::from_bytes(name.as_bytes())
            .ok()
            .and_then(|n| headers.get(&n).map(|v| (n, v)))
        else {
            continue;
        };
        if out.contains_key(&name) {
            continue;
        }
        let bytes = value.as_bytes();
        let plain = (1..=MAX_DECLARED_HEADER_BYTES).contains(&bytes.len())
            && bytes.iter().all(|b| (0x20..=0x7e).contains(b));
        if !plain || listed.iter().any(|l| l == name.as_str()) {
            tracing::debug!(
                header = name.as_str(),
                "broker: a declared response header was not passed back: it is hop-by-hop, \
                 empty, too long or not printable ASCII"
            );
            continue;
        }
        out.insert(name, value.clone());
    }
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Does the request carry (or announce) a body?
pub(super) fn has_body(headers: &HeaderMap) -> bool {
    headers.contains_key(header::TRANSFER_ENCODING)
        || headers
            .get(header::CONTENT_LENGTH)
            .is_some_and(|v| v.to_str().map_or(true, |s| s.trim() != "0"))
}

/// The upstream URL: the bound base, then the matched path and query, both
/// already re-encoded canonically by the matcher. Checked to still be the
/// bound origin under the bound path — the matcher's canonical encoding
/// already guarantees it; this makes the core property hold even if that
/// ever regressed.
pub(super) fn upstream_url(
    connection: &PluginConnection,
    upstream_path: &str,
    query: Option<&str>,
) -> Result<reqwest::Url, String> {
    let base = reqwest::Url::parse(&connection.base_url)
        .map_err(|e| format!("bound base URL unreadable: {e}"))?;
    let mut url = reqwest::Url::parse(&format!("{}{upstream_path}", connection.base_url))
        .map_err(|e| format!("upstream URL unreadable: {e}"))?;
    let prefix = base.path().trim_end_matches('/');
    if url.origin() != base.origin() || !url.path().starts_with(&format!("{prefix}/")) {
        return Err(format!(
            "upstream URL {url} left the bound destination {}",
            connection.base_url
        ));
    }
    url.set_query(query);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use axum::http::header::{self, HeaderMap, HeaderValue};

    use scarab_plugin::PluginConnection;

    use crate::plugin::caller::BROKER_PREFIX;

    use super::*;
    use scarab_plugin::PluginConnectionAuthScheme;

    /// git-bug 4711823 (4): which addresses the broker connects to.
    #[test]
    fn the_broker_never_connects_to_link_local_or_loopback() {
        let cases: [(&str, bool); 21] = [
            ("169.254.169.254", false), // cloud metadata
            ("169.254.0.1", false),
            ("fe80::1", false),
            ("febf::1", false),
            ("::ffff:169.254.169.254", false),
            ("fd00:ec2::254", false), // AWS metadata over IPv6
            ("0.0.0.0", false),
            ("::", false),
            ("255.255.255.255", false),
            ("224.0.0.1", false),
            ("127.0.0.1", false),
            ("::1", false),
            ("::ffff:127.0.0.1", false),
            ("10.0.0.5", true), // in-cluster upstreams are private
            ("192.168.1.10", true),
            ("fd12:3456::1", true),
            ("64:ff9b::a9fe:a9fe", false),   // NAT64 → 169.254.169.254
            ("64:ff9b:1::a9fe:a9fe", false), // local-use NAT64 prefix
            ("::a9fe:a9fe", false),          // IPv4-compatible (deprecated)
            ("::10.0.0.5", false),
            ("64:ff9b::a00:5", true), // NAT64 → 10.0.0.5
        ];
        for (ip, allowed) in cases {
            assert_eq!(
                upstream_address_allowed(ip.parse().unwrap(), false),
                allowed,
                "{ip}"
            );
        }
        assert!(upstream_address_allowed("127.0.0.1".parse().unwrap(), true));
        assert!(upstream_address_allowed("8.8.8.8".parse().unwrap(), false));
        assert!(!upstream_address_allowed(
            "169.254.169.254".parse().unwrap(),
            true
        ));
    }

    /// A test's stand-in ports cannot open loopback on a server: they are
    /// read only while loopback is allowed, a new [`AppState`] has neither,
    /// and a stand-in is a port of 127.0.0.1. `localhost` resolves without a
    /// DNS server, to loopback alone.
    ///
    /// Kills: a resolver that reads the ports first.
    ///
    /// [`AppState`]: crate::AppState
    #[tokio::test]
    async fn stand_in_ports_do_nothing_unless_loopback_is_allowed() {
        use reqwest::dns::Resolve;
        let ports = BTreeMap::from([("localhost".to_string(), 4443)]);
        let resolve = |allowed| {
            let loopback = LoopbackUpstreams::new(allowed, ports.clone());
            UpstreamResolver { loopback }.resolve("localhost".parse().unwrap())
        };
        let Err(refused) = resolve(false).await else {
            panic!("loopback was resolved on a server that does not allow it");
        };
        assert!(refused.is::<DeniedDestination>(), "{refused}");
        let allowed: Vec<SocketAddr> = resolve(true).await.unwrap().collect();
        assert_eq!(allowed, ["127.0.0.1:4443".parse().unwrap()]);

        let db = Arc::new(scarab_testkit::InMemoryDb::new());
        let objects = Arc::new(scarab_testkit::InMemoryObjectStore::new());
        let state = crate::AppState::new(
            db.clone(),
            Arc::new(scarab_testkit::FakeClock::new(0)),
            Arc::new(crate::LogService::new(objects, db)),
        );
        assert!(!state.broker_upstream_loopback_allowed);
        assert!(state.broker_upstream_loopback_ports.is_empty());
    }

    fn bound(base_url: &str) -> PluginConnection {
        PluginConnection {
            installation_id: "0000000001".into(),
            slot: "argocd".into(),
            name: "default".into(),
            base_url: base_url.into(),
            auth_scheme: PluginConnectionAuthScheme::Bearer,
            credential_ref: "pc-x".into(),
            ca_pem: None,
            updated_by: "amy".into(),
            updated_at: 1,
            suspended: None,
        }
    }

    #[test]
    fn the_upstream_url_is_the_bound_base_plus_the_matched_path() {
        let url = upstream_url(
            &bound("https://argo.acme.test/argo"),
            "/api/v1/applications",
            Some("projects=prod&selector=a%3Db"),
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://argo.acme.test/argo/api/v1/applications?projects=prod&selector=a%3Db"
        );
        let url = upstream_url(&bound("http://127.0.0.1:9"), "/api/version", None).unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:9/api/version");
    }

    #[test]
    fn a_path_that_would_leave_the_bound_destination_is_refused() {
        // The matcher never produces these; the check holds even if it did.
        for path in ["/../../etc", "@evil.test/x", "/%2e%2e/x"] {
            assert!(
                upstream_url(&bound("https://argo.acme.test/argo"), path, None).is_err(),
                "{path}"
            );
        }
    }

    #[test]
    fn only_allowlisted_request_headers_go_upstream() {
        let mut h = HeaderMap::new();
        for (name, value) in [
            ("authorization", "Bearer sa-token"),
            ("host", "evil.test"),
            ("cookie", "session=1"),
            ("connection", "keep-alive, accept-language"),
            ("accept-language", "en"),
            ("proxy-authorization", "Basic x"),
            ("x-forwarded-host", "evil.test"),
            // headers an upstream may honour to change what a GET does
            ("x-http-method-override", "DELETE"),
            ("x-http-method", "DELETE"),
            ("x-method-override", "DELETE"),
            ("x-original-url", "/api/v1/session"),
            ("x-rewrite-url", "/api/v1/session"),
            ("grpc-metadata-token", "another-identity"),
            ("grpc-metadata-grpcgateway-cookie", "argocd.token=x"),
            ("impersonate-user", "admin"),
            ("impersonate-group", "system:masters"),
            ("range", "bytes=0-1"),
            ("cache-control", "no-cache"),
            ("accept", "application/json"),
            ("accept-encoding", "gzip"),
            ("if-none-match", "\"v1\""),
            ("if-modified-since", "Tue, 20 Oct 2026 00:00:00 GMT"),
            ("user-agent", "scarab-plugin-argocd"),
        ] {
            h.append(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        let out = forwardable_request_headers(&h);
        let names: Vec<&str> = out.keys().map(HeaderName::as_str).collect();
        // `accept-language` is allowlisted, but this request's `Connection`
        // marked it hop-by-hop. `accept-encoding` is not: a compressed body
        // could not be read for the credential.
        assert_eq!(
            names,
            vec!["accept", "if-none-match", "if-modified-since", "user-agent"]
        );
    }

    #[test]
    fn only_allowlisted_response_headers_come_back_and_never_the_credential() {
        let mut h = HeaderMap::new();
        for (name, value) in [
            ("set-cookie", "argocd.token=x"),
            ("transfer-encoding", "chunked"),
            ("content-type", "application/json"),
            ("location", "https://argo.internal/elsewhere"),
            ("www-authenticate", "Bearer realm=\"argo.internal\""),
            ("x-session-token", "fresh-session"),
            ("etag", "\"argo-api-token-s3cr3t\""),
            ("retry-after", "3"),
        ] {
            h.append(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        let out = forwardable_response_headers(&h, b"argo-api-token-s3cr3t");
        let names: Vec<&str> = out.keys().map(HeaderName::as_str).collect();
        assert_eq!(names, vec!["content-type", "retry-after"]);
    }

    #[test]
    fn a_body_is_recognised_by_its_framing() {
        let mut h = HeaderMap::new();
        assert!(!has_body(&h));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        assert!(!has_body(&h));
        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("3"));
        assert!(has_body(&h));
        let mut h = HeaderMap::new();
        h.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        assert!(has_body(&h));
    }

    /// [`split_broker_path`] of `BROKER_PREFIX` + `p`, owned: (slot,
    /// connection, named, path).
    fn split(p: &str) -> Option<(String, String, bool, String)> {
        let path = format!("{BROKER_PREFIX}{p}");
        split_broker_path(&path).map(|t| {
            (
                t.slot.to_string(),
                t.connection.to_string(),
                t.named,
                t.path,
            )
        })
    }

    fn owned(
        slot: &str,
        connection: &str,
        named: bool,
        path: &str,
    ) -> (String, String, bool, String) {
        (slot.into(), connection.into(), named, path.into())
    }

    #[test]
    fn the_slot_and_path_are_split_raw() {
        assert_eq!(
            split("/connections/argocd/api/v1/applications/a%2Fb"),
            Some(owned(
                "argocd",
                "default",
                false,
                "/api/v1/applications/a%2Fb"
            ))
        );
        assert_eq!(split("/connections/argocd"), None);
        assert_eq!(split("/connections//api"), None);
    }

    /// The long route names the connection, raw: `%71a` is not `qa`, and an
    /// empty name is no route at all.
    #[test]
    fn the_named_route_splits_slot_name_and_path_raw() {
        assert_eq!(
            split("/slots/argocd/connections/qa/api/version"),
            Some(owned("argocd", "qa", true, "/api/version"))
        );
        assert_eq!(
            split("/slots/argocd/connections/%71a/api").map(|t| t.1),
            Some("%71a".to_string())
        );
        assert_eq!(split("/slots/argocd/connections//api"), None);
        assert_eq!(split("/slots//connections/qa/api"), None);
        assert_eq!(split("/slots/argocd/connections/qa"), None);
        assert_eq!(split("/slots/argocd/qa/api"), None);
        assert_eq!(split("/step-credential/connections/sessions/x"), None);
    }

    #[test]
    fn a_ca_that_is_not_pem_is_refused() {
        assert!(upstream_client(Some("not a certificate")).is_err());
        assert!(upstream_client(None).is_ok());
    }
}
