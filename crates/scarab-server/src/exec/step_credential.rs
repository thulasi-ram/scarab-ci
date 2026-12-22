//! Step credentials (ADR-0090): asking the plugin that serves a
//! `certificate` cloud identity for a Step's credential.
//!
//! 1. At a Step's launch and at each refresh, [`StepCredentialExchanger`]
//!    starts an exchange (a [`StepCredentialExchange`] row, single use, about
//!    a minute) and asks the plugin for the Step's credential: `POST
//!    /step-credential` on its endpoint port, with the exchange token, the
//!    identity's id and name and its settings, and, when the plugin's
//!    manifest declares a host template, the host the broker will send the
//!    exchange's requests to, which the plugin's signature covers.
//! 2. The plugin makes a key and sends core a CSR on the broker
//!    ([`crate::api::plugin::step_credential`], `POST
//!    /_scarab/plugin/v1/step-credential/sign`): core checks
//!    the token, signs a leaf for the CSR's key (the subject is core's, never
//!    the CSR's), records it on the exchange and returns it with its issuer.
//! 3. The plugin sends the cloud its signed request through the broker's
//!    passthrough route, which forwards only what the manifest's exchange
//!    rules admit ([`crate::plugin::broker_proxy`]).
//! 4. The plugin answers step 1 with the credential document and its
//!    expiry, which core checks ([`StepCredentialExchanger::exchange`]) and
//!    ends the exchange. The document must be a JSON object, and every
//!    string in it of 16 bytes or more must be one a successful passthrough
//!    response of the exchange carried, so a plugin cannot return a credential it got for another
//!    identity. A plugin that has none answers another status and
//!    `{"error": …}`, its reason in words ([`PluginWords`]).
//!
//! The plugin's words are text from code an org admin installed, for
//! whoever reads why a Step has no credential, so they are read as if the
//! plugin lies:
//!
//! - It publishes the credential it just got: no words are kept once the
//!   cloud answered any request of the exchange with success, which the
//!   broker records, not the plugin ([`Reason::CloudAnswered`]).
//! - It publishes an earlier credential or its private key: nothing here
//!   stops that. Dropping text with a long opaque run ([`holds_opaque_run`])
//!   catches a plugin that quotes a key by accident; one that means to only
//!   has to break the key up or write it in other letters. What is left is
//!   that the text is bounded, visible and under the plugin's name, and that
//!   it goes to the server's log only.
//! - It misleads, forges another line or hides text: the words are one
//!   bounded line inside quotation marks, after core's own words and the
//!   plugin's name, with no quotation mark, backtick, control, bidi or
//!   zero-width character in it ([`ExchangeFailure::sentence`]).
//!
//! No other text of the plugin's leaves this module: an answer core cannot
//! read or accept is described in core's words and numbers, never quoted
//! (a JSON error quotes the field or value it stopped at).
//!
//! The exchange is a Postgres row rather than a token core signs, because
//! the plugin's calls may land on any replica, the token signs once (a
//! conditional update decides which of two racing calls wins), and the
//! broker needs the certificate core issued to match the plugin's request
//! against.

use std::sync::Arc;

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use base64::Engine;

use scarab_cloud_identity::signing::CredentialStep;
use scarab_cloud_identity::{
    exchange_token_sha256, CarriedStrings, CloudIdentity, StepCredentialExchange,
    StepCredentialExchangeStore, STEP_CREDENTIAL_EXCHANGE_TTL_MS,
};
use scarab_engine::Clock;
use scarab_engine::MIN_DOCUMENT_STRING_BYTES;
use scarab_plugin::{
    InstallationState, PluginConnectionAuthScheme, PluginInstallation, PluginStore,
    StepCredentialAnswer, StepCredentialIdentity, StepCredentialRefusal, StepCredentialRequest,
    STEP_CREDENTIAL_PATH,
};

use crate::base::text::is_invisible;
use crate::plugin::broker_proxy::resolve_exchange_destination;
use crate::plugin::upstream::PluginUpstream;

/// The largest credential document core accepts, decoded.
pub const MAX_CREDENTIAL_DOCUMENT_BYTES: usize = 16 * 1024;

/// The furthest in the future a credential document may expire: a document
/// that lives longer than a day's Step is not one core refreshes. The
/// document stays in its unit's redaction set this long whatever expiry
/// the plugin reports ([`scarab_engine::MountedValue::redacted_until`]).
pub const MAX_CREDENTIAL_LIFETIME_SECS: i64 = scarab_engine::MAX_CREDENTIAL_DOCUMENT_LIFETIME_SECS;

/// How long a refresh waits for a plugin's answer to `/step-credential`.
/// A launch waits as long as the plugin client allows (a minute); a
/// refresh runs beside other Attempts' refreshes
/// ([`crate::identity_refresh`]) and is retried a minute later, so a plugin
/// that does not answer is given up on sooner. A plugin's exchange is a CSR
/// signed on the broker and one or two calls to its cloud.
pub const REFRESH_EXCHANGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

/// The largest answer core reads from a plugin's `/step-credential`: the
/// document base64-encoded, and room for the JSON around it.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// An installation that serves `certificate` identities now.
#[derive(Clone)]
pub(crate) struct ServingPlugin {
    pub installation: PluginInstallation,
    /// What the connection its exchange uses is bound to: a fixed
    /// destination, or the manifest's host template.
    pub exchange_base_url: String,
}

/// The installation of `org` named `plugin` when it serves `certificate`
/// identities now (`Ok(Ok)`), or why not (`Ok(Err)`, naming the plugin):
/// installed, and nothing [`withheld`] names. A store failure is the outer
/// `Err`. Run creation and every launch and refresh ask it.
pub(crate) async fn serving(
    plugins: &dyn PluginStore,
    org: &str,
    plugin: &str,
) -> Result<Result<ServingPlugin, String>, String> {
    let store_err = |e: scarab_plugin::PluginStoreError| format!("plugin store: {e}");
    let Some(installation) = plugins.installation(org, plugin).await.map_err(store_err)? else {
        return Ok(Err(format!(
            "plugin `{plugin}` is not installed in the org"
        )));
    };
    Ok(
        match exchange_binding(plugins, &installation)
            .await
            .map_err(store_err)?
        {
            Ok(exchange_base_url) => Ok(ServingPlugin {
                installation,
                exchange_base_url,
            }),
            Err(why) => Err(why.message(plugin)),
        },
    )
}

/// Why an installed plugin serves no `certificate` identity now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Withheld {
    /// An org admin killed it.
    Killed,
    /// The plugin runtime holds it.
    Held,
    /// It was not approved with `provide_step_credentials`, or its manifest
    /// has no `step_credential` registration.
    NotApproved,
    /// The connection slot its exchange uses is bound with a credential, so
    /// the broker would sign the plugin's requests to the cloud.
    ConnectionHasCredential { slot: String },
    /// The connection slot its exchange uses is not bound, so the broker has
    /// nowhere to forward the plugin's requests to the cloud.
    ConnectionUnbound { slot: String },
    /// The connection slot its exchange uses is bound to a host template the
    /// manifest no longer declares, since an upgrade, so the broker refuses
    /// the plugin's requests to the cloud.
    ConnectionHostChanged { slot: String },
}

impl Withheld {
    /// What a person is told, naming the installation `plugin`.
    pub(crate) fn message(&self, plugin: &str) -> String {
        match self {
            Self::Killed => format!("plugin `{plugin}` is killed"),
            Self::Held => format!("plugin `{plugin}` is held by the plugin runtime"),
            Self::NotApproved => {
                format!("plugin `{plugin}` was not approved to provide step credentials")
            }
            Self::ConnectionHasCredential { slot } => format!(
                "plugin `{plugin}`'s connection `{slot}` is bound with a credential; an org \
                 admin must bind it as passthrough"
            ),
            Self::ConnectionUnbound { slot } => format!(
                "plugin `{plugin}`'s connection `{slot}` is not bound: an org admin has not set \
                 where its exchange requests go"
            ),
            Self::ConnectionHostChanged { slot } => format!(
                "the host plugin `{plugin}` declares for its connection `{slot}` changed since \
                 it was bound; an org admin must bind the connection again"
            ),
        }
    }
}

/// Why `installation` serves no `certificate` identity now, `None` when it
/// serves them ([`exchange_binding`]).
pub(crate) async fn withheld(
    plugins: &dyn PluginStore,
    installation: &PluginInstallation,
) -> Result<Option<Withheld>, scarab_plugin::PluginStoreError> {
    Ok(exchange_binding(plugins, installation).await?.err())
}

/// What the connection `installation`'s exchange uses is bound to, when it
/// serves `certificate` identities now, or why it does not. It serves them
/// when it is enabled (not killed), not held by the plugin runtime,
/// approved with `provide_step_credentials` and a `step_credential`
/// registration, and with the connection its exchange uses bound as
/// passthrough, to a fixed host or to the host template its manifest
/// declares now, so the broker forwards the plugin's requests to the cloud.
/// The one rule Run creation, launches, refreshes and the plugins an
/// identity can name all read.
async fn exchange_binding(
    plugins: &dyn PluginStore,
    installation: &PluginInstallation,
) -> Result<Result<String, Withheld>, scarab_plugin::PluginStoreError> {
    if installation.state == InstallationState::Killed {
        return Ok(Err(Withheld::Killed));
    }
    if installation.held_by_the_runtime() {
        return Ok(Err(Withheld::Held));
    }
    let Some(registration) = installation
        .manifest
        .step_credential()
        .filter(|_| installation.manifest.provides_step_credentials())
    else {
        return Ok(Err(Withheld::NotApproved));
    };
    let slot = &registration.exchange.connection;
    // A passthrough slot holds `default` only (ADR 0097 §8).
    let bound = plugins
        .connection(&installation.id, slot, scarab_plugin::DEFAULT_CONNECTION)
        .await?;
    Ok(match bound {
        Some(c) if c.auth_scheme != PluginConnectionAuthScheme::None => {
            Err(Withheld::ConnectionHasCredential { slot: slot.clone() })
        }
        Some(c) if !registration.exchange.admits_base_url(&c.base_url) => {
            Err(Withheld::ConnectionHostChanged { slot: slot.clone() })
        }
        Some(c) => Ok(c.base_url),
        None => Err(Withheld::ConnectionUnbound { slot: slot.clone() }),
    })
}

/// A credential document a plugin returned for one Step.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ExchangedCredential {
    pub document: Vec<u8>,
    /// Unix seconds.
    pub expires_at: i64,
}

/// Why an exchange gave no credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExchangeFailure {
    /// Core's own account, for the server's log and the launch failure. It
    /// may name the plugin's address inside the cluster, and never quotes
    /// what the plugin answered.
    pub detail: String,
    reason: Reason,
}

/// What the plugin gave as its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Reason {
    /// Its words, cleaned.
    Said(PluginWords),
    /// Nothing core can show: it said nothing, its words were refused, core
    /// never asked it, or core cannot tell whether the cloud answered.
    None,
    /// The cloud answered a request of the exchange with success, so the
    /// plugin may hold a live credential and its words could carry it. They
    /// are dropped.
    CloudAnswered,
}

/// A failure of core's own, with no words of the plugin's.
impl From<String> for ExchangeFailure {
    fn from(detail: String) -> Self {
        Self {
            detail,
            reason: Reason::None,
        }
    }
}

impl ExchangeFailure {
    /// The failure as a person is told it, naming the installation `plugin`.
    /// It leaves [`Self::detail`] out.
    pub(crate) fn sentence(&self, plugin: &str) -> String {
        match &self.reason {
            Reason::Said(words) => {
                format!(
                    "plugin `{plugin}` gave no credential and says: \"{}\"",
                    words.0
                )
            }
            Reason::None => {
                format!("plugin `{plugin}` gave no credential and no reason that can be shown")
            }
            Reason::CloudAnswered => format!(
                "the cloud answered, and plugin `{plugin}` gave no credential; a server operator \
                 finds the reason in the plugin's log"
            ),
        }
    }

    /// The failure once core knows what the broker recorded of the exchange:
    /// `carried`, or `None` when that cannot be read. The plugin's words stay
    /// only when the cloud answered none of its requests with success.
    fn after(mut self, carried: Option<&CarriedStrings>) -> Self {
        self.reason = match carried {
            Some(c) if c.any_success() => Reason::CloudAnswered,
            Some(_) => self.reason,
            None => Reason::None,
        };
        self
    }
}

/// The most of a plugin's words core keeps, before the `…` that marks a cut.
const MAX_PLUGIN_WORDS_CHARS: usize = 300;
const MAX_PLUGIN_WORDS_BYTES: usize = 600;

/// The longest run of characters a plugin's words may hold before they are
/// taken for a key or a token ([`holds_opaque_run`]).
const MAX_OPAQUE_RUN_CHARS: usize = 31;

/// A plugin's own reason for giving no credential, cleaned: one line of at
/// most [`MAX_PLUGIN_WORDS_CHARS`] characters that a person can read inside
/// quotation marks. [`PluginWords::of`] is the only way to make one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginWords(String);

impl PluginWords {
    /// `raw` cleaned, or `None` when it is empty, holds `exchange_token` or
    /// holds a run that looks like a credential. The whole of `raw` is
    /// checked, before anything is cut, and again once its invisible
    /// characters are gone, since one may split a key.
    fn of(raw: &str, exchange_token: &str) -> Option<Self> {
        let refused = |text: &str| text.contains(exchange_token) || holds_opaque_run(text);
        if refused(raw) {
            return None;
        }
        let visible: String = raw
            .chars()
            .filter(|c| c.is_whitespace() || !is_invisible(*c))
            .collect();
        let line = visible.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() || refused(&line) {
            return None;
        }
        let line = line.replace(['"', '`'], "'");
        let end = line
            .char_indices()
            .take(MAX_PLUGIN_WORDS_CHARS)
            .map(|(at, c)| at + c.len_utf8())
            .take_while(|end| *end <= MAX_PLUGIN_WORDS_BYTES)
            .last()
            .unwrap_or(0);
        Some(Self(if end == line.len() {
            line
        } else {
            format!("{}…", &line[..end])
        }))
    }
}

/// Does `text` hold a run longer than [`MAX_OPAQUE_RUN_CHARS`] that looks
/// like a key or a token? A filter for accidents, such as an error message
/// that quotes the request it is about. It is no defence against a plugin
/// that wants a secret read: a dot or a space every 31 characters, or letters
/// that are not ASCII, get one through.
///
/// A run of `[A-Za-z0-9+=]` looks like one. A run of `[A-Za-z0-9+/=_-]`
/// (base64 and base64url) does when it mixes upper case, lower case and
/// digits. Some harmless text does too, such as a long role and session name,
/// and is dropped.
fn holds_opaque_run(text: &str) -> bool {
    let long_run = |of: fn(char) -> bool, opaque: fn(&str) -> bool| {
        text.split(|c| !of(c))
            .any(|run| run.len() > MAX_OPAQUE_RUN_CHARS && opaque(run))
    };
    long_run(
        |c| c.is_ascii_alphanumeric() || matches!(c, '+' | '='),
        |_| true,
    ) || long_run(
        |c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-'),
        |run| {
            run.bytes().any(|b| b.is_ascii_uppercase())
                && run.bytes().any(|b| b.is_ascii_lowercase())
                && run.bytes().any(|b| b.is_ascii_digit())
        },
    )
}

/// Core's side of an exchange: asks a plugin for a Step's credential.
pub struct StepCredentialExchanger {
    plugins: Arc<dyn PluginStore>,
    exchanges: Arc<dyn StepCredentialExchangeStore>,
    upstream: PluginUpstream,
    clock: Arc<dyn Clock>,
}

impl StepCredentialExchanger {
    /// Reach installations through their Services in `namespace`, the
    /// plugin namespace.
    pub fn new(
        plugins: Arc<dyn PluginStore>,
        exchanges: Arc<dyn StepCredentialExchangeStore>,
        namespace: impl Into<String>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            plugins,
            exchanges,
            upstream: PluginUpstream::new(None, namespace),
            clock,
        }
    }

    /// Reach every installation at `base` instead of its Service (tests).
    pub fn with_upstream_override(mut self, base: impl Into<String>) -> Self {
        self.upstream = PluginUpstream::new(Some(base.into()), "unused");
        self
    }

    /// The installation of `org` named `plugin` when it serves `certificate`
    /// identities now ([`serving`]).
    pub(crate) async fn serving(
        &self,
        org: &str,
        plugin: &str,
    ) -> Result<Result<ServingPlugin, String>, String> {
        serving(self.plugins.as_ref(), org, plugin).await
    }

    /// One exchange for `identity` and `step` with `plugin`: start
    /// it, ask the plugin (waiting at most `answer_within` when it is
    /// given), end it, and check the answer. `Err` says why there is no
    /// credential.
    pub(crate) async fn exchange(
        &self,
        plugin: &ServingPlugin,
        identity: &CloudIdentity,
        step: &CredentialStep,
        answer_within: Option<std::time::Duration>,
    ) -> Result<ExchangedCredential, ExchangeFailure> {
        let installation = &plugin.installation;
        let token_bytes: [u8; 32] = rand::random();
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token_bytes);
        let token_sha256 = exchange_token_sha256(&token);
        let now = self.clock.now().await.0;
        let settings = match identity.service.settings() {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
        let destination = signed_destination(plugin, &settings)?;
        let exchange = StepCredentialExchange {
            token_sha256: token_sha256.clone(),
            installation_id: installation.id.clone(),
            identity_id: identity.id.clone(),
            identity_name: identity.name.clone(),
            step: step.clone(),
            settings: settings.clone(),
            certificate_der: None,
            created_at: now,
            expires_at: now + STEP_CREDENTIAL_EXCHANGE_TTL_MS,
        };
        self.exchanges
            .start_exchange(&exchange, now)
            .await
            .map_err(|e| format!("starting the exchange: {e}"))?;
        let request = StepCredentialRequest {
            exchange_token: token,
            identity: StepCredentialIdentity {
                id: identity.id.to_string(),
                name: identity.name.to_string(),
            },
            settings,
            destination,
        };
        let answer = match answer_within {
            Some(limit) => tokio::time::timeout(limit, self.ask(installation, &request))
                .await
                .unwrap_or_else(|_| {
                    Err(ExchangeFailure::from(format!(
                        "plugin `{}` did not answer the step credential request within {} s",
                        installation.name,
                        limit.as_secs()
                    )))
                }),
            None => self.ask(installation, &request).await,
        };
        // Ended whatever the answer: the token must not outlive this call.
        let carried = match self.exchanges.end_exchange(&token_sha256).await {
            Ok(Some(carried)) => carried,
            Ok(None) => {
                let expired = "the exchange expired before the plugin answered".to_string();
                return Err(ExchangeFailure::from(expired).after(None));
            }
            Err(e) => {
                tracing::warn!(error = %e, installation = %installation.id,
                    "step credential: the exchange could not be ended; it expires within a minute");
                return Err(ExchangeFailure::from(format!("ending the exchange: {e}")).after(None));
            }
        };
        let now = self.clock.now().await.0 / 1000;
        answer
            .and_then(|answer| Ok(check_answer(&answer, now, &carried)?))
            .map_err(|failure| failure.after(Some(&carried)))
    }

    /// `POST /step-credential` to `installation`, and its answer read. A
    /// refusal keeps the plugin's words, which only [`Self::exchange`] can
    /// decide to show.
    async fn ask(
        &self,
        installation: &PluginInstallation,
        request: &StepCredentialRequest,
    ) -> Result<StepCredentialAnswer, ExchangeFailure> {
        let body = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let answer = self
            .upstream
            .call(
                Method::POST,
                &installation.id,
                STEP_CREDENTIAL_PATH,
                headers,
                Some(body),
                MAX_ANSWER_BYTES,
            )
            .await?;
        if answer.status() != StatusCode::OK {
            let words = serde_json::from_slice::<StepCredentialRefusal>(answer.body())
                .ok()
                .and_then(|r| PluginWords::of(&r.error, &request.exchange_token));
            return Err(ExchangeFailure {
                detail: format!(
                    "plugin `{}` answered the step credential request with {}",
                    installation.name,
                    answer.status()
                ),
                reason: words.map_or(Reason::None, Reason::Said),
            });
        }
        serde_json::from_slice(answer.body()).map_err(|e| {
            // Where the JSON error is and its kind, not its text.
            tracing::warn!(installation = %installation.id, line = e.line(), column = e.column(),
                kind = ?e.classify(), "step credential: the plugin's answer could not be read");
            ExchangeFailure::from(format!(
                "plugin `{}` answered the step credential request in a form core does not \
                 expect: not `{{credential_document, expires_at}}`",
                installation.name
            ))
        })
    }
}

/// The host the plugin signs its exchange requests for, `None` when its
/// manifest declares no host template: a plugin built before the field
/// existed refuses a request that carries it. The broker resolves the host
/// again, from the settings on the exchange's row, when a request arrives:
/// if an admin binds the connection anew in between, the signature covers
/// another host and the cloud refuses it.
fn signed_destination(
    plugin: &ServingPlugin,
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<String>, String> {
    let Some(registration) = plugin
        .installation
        .manifest
        .step_credential()
        .filter(|r| r.exchange.host.is_some())
    else {
        return Ok(None);
    };
    resolve_exchange_destination(registration, &plugin.exchange_base_url, settings)
        .map(|d| Some(d.authority))
        .map_err(|e| {
            // It may quote the manifest's pattern, which is the plugin's text.
            tracing::warn!(installation = %plugin.installation.id, error = ?e,
                "step credential: the exchange has no destination");
            "the identity's settings give the exchange no destination the plugin's manifest admits"
                .to_string()
        })
}

/// The document of `answer`, when it is base64 of 1 to
/// [`MAX_CREDENTIAL_DOCUMENT_BYTES`] bytes of a JSON object whose every long string
/// is among `carried` (the hashes of those the exchange's passthrough
/// responses carried), and expires after `now` and no more than
/// [`MAX_CREDENTIAL_LIFETIME_SECS`] after it (unix seconds).
fn check_answer(
    answer: &StepCredentialAnswer,
    now: i64,
    carried: &CarriedStrings,
) -> Result<ExchangedCredential, String> {
    let document = base64::engine::general_purpose::STANDARD
        .decode(&answer.credential_document)
        .map_err(|_| "the credential document is not base64".to_string())?;
    if document.is_empty() || document.len() > MAX_CREDENTIAL_DOCUMENT_BYTES {
        return Err(format!(
            "the credential document is {} bytes; it must be 1-{MAX_CREDENTIAL_DOCUMENT_BYTES}",
            document.len()
        ));
    }
    let json: serde_json::Value = serde_json::from_slice(&document)
        .ok()
        .filter(serde_json::Value::is_object)
        .ok_or("the credential document is not a JSON object")?;
    // The count only: the strings are credentials.
    let unseen = carried.unseen_in(&json);
    if unseen > 0 {
        return Err(format!(
            "the credential document holds {unseen} string(s) of {MIN_DOCUMENT_STRING_BYTES} bytes \
             or more that no response of this exchange carried; a plugin returns only what the \
             cloud answered it"
        ));
    }
    if answer.expires_at <= now {
        return Err("the credential document has already expired".into());
    }
    if answer.expires_at > now + MAX_CREDENTIAL_LIFETIME_SECS {
        return Err(format!(
            "the credential document expires more than {} hours from now",
            MAX_CREDENTIAL_LIFETIME_SECS / 3600
        ));
    }
    Ok(ExchangedCredential {
        document,
        expires_at: answer.expires_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(document: &[u8], expires_at: i64) -> StepCredentialAnswer {
        StepCredentialAnswer {
            credential_document: base64::engine::general_purpose::STANDARD.encode(document),
            expires_at,
        }
    }

    fn none() -> CarriedStrings {
        CarriedStrings::default()
    }

    /// Kills: a plugin that returns a credential it got in another
    /// exchange, for another identity, or a document core cannot read.
    #[test]
    fn a_document_holds_only_long_strings_the_exchange_carried() {
        let now = 1_000_000;
        let response = serde_json::json!({"session": {"secret": "s3cr3t-from-the-cloud"}});
        let carried = CarriedStrings::of_response(&response)
            .into_iter()
            .collect::<CarriedStrings>();
        let ok = br#"{"Key":"AKID","Secret":"s3cr3t-from-the-cloud","Version":1}"#;
        assert!(check_answer(&answer(ok, now + 900), now, &carried).is_ok());
        let smuggled = br#"{"Key":"AKID","Secret":"s3cr3t-of-another-identity"}"#;
        let refused = check_answer(&answer(smuggled, now + 900), now, &carried)
            .err()
            .expect("refused");
        assert!(refused.contains("1 string"), "{refused}");
        assert!(
            !refused.contains("another-identity"),
            "the refusal names no value: {refused}"
        );
        assert!(check_answer(&answer(b"not json", now + 900), now, &carried).is_err());
        // JSON, but not an object: a bare string or a list is refused.
        for not_an_object in [&br#""s3cr3t-from-the-cloud""#[..], br#"["x"]"#, b"7"] {
            assert!(check_answer(&answer(not_an_object, now + 900), now, &carried).is_err());
        }
    }

    #[test]
    fn a_document_is_bounded_and_expires_within_twelve_hours() {
        let now = 1_000_000;
        assert!(check_answer(&answer(b"{}", now + 900), now, &none()).is_ok());
        assert!(check_answer(
            &answer(b"{}", now + MAX_CREDENTIAL_LIFETIME_SECS),
            now,
            &none()
        )
        .is_ok());
        assert!(check_answer(&answer(b"{}", now), now, &none()).is_err());
        assert!(check_answer(&answer(b"{}", now - 1), now, &none()).is_err());
        assert!(check_answer(
            &answer(b"{}", now + MAX_CREDENTIAL_LIFETIME_SECS + 1),
            now,
            &none()
        )
        .is_err());
        assert!(check_answer(&answer(b"", now + 900), now, &none()).is_err());
        let big = vec![b'x'; MAX_CREDENTIAL_DOCUMENT_BYTES + 1];
        assert!(check_answer(&answer(&big, now + 900), now, &none()).is_err());
        let not_base64 = StepCredentialAnswer {
            credential_document: "%%%".into(),
            expires_at: now + 900,
        };
        assert!(check_answer(&not_base64, now, &none()).is_err());
    }

    /// A plugin's words as core keeps them, or none. Each row is one thing a
    /// plugin may write.
    ///
    /// Kills: a key or a token kept, whole or split by an invisible
    /// character; text that closes core's quotation marks, adds a line or
    /// hides; text with no bound; a request id or a path dropped with the
    /// keys.
    #[test]
    fn a_plugins_words_are_one_bounded_line_without_a_key() {
        const TOKEN: &str = "exchange-token";
        let row = |raw: &str, kept: Option<&str>| {
            let words = PluginWords::of(raw, TOKEN).map(|w| w.0);
            assert_eq!(words.as_deref(), kept, "{raw:?}");
        };
        let keeps = |raw: &str| row(raw, Some(raw));

        keeps("the role does not trust this anchor (request 7f3a-11)");
        row(
            "  refused:\n\tno such\r\n role  ",
            Some("refused: no such role"),
        );
        row("say \"no\" to `role`", Some("say 'no' to 'role'"));
        row("no\u{202e} su\u{200b}ch role", Some("no such role"));
        row("", None);
        row(" \u{200b}\n\u{feff} ", None);

        // 300 characters are kept, one more is cut.
        let three_hundred = "word ".repeat(59) + "words";
        keeps(&three_hundred);
        row(
            &format!("{three_hundred}x"),
            Some(&format!("{three_hundred}…")),
        );
        // 600 bytes, cut between characters: 85 times 7 bytes, then 3 of 6.
        row(
            &"語語 ".repeat(100),
            Some(&format!("{}語…", "語語 ".repeat(85))),
        );

        // A run that could be a key: 32 of a base64 alphabet without `/`.
        let run = |n: usize| "a".repeat(n);
        keeps(&format!("request {}", run(31)));
        row(&format!("request {}", run(32)), None);
        row(&format!("{}\u{200b}{}", run(20), run(20)), None);
        // Past the cut: the whole of it is checked, not the kept part.
        row(&format!("{three_hundred} {}", run(32)), None);
        row(&format!("sent {TOKEN}, refused"), None);
        row("sent exchange-\u{200b}token, refused", None);

        // Base64 with `/` and base64url: no part between `/`, `-` or `_` is
        // long, and all three kinds of character are there.
        for key in [
            "Kx7pQ2mZ/aV9tR4wL/bN6cY1sHdG3fJ8uE5o",
            "Kx7pQ2mZ-aV9tR4wL_bN6cY1sHdG3fJ8uE5o",
        ] {
            assert!(key.split(['/', '-', '_']).all(|part| part.len() < 32));
            row(&format!("key {key} refused"), None);
        }
        // A path or a name as long has no digit, or one case.
        keeps("no role/engineering/Production/deployments-of-web");
        keeps("no role/engineering/production/deployments-of-web2");
    }
}
