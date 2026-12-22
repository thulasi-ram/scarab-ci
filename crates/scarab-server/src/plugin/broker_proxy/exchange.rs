//! The broker's passthrough route (ADR-0090):
//! `ANY /_scarab/plugin/v1/step-credential/connections/{slot}/{*path}`.
//!
//! A plugin that serves `certificate` cloud identities sends the cloud the
//! request that exchanges its certificate for the cloud's credential here.
//! The broker forwards it to the passthrough connection's destination only
//! when
//!
//! 1. the installation was approved with `provide_step_credentials`, and
//!    `slot` is its registration's exchange connection;
//! 2. the request names an exchange core started for this installation
//!    ([`PLUGIN_EXCHANGE_TOKEN_HEADER`]) that has not expired and has made
//!    fewer than [`MAX_EXCHANGE_CALLS`] calls (each counts, refused or
//!    forwarded); and
//! 3. one of the manifest's exchange rules admits it, with the bindings
//!    resolved for that exchange: the identity's settings and the
//!    certificate core issued ([`match_exchange_request`]).
//!
//! It forwards the request as the plugin signed it: the method, the rule's
//! path, the declared headers (`authorization` included) and the body bytes
//! unchanged, over HTTP/1.1. The plugin authenticates to the broker with
//! [`PLUGIN_BROKER_TOKEN_HEADER`] here, since `Authorization` is the
//! cloud's. No credential is added and none is stored, so the response is
//! read whole (bounded) and returned with its status, the headers every
//! plugin gets and the ones the rule declares
//! ([`declared_response_headers`]). [`CONNECTION_HEADER`] marks it as the
//! cloud's: a refusal of the broker's own never has it. Every call,
//! forwarded or refused, is journaled: destination host and path, rule and
//! status, never a body.
//!
//! The destination is the one an org admin bound: a fixed host, or the
//! manifest's host template, whose one label is a setting of the identity
//! the exchange is for, as frozen when core started it
//! ([`resolve_exchange_destination`]). Nothing the plugin sends is
//! read for it.
//!
//! A successful response is recorded on the exchange before the plugin gets
//! it: that there was one ([`ANSWERED_WITH_SUCCESS`]), and, when it is JSON,
//! the hashes of its long strings ([`CarriedStrings::of_response`]). The
//! credential document the plugin returns may hold no other long string. One
//! that cannot be recorded is a 502 to the plugin, so core never takes a
//! plugin that holds a credential for one that holds none.
//!
//! Any other answer is recorded as the cloud's last refusal: its status, and
//! its error type when the rule names the header that holds one and the value
//! reads as one ([`error_type`]). It is what the Run page says when the
//! exchange gives no credential, so it is what the broker saw, whatever the
//! plugin tells core. A refusal of the broker's own is not recorded.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use base64::Engine;
use tokio::time::Instant;

use scarab_cloud_identity::{
    exchange_token_sha256, CarriedStrings, CloudRefusal, ANSWERED_WITH_SUCCESS,
    MAX_CLOUD_ERROR_TYPE_CHARS, MAX_EXCHANGE_CALLS,
};
use scarab_plugin::{
    match_exchange_request, ExchangeBindings, ExchangeRequestRule, PluginConnection,
    PluginConnectionAuthScheme, DEFAULT_CONNECTION, MAX_EXCHANGE_BODY_BYTES,
    PLUGIN_EXCHANGE_TOKEN_HEADER,
};

use crate::base::text::holds_opaque_run;
use crate::plugin::broker_proxy::destination::resolve_exchange_destination;
use crate::plugin::broker_proxy::journal::Draft;
use crate::plugin::broker_proxy::upstream::{
    declared_response_headers, denied_destination, denied_destination_refusal,
    forwardable_response_headers, upstream_url, UpstreamHttp,
};
use crate::plugin::broker_proxy::{
    suspended, BrokerProxy, ProxyPermit, Refusal, UpstreamResponse, CONNECTION_HEADER,
    RETRY_AFTER_BUSY_SECS, UPSTREAM_HEADERS_TIMEOUT,
};
use crate::plugin::caller::{PluginCaller, BROKER_PREFIX};

/// The largest response the broker hands back to the plugin: a cloud's
/// credential answer is a few KiB.
const MAX_EXCHANGE_RESPONSE_BYTES: usize = 64 * 1024;

/// The route's path, as `broker::router` registers it.
pub fn exchange_route_path() -> String {
    format!("{BROKER_PREFIX}/step-credential/connections/{{slot}}/{{*path}}")
}

/// `…/step-credential/connections/{slot}/{rest}` → (`slot`, `/{rest}`),
/// both exactly as sent: an exchange rule's path is compared byte for byte.
pub(crate) fn split_exchange_path(path: &str) -> Option<(&str, String)> {
    let rest = path.strip_prefix(&format!("{BROKER_PREFIX}/step-credential/connections/"))?;
    let (slot, tail) = rest.split_once('/')?;
    Some((slot, format!("/{tail}")))
}

/// The passthrough route: authenticated with the broker token header,
/// kill-switch-checked and past its connection's door
/// (`broker::authenticate`) before it runs.
pub(crate) async fn forward_exchange(
    Extension(proxy): Extension<Arc<BrokerProxy>>,
    Extension(PluginCaller(installation)): Extension<PluginCaller>,
    Extension(permit): Extension<ProxyPermit>,
    req: Request,
) -> Response {
    let started = Instant::now();
    let started_at = proxy.now_ms().await;
    let Some((slot_raw, raw_path)) = split_exchange_path(req.uri().path()) else {
        return (StatusCode::NOT_FOUND, "no such broker route").into_response();
    };
    let slot_raw = slot_raw.to_string();
    // A passthrough slot holds `default` only (ADR 0097 §8).
    let mut draft = Draft::new(
        &installation.id,
        &slot_raw,
        DEFAULT_CONNECTION,
        req.method().as_str(),
        &raw_path,
        started_at,
        started,
    );
    let refuse = |draft: &Draft, refusal: Refusal| {
        proxy.journal_refusal(draft.refused(refusal.status, refusal.reason));
        refusal.respond()
    };

    let Some(registration) = installation
        .manifest
        .step_credential()
        .filter(|_| installation.manifest.provides_step_credentials())
    else {
        return refuse(
            &draft,
            Refusal::new(
                StatusCode::FORBIDDEN,
                "capability",
                format!(
                    "plugin installation `{}` was not approved to provide step credentials",
                    installation.name
                ),
            ),
        );
    };
    if slot_raw != registration.exchange.connection {
        return refuse(
            &draft,
            Refusal::new(
                StatusCode::NOT_FOUND,
                "unknown slot",
                format!(
                    "connection `{}` is not the exchange connection of plugin installation `{}`",
                    draft.slot, installation.name
                ),
            ),
        );
    }
    let Some(token) = req
        .headers()
        .get(PLUGIN_EXCHANGE_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|t| !t.is_empty())
    else {
        return refuse(
            &draft,
            Refusal::new(
                StatusCode::UNAUTHORIZED,
                "no exchange token",
                format!("an exchange request carries the `{PLUGIN_EXCHANGE_TOKEN_HEADER}` header"),
            ),
        );
    };
    let token_sha256 = exchange_token_sha256(token);
    let exchange = match proxy
        .open_exchange(&token_sha256, &installation.id, started_at)
        .await
    {
        Ok(exchange) => exchange,
        Err(refusal) => return refuse(&draft, refusal),
    };

    let (parts, body) = req.into_parts();
    let body = match axum::body::to_bytes(body, MAX_EXCHANGE_BODY_BYTES).await {
        Ok(body) => body,
        Err(_) => {
            return refuse(
                &draft,
                Refusal::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request body",
                    format!("an exchange request body is at most {MAX_EXCHANGE_BODY_BYTES} bytes"),
                ),
            )
        }
    };
    let mut headers = Vec::with_capacity(parts.headers.len());
    for (name, value) in &parts.headers {
        let Ok(value) = value.to_str() else {
            return refuse(
                &draft,
                Refusal::new(
                    StatusCode::BAD_REQUEST,
                    "header",
                    format!("header `{name}` is not visible ASCII"),
                ),
            );
        };
        headers.push((name.as_str().to_string(), value.to_string()));
    }
    let issued = exchange
        .certificate_der
        .as_deref()
        .map(|der| base64::engine::general_purpose::STANDARD.encode(der));
    let bindings = ExchangeBindings {
        settings: &exchange.settings,
        issued_certificate: issued.as_deref(),
    };
    let matched = match match_exchange_request(
        registration,
        &bindings,
        parts.method.as_str(),
        &raw_path,
        parts.uri.query(),
        &headers,
        &body,
    ) {
        Ok(m) => m,
        Err(refusal) => {
            return refuse(
                &draft,
                Refusal::new(
                    StatusCode::FORBIDDEN,
                    "no exchange rule",
                    refusal.to_string(),
                ),
            )
        }
    };
    draft.note_rule(
        &format!("{}: {}", matched.name, matched.rule.label()),
        &matched.rule.path,
    );

    // Never forward what cannot be journaled.
    let Some(journal_slot) = proxy.reserve_journal() else {
        tracing::error!(installation = %installation.id, slot = %slot_raw,
            "broker: journal queue full; refusing an exchange request it could not journal");
        return Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "journal full",
            "the broker is busy; retry",
        )
        .retry_after(RETRY_AFTER_BUSY_SECS)
        .respond();
    };
    let mut forward = HeaderMap::new();
    for (name, value) in &matched.headers {
        // Both came from a parsed header map, so they convert back.
        let (Ok(name), Ok(mut value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) else {
            continue;
        };
        if name == header::AUTHORIZATION {
            value.set_sensitive(true);
        }
        forward.append(name, value);
    }
    let mut connection = match proxy.exchange_connection(&installation.id, &slot_raw).await {
        Ok(connection) => connection,
        Err(refusal) => {
            journal_slot.send(draft.refused(refusal.status, refusal.reason));
            return refusal.respond();
        }
    };
    // The settings of the exchange's row, not of the request: the plugin
    // never picks its destination.
    match resolve_exchange_destination(registration, &connection.base_url, &exchange.settings) {
        Ok(destination) => {
            draft.note_destination(&destination.authority);
            connection.base_url = destination.base_url;
        }
        Err(why) => {
            let refusal = Refusal::new(
                StatusCode::CONFLICT,
                "no destination",
                format!("connection `{slot_raw}`: {why}"),
            );
            journal_slot.send(draft.refused(refusal.status, refusal.reason));
            return refusal.respond();
        }
    }
    let (status, mut response_headers, response_body) = match proxy
        .send_exchange(
            (&installation.id, &permit),
            &connection,
            matched.rule,
            parts.method,
            forward,
            body.to_vec(),
        )
        .await
    {
        Ok(sent) => sent,
        Err(refusal) => {
            journal_slot.send(draft.refused(refusal.status, refusal.reason));
            return refusal.respond();
        }
    };
    journal_slot.send(draft.head(status));
    proxy.journal_end(draft.end(status, response_body.len() as u64, None));
    // The strings of an error's message are no credentials, so a refusal of
    // the cloud's records nothing.
    if status.is_success() {
        if let Err(refusal) = proxy
            .record_success(&token_sha256, &installation.id, &response_body)
            .await
        {
            return refusal.respond();
        }
    } else {
        let error_type = matched
            .rule
            .error_type_header
            .as_deref()
            .and_then(|name| response_headers.get(name))
            .and_then(|value| error_type(value.to_str().ok()?))
            .filter(|name| !was_sent(name, matched.headers.iter().map(|(_, value)| value), &body));
        let refusal = CloudRefusal {
            status: status.as_u16(),
            error_type,
        };
        proxy
            .record_refusal(&token_sha256, &installation.id, &refusal)
            .await;
    }
    // Last, from the stored row, so nothing the upstream sent stands in for
    // it. A stored name is a DNS-1123 label, so always a valid header value.
    if let Ok(name) = HeaderValue::from_str(&connection.name) {
        response_headers.insert(CONNECTION_HEADER, name);
    }
    tracing::info!(
        installation = %installation.id,
        identity = %exchange.identity_id,
        rule = %matched.name,
        status = status.as_u16(),
        "broker: forwarded a step credential exchange request"
    );
    let mut resp = Response::new(Body::from(response_body));
    *resp.status_mut() = status;
    *resp.headers_mut() = response_headers;
    resp.extensions_mut().insert(UpstreamResponse);
    resp
}

/// The error type in `value`, the response header the matched rule names for
/// it, or `None`: what stands before the first `:`, `;` or `#` (a cloud may
/// add an address there), when that is a letter and then letters, digits,
/// `.` and `_`, at most [`MAX_CLOUD_ERROR_TYPE_CHARS`] in all, and does not
/// look like a key. Everyone who can view the Run reads it.
fn error_type(value: &str) -> Option<String> {
    let name = value.split([':', ';', '#']).next()?.trim();
    let plain = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'));
    (plain && name.len() <= MAX_CLOUD_ERROR_TYPE_CHARS && !holds_opaque_run(name))
        .then(|| name.to_string())
}

/// Whether `name` stands in a header value or the body of the request the
/// plugin sent, in any case. A service that echoes a request header into the
/// response header would otherwise let the plugin write what the Run page
/// shows as the cloud's words.
fn was_sent(
    name: &str,
    header_values: impl IntoIterator<Item = impl AsRef<str>>,
    body: &[u8],
) -> bool {
    let holds = |sent: &[u8]| {
        sent.windows(name.len())
            .any(|part| part.eq_ignore_ascii_case(name.as_bytes()))
    };
    holds(body)
        || header_values
            .into_iter()
            .any(|value| holds(value.as_ref().as_bytes()))
}

impl BrokerProxy {
    /// The open exchange whose token hashes to `token_sha256`, started with
    /// `installation_id` and not expired at `now` (unix ms), with this call
    /// counted, or the refusal.
    async fn open_exchange(
        &self,
        token_sha256: &str,
        installation_id: &str,
        now: i64,
    ) -> Result<scarab_cloud_identity::StepCredentialExchange, Refusal> {
        let Some(exchanges) = self.exchanges.as_deref() else {
            return Err(Refusal::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "no exchange store",
                "broker: no step credential exchange store wired",
            ));
        };
        match exchanges
            .open_exchange(token_sha256, installation_id, now)
            .await
        {
            Ok(Some(exchange)) => Ok(exchange),
            Ok(None) => Err(Refusal::new(
                StatusCode::FORBIDDEN,
                "no open exchange",
                format!(
                    "no open exchange for this token and installation: core starts one per \
                     request, it lasts a minute and takes {MAX_EXCHANGE_CALLS} calls"
                ),
            )),
            Err(e) => {
                tracing::warn!(error = %e, "broker: exchange read failed");
                Err(Refusal::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "store busy",
                    "the broker is busy; retry",
                )
                .retry_after(RETRY_AFTER_BUSY_SECS))
            }
        }
    }

    /// Record on the exchange that the cloud answered a request of it with
    /// success, and the long strings of `body` when it is JSON. The refusal
    /// when it was not recorded: the store failed, or the exchange ended or
    /// expired while the cloud answered. The plugin then gets no body, so
    /// core can trust [`CarriedStrings::any_success`] to say whether the
    /// plugin may hold a credential.
    async fn record_success(
        &self,
        token_sha256: &str,
        installation_id: &str,
        body: &[u8],
    ) -> Result<(), Refusal> {
        let refusal = |what: &str| {
            Refusal::new(
                StatusCode::BAD_GATEWAY,
                "answer not recorded",
                format!("the upstream answered, and {what}; the answer is withheld"),
            )
        };
        let Some(exchanges) = self.exchanges.as_deref() else {
            return Err(refusal("the broker has no exchange store"));
        };
        let mut strings = vec![ANSWERED_WITH_SUCCESS.to_string()];
        if let Ok(json) = serde_json::from_slice::<serde_json::Value>(body) {
            strings.extend(CarriedStrings::of_response(&json));
        }
        let now = self.now_ms().await;
        match exchanges
            .record_exchange_response_strings(token_sha256, installation_id, &strings, now)
            .await
        {
            Ok(true) => Ok(()),
            Ok(false) => {
                tracing::warn!(installation = %installation_id,
                    "broker: the exchange ended before its response was recorded; the plugin \
                     gets no answer");
                Err(refusal("the exchange is over"))
            }
            Err(e) => {
                tracing::warn!(error = %e, installation = %installation_id,
                    "broker: an exchange response was not recorded; the plugin gets no answer");
                Err(refusal("the broker could not record it"))
            }
        }
    }

    /// Record on the exchange that the cloud refused a request of it. The
    /// plugin gets the cloud's answer whether or not this is stored; the Run
    /// page then says less.
    async fn record_refusal(
        &self,
        token_sha256: &str,
        installation_id: &str,
        refusal: &CloudRefusal,
    ) {
        let Some(exchanges) = self.exchanges.as_deref() else {
            return;
        };
        let now = self.now_ms().await;
        if let Err(e) = exchanges
            .record_exchange_refusal(token_sha256, installation_id, refusal, now)
            .await
        {
            tracing::warn!(error = %e, installation = %installation_id,
                "broker: the cloud's refusal was not recorded; the Run page does not show it");
        }
    }

    /// The passthrough connection bound to `slot`, not suspended, as stored:
    /// its `base_url` may be the manifest's host template. Or the refusal.
    async fn exchange_connection(
        &self,
        installation_id: &str,
        slot: &str,
    ) -> Result<PluginConnection, Refusal> {
        match self
            .store
            .connection(installation_id, slot, DEFAULT_CONNECTION)
            .await
        {
            // A passthrough slot holds `default` only (ADR 0097 §8).
            Ok(Some(c)) if c.suspended.is_some() => Err(suspended(slot, &c.name)),
            Ok(Some(c)) if c.auth_scheme == PluginConnectionAuthScheme::None => Ok(c),
            Ok(Some(_)) => Err(Refusal::new(
                StatusCode::CONFLICT,
                "not passthrough",
                format!("connection `{slot}` is bound with a credential; bind it as passthrough"),
            )),
            Ok(None) => Err(Refusal::new(
                StatusCode::CONFLICT,
                "not bound",
                format!(
                    "connection `{slot}` is not bound: an org admin has not set its destination"
                ),
            )),
            Err(e) => {
                tracing::warn!(error = %e, "broker: connection read failed");
                Err(Refusal::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "store busy",
                    "the broker is busy; retry",
                )
                .retry_after(RETRY_AFTER_BUSY_SECS))
            }
        }
    }

    /// Send the request `rule` admits to `connection`, whose `base_url` is
    /// the resolved destination, and read the response whole — or why not.
    /// The connection's in-flight permit, when the door gave none, is taken
    /// first and held while the response is read.
    async fn send_exchange(
        &self,
        (installation_id, permit): (&str, &ProxyPermit),
        connection: &PluginConnection,
        rule: &ExchangeRequestRule,
        method: axum::http::Method,
        headers: HeaderMap,
        body: Vec<u8>,
    ) -> Result<(StatusCode, HeaderMap, Vec<u8>), Refusal> {
        let slot = connection.slot.as_str();
        let _admitted = self.admit(permit, installation_id, connection)?;
        let url = upstream_url(connection, &rule.path, None).map_err(|e| {
            Refusal::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "destination",
                format!("broker: {e}"),
            )
        })?;
        self.check_ip_destination(installation_id, slot, &url)?;
        let client = self
            .client(connection.ca_pem.as_deref(), UpstreamHttp::Http1Only)
            .map_err(|e| {
                Refusal::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "client",
                    format!("broker: upstream client for connection `{slot}`: {e}"),
                )
            })?;
        let unreachable = |e: &reqwest::Error| {
            if denied_destination(e) {
                return denied_destination_refusal(slot);
            }
            tracing::warn!(installation = %installation_id, slot, error = %e,
            "broker: exchange request failed");
            Refusal::new(
                StatusCode::BAD_GATEWAY,
                "upstream unreachable",
                format!("connection `{slot}`: the upstream could not be reached"),
            )
        };
        let timeout = || {
            Refusal::new(
                StatusCode::GATEWAY_TIMEOUT,
                "upstream timeout",
                format!(
                    "connection `{slot}`: the upstream did not answer within {}s",
                    UPSTREAM_HEADERS_TIMEOUT.as_secs()
                ),
            )
        };
        let read = async {
            let mut resp = client
                .request(method, url)
                .headers(headers)
                .body(body)
                .send()
                .await
                .map_err(|e| unreachable(&e))?;
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let mut response_headers = forwardable_response_headers(resp.headers(), &[]);
            response_headers.remove(header::CONTENT_LENGTH);
            declared_response_headers(
                resp.headers(),
                &rule.response_headers,
                &mut response_headers,
            );
            let mut out = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(|e| unreachable(&e))? {
                if out.len() + chunk.len() > MAX_EXCHANGE_RESPONSE_BYTES {
                    return Err(Refusal::new(
                        StatusCode::BAD_GATEWAY,
                        "response too large",
                        format!(
                            "connection `{slot}`: the upstream answered with more than \
                         {MAX_EXCHANGE_RESPONSE_BYTES} bytes"
                        ),
                    ));
                }
                out.extend_from_slice(&chunk);
            }
            Ok((status, response_headers, out))
        };
        tokio::time::timeout(UPSTREAM_HEADERS_TIMEOUT, read)
            .await
            .map_err(|_| timeout())?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: an address, a sentence, markup or a key from a cloud's header
    /// on the Run page.
    #[test]
    fn an_error_type_is_one_plain_name() {
        let longest = format!("A{}", ".b".repeat(31));
        for (value, kept) in [
            ("AccessDeniedException", Some("AccessDeniedException")),
            ("Client.Access_Denied2", Some("Client.Access_Denied2")),
            (
                "ValidationException:http://internal.vendor.example/doc/",
                Some("ValidationException"),
            ),
            ("Throttled; retry=5", Some("Throttled")),
            ("Throttled#7", Some("Throttled")),
            (longest.as_str(), Some(longest.as_str())),
            (&format!("{longest}.b"), None),
            ("", None),
            (":AccessDenied", None),
            ("7Denied", None),
            ("_Denied", None),
            ("Access Denied", None),
            ("Access-Denied", None),
            ("<b>Denied</b>", None),
            ("Accès", None),
            // 32 letters and digits in a row.
            ("Abcdefgh1jkLmn0pqrstuvwxyzabcdef", None),
        ] {
            assert_eq!(error_type(value).as_deref(), kept, "{value:?}");
        }
    }

    /// Mutations killed: looking at the headers or at the body only; an
    /// echo in another case let through; every type dropped.
    #[test]
    fn a_type_the_plugin_sent_is_an_echo() {
        let headers = ["application/json", "id=Chosen.By_plugin;v=1"];
        let body = br#"{"note":"InTheBody"}"#;
        for (name, echo) in [
            ("Chosen.By_plugin", true),
            ("chosen.by_PLUGIN", true),
            ("InTheBody", true),
            ("AccessDeniedException", false),
        ] {
            assert_eq!(was_sent(name, headers, body), echo, "{name}");
        }
    }

    #[test]
    fn the_slot_and_path_are_split_raw() {
        assert_eq!(
            split_exchange_path(&format!(
                "{BROKER_PREFIX}/step-credential/connections/sessions/a%2Fb/c"
            )),
            Some(("sessions", "/a%2Fb/c".to_string()))
        );
        assert_eq!(
            split_exchange_path(&format!("{BROKER_PREFIX}/connections/sessions/x")),
            None
        );
    }
}
