//! The broker route a plugin that serves `certificate` cloud identities has
//! its CSR signed at (ADR-0090): step 2 of a step credential exchange
//! ([`crate::exec::step_credential`] starts one and asks the plugin).

use axum::extract::State;
use axum::{Extension, Json};
use base64::Engine;
use serde::{Deserialize, Serialize};

use scarab_cloud_identity::exchange_token_sha256;

use crate::base::error::ApiError;
use crate::plugin::caller::PluginCaller;
use crate::state::AppState;

/// The largest CSR core reads, DER.
const MAX_CSR_BYTES: usize = 16 * 1024;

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
/// `none`, O = the org, L = the Project, ST = the forge's repository id); the
/// CSR proves only that the plugin holds the key.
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
        ApiError::Denied(format!(
            "no open exchange for this token and installation: core starts one per request, it \
             lasts a minute and takes {} calls",
            scarab_cloud_identity::MAX_EXCHANGE_CALLS
        ))
    };
    let exchange = exchanges
        .open_exchange(&token_sha256, &installation.id, now)
        .await
        .map_err(|e| ApiError::Db(scarab_engine::DbError::Other(e.to_string())))?
        .ok_or_else(no_exchange)?;
    if exchange.certificate_der.is_some() {
        return Err(ApiError::Conflict(
            "this exchange's CSR is signed already; a token signs once".into(),
        ));
    }
    let serial: [u8; 16] = rand::random();
    let leaf = signer
        .sign_certificate_for(
            &exchange.identity_id,
            exchange.target.as_ref(),
            &exchange.step,
            &csr,
            now / 1000,
            serial,
        )
        .map_err(|e| match e {
            scarab_cloud_identity::signing::SigningError::Refused(m) => ApiError::BadRequest(m),
            other => {
                tracing::error!(error = %other, "a step credential could not be signed");
                ApiError::Internal(
                    "the certificate could not be signed. An operator finds the error in the \
                     server's log"
                        .into(),
                )
            }
        })?;
    if !exchanges
        .record_exchange_certificate(&token_sha256, &installation.id, &leaf.der, now)
        .await
        .map_err(|e| ApiError::Db(scarab_engine::DbError::Other(e.to_string())))?
    {
        // Another call signed first, or the exchange ended or expired.
        return Err(ApiError::Conflict(
            "this exchange's CSR is signed already, or the exchange ended".into(),
        ));
    }
    tracing::info!(
        installation = %installation.id,
        identity = %exchange.identity_id,
        target = exchange.target.as_ref().map(|t| t.as_str()),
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
