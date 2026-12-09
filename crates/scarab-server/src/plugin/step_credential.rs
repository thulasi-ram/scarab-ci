//! Step credentials (ADR-0090): core's two sides of an exchange with a
//! plugin that serves `certificate` cloud identities.
//!
//! 1. At a Step's launch and at each refresh, [`StepCredentialExchanger`]
//!    starts an exchange (a [`StepCredentialExchange`] row, single use, about
//!    a minute) and asks the plugin for the Step's credential: `POST
//!    /step-credential` on its endpoint port, with the exchange token, the
//!    identity's id and name and its settings.
//! 2. The plugin makes a key and sends core a CSR on the broker,
//!    [`sign`] (`POST /_scarab/plugin/v1/step-credential/sign`): core checks
//!    the token, signs a leaf for the CSR's key (the subject is core's, never
//!    the CSR's), records it on the exchange and returns it with its issuer.
//! 3. The plugin sends the cloud its signed request through the broker's
//!    passthrough route, which forwards only what the manifest's exchange
//!    rules admit ([`crate::plugin::broker_proxy`]).
//! 4. The plugin answers step 1 with the credential document and its
//!    expiry, which core checks ([`StepCredentialExchanger::exchange`]) and
//!    ends the exchange.
//!
//! The exchange is a Postgres row rather than a token core signs, because
//! the plugin's calls may land on any replica, the token signs once (a
//! conditional update decides which of two racing calls wins), and the
//! broker needs the certificate core issued to match the plugin's request
//! against.

use std::sync::Arc;

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::{Extension, Json};
use base64::Engine;
use serde::{Deserialize, Serialize};

use scarab_cloud_identity::signing::CredentialStep;
use scarab_cloud_identity::{
    exchange_token_sha256, CloudIdentity, StepCredentialExchange, StepCredentialExchangeStore,
    STEP_CREDENTIAL_EXCHANGE_TTL_MS,
};
use scarab_engine::Clock;
use scarab_plugin::{
    InstallationState, PluginInstallation, PluginStore, StepCredentialAnswer,
    StepCredentialIdentity, StepCredentialRequest, STEP_CREDENTIAL_PATH,
};

use crate::base::error::ApiError;
use crate::plugin::caller::PluginCaller;
use crate::plugin::upstream::PluginUpstream;
use crate::state::AppState;

/// The largest credential document core accepts, decoded.
pub const MAX_CREDENTIAL_DOCUMENT_BYTES: usize = 16 * 1024;

/// The furthest in the future a credential document may expire: a document
/// that lives longer than a day's Step is not one core refreshes.
pub const MAX_CREDENTIAL_LIFETIME_SECS: i64 = 12 * 3600;

/// The largest answer core reads from a plugin's `/step-credential`: the
/// document base64-encoded, and room for the JSON around it.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

/// The largest CSR core reads, DER.
const MAX_CSR_BYTES: usize = 16 * 1024;

/// Whether `installation` serves `certificate` identities now: installed,
/// enabled (not killed), not held by the plugin runtime, and approved with
/// `provide_step_credentials` and a `step_credential` registration. `Err`
/// says why not, naming the plugin installation `plugin`.
pub(crate) fn installation_serves(
    plugin: &str,
    installation: Option<&PluginInstallation>,
) -> Result<(), String> {
    let Some(installation) = installation else {
        return Err(format!("plugin `{plugin}` is not installed in the org"));
    };
    if installation.state == InstallationState::Killed {
        return Err(format!("plugin `{plugin}` is killed"));
    }
    if installation.held_by_the_runtime() {
        return Err(format!("plugin `{plugin}` is held by the plugin runtime"));
    }
    if !installation.manifest.provides_step_credentials() {
        return Err(format!(
            "plugin `{plugin}` was not approved to provide step credentials"
        ));
    }
    Ok(())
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
    /// identities now (`Ok(Ok)`), or why not (`Ok(Err)`). A store failure is
    /// the outer `Err`.
    pub(crate) async fn serving(
        &self,
        org: &str,
        plugin: &str,
    ) -> Result<Result<PluginInstallation, String>, String> {
        let installation = self
            .plugins
            .installation(org, plugin)
            .await
            .map_err(|e| format!("plugin store: {e}"))?;
        Ok(
            installation_serves(plugin, installation.as_ref()).map(|()| {
                installation.expect("installation_serves admits only an installation that exists")
            }),
        )
    }

    /// One exchange for `identity` and `step` with `installation`: start
    /// it, ask the plugin, end it, and check the answer. `Err` says why
    /// there is no credential; it may name the plugin's address inside the
    /// cluster, so it belongs in a log and a launch failure, not in an
    /// answer to the plugin.
    pub(crate) async fn exchange(
        &self,
        installation: &PluginInstallation,
        identity: &CloudIdentity,
        step: &CredentialStep,
    ) -> Result<ExchangedCredential, String> {
        let token_bytes: [u8; 32] = rand::random();
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(token_bytes);
        let token_sha256 = exchange_token_sha256(&token);
        let now = self.clock.now().await.0;
        let settings = match identity.service.settings() {
            serde_json::Value::Object(map) => map,
            _ => serde_json::Map::new(),
        };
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
        };
        let answer = self.ask(installation, &request).await;
        // Ended whatever the answer: the token must not outlive this call.
        if let Err(e) = self.exchanges.end_exchange(&token_sha256).await {
            tracing::warn!(error = %e, installation = %installation.id,
                "step credential: the exchange could not be ended; it expires within a minute");
        }
        let answer = answer?;
        check_answer(&answer, self.clock.now().await.0 / 1000)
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

/// The document of `answer`, when it is base64 of 1 to
/// [`MAX_CREDENTIAL_DOCUMENT_BYTES`] bytes and expires after `now` and no
/// more than [`MAX_CREDENTIAL_LIFETIME_SECS`] after it (unix seconds).
fn check_answer(answer: &StepCredentialAnswer, now: i64) -> Result<ExchangedCredential, String> {
    let document = base64::engine::general_purpose::STANDARD
        .decode(&answer.credential_document)
        .map_err(|_| "the credential document is not base64".to_string())?;
    if document.is_empty() || document.len() > MAX_CREDENTIAL_DOCUMENT_BYTES {
        return Err(format!(
            "the credential document is {} bytes; it must be 1-{MAX_CREDENTIAL_DOCUMENT_BYTES}",
            document.len()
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

/// `POST /_scarab/plugin/v1/step-credential/sign` body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SignRequest {
    exchange_token: String,
    /// The CSR, DER, base64 (standard alphabet).
    csr: String,
}

/// What [`sign`] answers.
#[derive(Debug, Serialize)]
pub(crate) struct SignedLeaf {
    /// The leaf, DER, base64 (standard alphabet): what an exchange rule's
    /// `issued_certificate` binding holds.
    certificate: String,
    /// The CA certificate that signed it, DER, base64.
    chain: Vec<String>,
    /// The leaf's notAfter, unix seconds.
    expires_at: i64,
}

/// The broker route a plugin signs its CSR at.
pub(crate) fn sign_route_path() -> String {
    format!(
        "{}/step-credential/sign",
        crate::plugin::caller::BROKER_PREFIX
    )
}

/// `POST /_scarab/plugin/v1/step-credential/sign`: the leaf for the key of
/// the CSR, for the exchange the token names. Only the installation the
/// exchange was started with may sign, once, before it expires. The leaf's
/// subject is core's (CN = the identity id, OU = the Environment id or
/// `none`, O = the org); the CSR proves only that the plugin holds the key.
pub(crate) async fn sign(
    State(st): State<AppState>,
    Extension(PluginCaller(installation)): Extension<PluginCaller>,
    Json(req): Json<SignRequest>,
) -> Result<Json<SignedLeaf>, ApiError> {
    if !installation.manifest.provides_step_credentials() {
        return Err(ApiError::Denied(format!(
            "plugin installation `{}` was not approved to provide step credentials",
            installation.name
        )));
    }
    let signer = st
        .cloud_identity_signer
        .as_deref()
        .ok_or_else(|| ApiError::NotFoundWith("cloud identities are not set up".into()))?;
    let exchanges = st
        .step_credential_exchanges
        .as_deref()
        .ok_or_else(|| ApiError::NotFoundWith("step credentials are not set up".into()))?;
    let csr = base64::engine::general_purpose::STANDARD
        .decode(req.csr.as_bytes())
        .ok()
        .filter(|der| !der.is_empty() && der.len() <= MAX_CSR_BYTES)
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "`csr` must be base64 of a DER CSR of at most {MAX_CSR_BYTES} bytes"
            ))
        })?;
    let token_sha256 = exchange_token_sha256(&req.exchange_token);
    let now = st.clock.now().await.0;
    let no_exchange = || {
        ApiError::Denied(
            "no open exchange for this token and installation: core starts one per request and \
             it lasts a minute"
                .into(),
        )
    };
    let exchange = exchanges
        .open_exchange(&token_sha256, &installation.id, now)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
        .ok_or_else(no_exchange)?;
    if exchange.certificate_der.is_some() {
        return Err(ApiError::Conflict(
            "this exchange's CSR is signed already; a token signs once".into(),
        ));
    }
    let serial: [u8; 16] = rand::random();
    let leaf = signer
        .sign_exchange_certificate(&exchange, &csr, now / 1000, serial)
        .map_err(|e| match e {
            scarab_cloud_identity::signing::SigningError::Refused(m) => ApiError::BadRequest(m),
            other => ApiError::Internal(other.to_string()),
        })?;
    if !exchanges
        .record_exchange_certificate(&token_sha256, &installation.id, &leaf.der, now)
        .await
        .map_err(|e| ApiError::Internal(e.to_string()))?
    {
        // Another call signed first, or the exchange ended or expired.
        return Err(ApiError::Conflict(
            "this exchange's CSR is signed already, or the exchange ended".into(),
        ));
    }
    tracing::info!(
        installation = %installation.id,
        identity = %exchange.identity_id,
        run = %exchange.step.run_id,
        step = %exchange.step.step_id,
        "step credential: signed a certificate for an exchange"
    );
    let b64 = |der: &[u8]| base64::engine::general_purpose::STANDARD.encode(der);
    Ok(Json(SignedLeaf {
        certificate: b64(&leaf.der),
        chain: vec![b64(signer.issuer_certificate_der())],
        expires_at: leaf.expires_at,
    }))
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

    #[test]
    fn a_document_is_bounded_and_expires_within_twelve_hours() {
        let now = 1_000_000;
        assert!(check_answer(&answer(b"{}", now + 900), now).is_ok());
        assert!(check_answer(&answer(b"{}", now + MAX_CREDENTIAL_LIFETIME_SECS), now).is_ok());
        assert!(check_answer(&answer(b"{}", now), now).is_err());
        assert!(check_answer(&answer(b"{}", now - 1), now).is_err());
        assert!(check_answer(&answer(b"{}", now + MAX_CREDENTIAL_LIFETIME_SECS + 1), now).is_err());
        assert!(check_answer(&answer(b"", now + 900), now).is_err());
        let big = vec![b'x'; MAX_CREDENTIAL_DOCUMENT_BYTES + 1];
        assert!(check_answer(&answer(&big, now + 900), now).is_err());
        let not_base64 = StepCredentialAnswer {
            credential_document: "%%%".into(),
            expires_at: now + 900,
        };
        assert!(check_answer(&not_base64, now).is_err());
    }
}
