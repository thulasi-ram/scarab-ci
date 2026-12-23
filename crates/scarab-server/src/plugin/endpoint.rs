//! The endpoint extension point (ADR-0086 §1, §2): core forwards an
//! authenticated outside request to the Plugin that registered the endpoint,
//! and returns its answer.
//!
//! `POST /v1/orgs/{org}/plugin-installations/{id}/endpoints/<path>`, where
//! `<path>` is one the installation's approved manifest registers. The same
//! endpoint is served at `POST /v1/plugins/{org}/{label}` when an org admin
//! pointed that address at it (ADR-0102). For each request core:
//!
//! 0. answers 404 while the OAuth authorization server is off: no token for
//!    an endpoint can exist then;
//! 1. refuses a body over [`MAX_ENDPOINT_REQUEST_BYTES`] (the route's body
//!    limit stops a larger one before it is read), one that is not
//!    `application/json`, and one with a `Content-Encoding`;
//! 2. authenticates the caller's `oauth` PrincipalToken, presented as a
//!    Bearer: live, scoped to this org, its audience equal byte for byte to
//!    the URL asked for
//!    ([`EndpointResource::url`](crate::plugin::endpoint_address::EndpointResource::url)),
//!    built from the path alone, and its grant for the installation and
//!    endpoint that URL leads to now. Nothing about the address or the
//!    installation is read before a token that names the URL is found, so a
//!    caller without one learns nothing about them. A cookie is never
//!    read, and an issued token is refused. A refusal answers 401 with
//!    `WWW-Authenticate` naming the protected resource metadata (RFC 9728);
//! 3. reads the installation by its id: it must be of this org and register
//!    the endpoint (else 404), and be enabled, not held by the runtime, and
//!    of a publisher the operator lists now
//!    ([`crate::plugin::policy::check_trusted_service`]); a killed, held or
//!    delisted installation answers 503, since it may run again;
//! 4. counts the request against the caller's and the installation's limits
//!    ([`PluginEndpointLimits`]), held until the request ends;
//! 5. parses the body itself, refusing duplicate keys, and matches every
//!    element (a list is checked element by element) to exactly one of the
//!    registration's operations; no match, or two, refuses the request;
//! 6. mints a DelegatedCallerHandle for the matched operations
//!    ([`crate::plugin::api::mint_delegated_caller_handle`]), heartbeats it
//!    every [`HANDLE_HEARTBEAT_INTERVAL`] while the request is open, and
//!    deletes it when the request ends, however it ends;
//! 7. POSTs **its own re-serialised JSON** to the installation's endpoint
//!    Service at `/<path>`, with the handle and a request id, and no header
//!    of the caller's: never the caller's token;
//! 8. passes the Plugin's answer back as data: a 2xx or 4xx status, a JSON
//!    body of at most [`MAX_ENDPOINT_RESPONSE_BYTES`] (or none), and
//!    headers core sets, none of the Plugin's. Any other answer is a 502.
//!
//! The upstream address is built from the installation id and the plugin
//! namespace; no part of it comes from the request, so the endpoint cannot
//! reach any other Service. Redirects are not followed. GET (a stream from
//! server to client) is not served.
//!
//! **Limits are counted per server replica**: with N replicas a caller can
//! make up to N times [`CALLER_REQUESTS_PER_MINUTE`] requests a minute.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use scarab_plugin::{PluginEndpointJsonCheck, PluginEndpointRegistration};

use crate::base::oauth::percent_encode;

/// The most request windows kept at once: past it, a request that needs a
/// new client-address window is refused (see `admit_all`).
const MAX_LIVE_WINDOWS: usize = 200_000;

/// The largest request body the endpoint takes.
pub const MAX_ENDPOINT_REQUEST_BYTES: usize = 1024 * 1024;
/// The largest answer a Plugin may give.
pub const MAX_ENDPOINT_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// How long a Plugin has to connect and to answer.
pub const ENDPOINT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const ENDPOINT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// How often an open request's handle is heartbeated: well inside the 60 s
/// the handle's contract asks for.
pub const HANDLE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

/// Requests one caller may make to one installation's endpoints, per minute
/// and at once, on one replica.
pub const CALLER_REQUESTS_PER_MINUTE: u32 = 60;
pub const CALLER_CONCURRENT_REQUESTS: u32 = 4;
/// Requests one installation's endpoints take, per minute and at once, on
/// one replica.
pub const INSTALLATION_REQUESTS_PER_MINUTE: u32 = 600;
pub const INSTALLATION_CONCURRENT_REQUESTS: u32 = 16;

/// The URL of the endpoint's protected resource metadata (RFC 9728): the
/// well-known prefix inserted before the endpoint's path. Each segment is
/// percent-encoded: this goes into a quoted header value, and a request may
/// hold anything in its path.
pub fn protected_resource_metadata_url(
    public_url: &str,
    org: &str,
    installation_id: &str,
    path: &str,
) -> String {
    let path: Vec<String> = path.split('/').map(percent_encode).collect();
    format!(
        "{}/.well-known/oauth-protected-resource/v1/orgs/{}/plugin-installations/{}/endpoints/{}",
        public_url.trim_end_matches('/'),
        percent_encode(org),
        percent_encode(installation_id),
        path.join("/")
    )
}

// ---------------------------------------------------------------------------
// The body: JSON without duplicate keys, matched to declared operations
// ---------------------------------------------------------------------------

/// JSON parsed with every object's keys checked for duplicates: the rules
/// are evaluated on this parse, and what the Plugin gets is its
/// re-serialisation, so core and the Plugin never read different values.
struct StrictJson(Value);

impl<'de> Deserialize<'de> for StrictJson {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrictJsonVisitor).map(StrictJson)
    }
}

struct StrictJsonVisitor;

impl<'de> Visitor<'de> for StrictJsonVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(Value::Bool(v))
    }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(Value::from(v))
    }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("a number JSON cannot hold"))
    }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_string()))
    }
    fn visit_string<E>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut out = Vec::new();
        while let Some(StrictJson(v)) = seq.next_element::<StrictJson>()? {
            out.push(v);
        }
        Ok(Value::Array(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if out.contains_key(&key) {
                return Err(A::Error::custom(format!(
                    "the key `{}` appears twice in one object",
                    key.escape_debug()
                )));
            }
            let StrictJson(v) = map.next_value::<StrictJson>()?;
            out.insert(key, v);
        }
        Ok(Value::Object(out))
    }
}

/// `bytes` as JSON, refused when any object repeats a key.
pub fn parse_json_without_duplicate_keys(bytes: &[u8]) -> Result<Value, String> {
    serde_json::from_slice::<StrictJson>(bytes)
        .map(|StrictJson(v)| v)
        .map_err(|e| e.to_string())
}

/// The operations of `registration` the body asks for, as
/// `<path>/<operation>`, each once: every element of a list body (or the
/// body itself) must match exactly one operation. `equals` compares JSON
/// strings only. Only POST requests reach here.
pub fn matched_endpoint_operations(
    registration: &PluginEndpointRegistration,
    body: &Value,
) -> Result<Vec<String>, String> {
    let elements: Vec<&Value> = match body {
        Value::Array(items) if items.is_empty() => {
            return Err("an empty list asks for nothing".into())
        }
        Value::Array(items) => items.iter().collect(),
        one => vec![one],
    };
    let mut names: Vec<String> = Vec::new();
    for (index, element) in elements.iter().enumerate() {
        let matching: Vec<&String> = registration
            .operations
            .iter()
            .filter(|(_, op)| {
                op.request_rule.method == "POST"
                    && op.request_rule.json.iter().all(|(pointer, check)| {
                        match (check, element.pointer(pointer)) {
                            (PluginEndpointJsonCheck::Equals(want), Some(Value::String(got))) => {
                                got == want
                            }
                            (PluginEndpointJsonCheck::Equals(_), _) => false,
                            (PluginEndpointJsonCheck::Presence(_), found) => found.is_some(),
                        }
                    })
            })
            .map(|(name, _)| name)
            .collect();
        match matching.as_slice() {
            [one] => {
                let name = format!("{}/{one}", registration.path);
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            [] => {
                return Err(format!(
                    "element {index} of the request matches no operation the endpoint declares"
                ))
            }
            _ => {
                return Err(format!(
                    "element {index} of the request matches more than one operation"
                ))
            }
        }
    }
    names.sort();
    Ok(names)
}

// ---------------------------------------------------------------------------
// Limits, per replica
// ---------------------------------------------------------------------------

/// One key's minute window and in-flight count.
#[derive(Debug)]
struct EndpointWindow {
    started: Instant,
    count: u32,
    in_flight: u32,
}

/// The plugin request limits on this replica: a minute window and an
/// in-flight count per key. The endpoint counts per caller per installation
/// and per installation ([`PluginEndpointLimits::admit`]); a frame counts
/// under its own keys ([`PluginEndpointLimits::admit_all`]).
#[derive(Debug, Default)]
pub struct PluginEndpointLimits {
    windows: Mutex<HashMap<String, EndpointWindow>>,
    /// When idle windows were last forgotten: at most once a second, so a
    /// large map is not scanned on every request.
    pruned_at: Mutex<Option<Instant>>,
}

/// One limit a request is counted against: its key, how many requests a
/// minute and at once, and what a refusal says.
pub(crate) struct RequestLimit {
    key: String,
    per_minute: u32,
    concurrent: u32,
    refusal: &'static str,
    /// Keyed by a client address, which a caller can pick a new one of for
    /// each request: a new window of it is refused past
    /// [`MAX_LIVE_WINDOWS`]. Other keys (a session, an installation, a
    /// signed-in caller) need a credential or an install to make, so they
    /// are never refused by the ceiling.
    by_address: bool,
}

impl RequestLimit {
    /// A limit keyed by something a caller cannot make up per request.
    pub(crate) fn new(
        key: String,
        per_minute: u32,
        concurrent: u32,
        refusal: &'static str,
    ) -> Self {
        Self {
            key,
            per_minute,
            concurrent,
            refusal,
            by_address: false,
        }
    }

    /// A limit keyed by a client address.
    pub(crate) fn by_address(
        key: String,
        per_minute: u32,
        concurrent: u32,
        refusal: &'static str,
    ) -> Self {
        Self {
            by_address: true,
            ..Self::new(key, per_minute, concurrent, refusal)
        }
    }
}

/// One admitted request; its in-flight counts drop with it.
pub(crate) struct EndpointAdmission {
    limits: Arc<PluginEndpointLimits>,
    keys: Vec<String>,
    /// When it was counted: [`EndpointAdmission::refund`] takes the count
    /// back only from the window that holds it.
    counted_at: Instant,
}

impl EndpointAdmission {
    /// Take back this request's count in each of its windows still holding
    /// it (a window started again since has not counted it), as if it had
    /// not been made; its in-flight counts drop with it.
    pub(crate) fn refund(self) {
        let mut windows = self
            .limits
            .windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for key in &self.keys {
            if let Some(w) = windows.get_mut(key) {
                if w.started <= self.counted_at {
                    w.count = w.count.saturating_sub(1);
                }
            }
        }
    }
}

impl Drop for EndpointAdmission {
    fn drop(&mut self) {
        let mut windows = self
            .limits
            .windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for key in &self.keys {
            if let Some(w) = windows.get_mut(key) {
                w.in_flight = w.in_flight.saturating_sub(1);
            }
        }
    }
}

impl PluginEndpointLimits {
    /// Admit one request of `caller` to `installation_id`'s endpoint, or say
    /// which limit refused it.
    pub(crate) fn admit(
        self: &Arc<Self>,
        installation_id: &str,
        caller: &str,
        now: Instant,
    ) -> Result<EndpointAdmission, &'static str> {
        self.admit_all(
            &[
                RequestLimit::new(
                    format!("installation:{installation_id}"),
                    INSTALLATION_REQUESTS_PER_MINUTE,
                    INSTALLATION_CONCURRENT_REQUESTS,
                    "the plugin's endpoint is at its request limit",
                ),
                RequestLimit::new(
                    format!("caller:{installation_id}:{caller}"),
                    CALLER_REQUESTS_PER_MINUTE,
                    CALLER_CONCURRENT_REQUESTS,
                    "you are at your request limit for this plugin's endpoint",
                ),
            ],
            now,
        )
    }

    /// Admit one request counted against every limit of `limits`, or say
    /// which refused it. Every limit is checked before any is counted.
    pub(crate) fn admit_all(
        self: &Arc<Self>,
        limits: &[RequestLimit],
        now: Instant,
    ) -> Result<EndpointAdmission, &'static str> {
        let mut windows = self
            .windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Forget idle windows once the map is large, at most once a second,
        // so callers who stop calling do not keep memory.
        if windows.len() > 10_000 {
            let mut pruned_at = self
                .pruned_at
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if pruned_at.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(1)) {
                *pruned_at = Some(now);
                windows.retain(|_, w| {
                    w.in_flight > 0 || now.duration_since(w.started) < Duration::from_secs(60)
                });
            }
        }
        // Past this many live windows a request that needs a new
        // client-address window is refused, so callers inventing addresses
        // cannot grow the map without bound within one minute. Windows of
        // other keys are still made.
        if windows.len() >= MAX_LIVE_WINDOWS
            && limits
                .iter()
                .any(|l| l.by_address && !windows.contains_key(&l.key))
        {
            return Err("too many callers at once on this server: try again in a minute");
        }
        for limit in limits {
            if let Some(w) = windows.get_mut(&limit.key) {
                if now.duration_since(w.started) >= Duration::from_secs(60) {
                    w.started = now;
                    w.count = 0;
                }
                if w.count >= limit.per_minute || w.in_flight >= limit.concurrent {
                    return Err(limit.refusal);
                }
            }
        }
        for limit in limits {
            let w = windows.entry(limit.key.clone()).or_insert(EndpointWindow {
                started: now,
                count: 0,
                in_flight: 0,
            });
            w.count += 1;
            w.in_flight += 1;
        }
        Ok(EndpointAdmission {
            limits: Arc::clone(self),
            keys: limits.iter().map(|l| l.key.clone()).collect(),
            counted_at: now,
        })
    }

    /// How many windows this replica keeps.
    #[cfg(test)]
    pub(crate) fn live_windows(&self) -> usize {
        self.windows
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registration() -> PluginEndpointRegistration {
        serde_json::from_value(serde_json::json!({
            "path": "mcp",
            "operations": {
                "initialize": {
                    "match": { "method": "POST", "json": { "/method": "initialize" } },
                    "may": []
                },
                "get_step_logs": {
                    "match": { "method": "POST", "json": {
                        "/method": "tools/call", "/params/name": "get_step_logs"
                    } },
                    "may": ["run.read", "step.logs.read"]
                },
                "reply": {
                    "match": { "method": "POST", "json": { "/result": { "exists": true } } },
                    "may": []
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn a_duplicate_key_is_refused_at_any_depth() {
        assert!(parse_json_without_duplicate_keys(br#"{"a":1,"a":2}"#).is_err());
        assert!(parse_json_without_duplicate_keys(br#"{"a":{"b":1,"b":1}}"#).is_err());
        assert!(parse_json_without_duplicate_keys(br#"[{"a":1},{"a":1}]"#).is_ok());
        assert!(parse_json_without_duplicate_keys(b"not json").is_err());
    }

    #[test]
    fn each_element_matches_exactly_one_operation() {
        let r = registration();
        let m = |v: Value| matched_endpoint_operations(&r, &v);
        assert_eq!(
            m(serde_json::json!({ "method": "initialize" })).unwrap(),
            vec!["mcp/initialize".to_string()]
        );
        assert_eq!(
            m(serde_json::json!({ "method": "tools/call", "params": { "name": "get_step_logs" } }))
                .unwrap(),
            vec!["mcp/get_step_logs".to_string()]
        );
        // `equals` compares strings only.
        assert!(m(serde_json::json!({ "method": ["initialize"] })).is_err());
        assert!(m(serde_json::json!({ "method": "tools/list" })).is_err());
        assert!(m(serde_json::json!([])).is_err());
        // A list: every element must match; the names come once each.
        assert_eq!(
            m(serde_json::json!([{ "method": "initialize" }, { "method": "initialize" }])).unwrap(),
            vec!["mcp/initialize".to_string()]
        );
        assert!(m(serde_json::json!([{ "method": "initialize" }, { "method": "x" }])).is_err());
        // Matching two operations at once is refused.
        assert!(m(serde_json::json!({ "method": "initialize", "result": 1 })).is_err());
    }

    #[test]
    fn the_caller_limit_holds_and_frees_with_the_request() {
        let limits = Arc::new(PluginEndpointLimits::default());
        let now = Instant::now();
        let held: Vec<_> = (0..CALLER_CONCURRENT_REQUESTS)
            .map(|_| limits.admit("i1", "alice", now).unwrap())
            .collect();
        assert!(limits.admit("i1", "alice", now).is_err());
        assert!(limits.admit("i1", "bob", now).is_ok());
        drop(held);
        assert!(limits.admit("i1", "alice", now).is_ok());
    }

    #[test]
    fn past_the_window_ceiling_only_new_address_windows_are_refused() {
        let limits = Arc::new(PluginEndpointLimits::default());
        let now = Instant::now();
        let one = |key: String| [RequestLimit::by_address(key, 600, 32, "limit")];
        for n in 0..MAX_LIVE_WINDOWS {
            drop(limits.admit_all(&one(format!("addr:{n}")), now).unwrap());
        }
        // A new address is refused within the minute; a known one still
        // counts.
        assert!(limits.admit_all(&one("addr:new".into()), now).is_err());
        assert!(limits.admit_all(&one("addr:7".into()), now).is_ok());
        // A session or an installation is never refused by the ceiling,
        // alone or with a known address.
        let session = || RequestLimit::new("session:new".into(), 120, 8, "limit");
        let installation = || RequestLimit::new("installation:new".into(), 1200, 32, "limit");
        assert!(limits.admit_all(&[session(), installation()], now).is_ok());
        assert!(limits
            .admit_all(
                &[
                    RequestLimit::by_address("addr:7".into(), 600, 32, "limit"),
                    RequestLimit::new("session:other".into(), 120, 8, "limit"),
                ],
                now
            )
            .is_ok());
        assert!(limits.admit("i1", "a-caller-not-seen-yet", now).is_ok());
        // A minute on, idle windows are forgotten and new keys are admitted.
        let later = now + Duration::from_secs(61);
        assert!(limits.admit_all(&one("addr:new".into()), later).is_ok());
    }

    #[test]
    fn a_refund_takes_back_the_count_of_its_own_window_only() {
        let limits = Arc::new(PluginEndpointLimits::default());
        let now = Instant::now();
        let limit = || {
            [RequestLimit::by_address(
                "refused:a".into(),
                2,
                u32::MAX,
                "limit",
            )]
        };
        // Two reservations spend the minute; a third is refused until one
        // is refunded.
        let first = limits.admit_all(&limit(), now).unwrap();
        let second = limits.admit_all(&limit(), now).unwrap();
        assert_eq!(limits.admit_all(&limit(), now).err(), Some("limit"));
        first.refund();
        let third = limits.admit_all(&limit(), now).unwrap();
        assert!(limits.admit_all(&limit(), now).is_err());
        // A refund after the window started again takes nothing back from
        // the new one.
        let later = now + Duration::from_secs(61);
        drop(limits.admit_all(&limit(), later).unwrap());
        second.refund();
        assert!(limits.admit_all(&limit(), later).is_ok());
        assert!(limits.admit_all(&limit(), later).is_err());
        drop(third);
    }
}
