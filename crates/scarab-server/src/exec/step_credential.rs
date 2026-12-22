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
//!    ends the exchange. The document must be a JSON object, and every string in it
//!    of 16 bytes or more must be one the exchange's passthrough responses
//!    carried, so a plugin cannot return a credential it got for another
//!    identity.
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
    StepCredentialAnswer, StepCredentialIdentity, StepCredentialRequest, STEP_CREDENTIAL_PATH,
};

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
    /// credential; it may name the plugin's address inside the cluster, so
    /// it belongs in a log and a launch failure, not in an answer to the
    /// plugin.
    pub(crate) async fn exchange(
        &self,
        plugin: &ServingPlugin,
        identity: &CloudIdentity,
        step: &CredentialStep,
        answer_within: Option<std::time::Duration>,
    ) -> Result<ExchangedCredential, String> {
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
                    Err(format!(
                        "plugin `{}` did not answer the step credential request within {} s",
                        installation.name,
                        limit.as_secs()
                    ))
                }),
            None => self.ask(installation, &request).await,
        };
        // Ended whatever the answer: the token must not outlive this call.
        let carried = match self.exchanges.end_exchange(&token_sha256).await {
            Ok(Some(carried)) => carried,
            Ok(None) => {
                return Err("the exchange expired before the plugin answered".into());
            }
            Err(e) => {
                tracing::warn!(error = %e, installation = %installation.id,
                    "step credential: the exchange could not be ended; it expires within a minute");
                return Err(format!("ending the exchange: {e}"));
            }
        };
        check_answer(&answer?, self.clock.now().await.0 / 1000, &carried)
    }

    /// `POST /step-credential` to `installation`, and its answer read.
    async fn ask(
        &self,
        installation: &PluginInstallation,
        request: &StepCredentialRequest,
    ) -> Result<StepCredentialAnswer, String> {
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
            return Err(format!(
                "plugin `{}` answered the step credential request with {}",
                installation.name,
                answer.status()
            ));
        }
        serde_json::from_slice(answer.body()).map_err(|e| {
            format!(
                "plugin `{}` answered the step credential request with a body that is not \
                 `{{credential_document, expires_at}}`: {e}",
                installation.name
            )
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
}
