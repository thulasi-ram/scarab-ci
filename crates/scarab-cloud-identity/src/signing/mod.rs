//! Signing a cloud identity's credential for one Step (ADR-0090).
//!
//! Each install has two signing keys used for nothing else: RSA keys for
//! tokens ([`TokenKeys`]) and a CA for certificates
//! ([`CertificateAuthority`]). [`CloudIdentitySigner`] holds both and the
//! token issuer, signs a token or a certificate for one Step, and gives the
//! public material an operator uploads to a cloud ([`TrustMaterial`]).
//! Nothing here is specific to one cloud: a plugin turns a certificate into
//! that cloud's credential.
//!
//! No function here reads a file or the clock or draws randomness: the
//! caller passes the keys, the time and the random bytes of a token id or a
//! certificate serial.

mod certificate;
mod token;

pub use certificate::{ca_certificate, CertificateAuthority, SignedCertificate};
pub use token::{SignedToken, TokenIssuer, TokenKeys, TOKEN_LIFETIME_SECS};

use std::borrow::Cow;

use scarab_project::EnvironmentId;
use token::TokenDestination;

use crate::{
    CloudIdentity, CloudIdentityForm, CLOUD_IDENTITY_ID_PREFIX, CLOUD_IDENTITY_ID_RANDOM_CHARS,
};

/// What a credential says for the Environment when its Run has none: a
/// token's `scarab.environment` claim and a certificate's OU. No
/// [`EnvironmentId`] is `none`, so a trust rule that pins an Environment id
/// never matches it.
pub const NO_ENVIRONMENT: &str = "none";

/// What precedes the Environment's id in the credential of an identity usable
/// before approval ([`CredentialEnvironment::BeforeApproval`]): a trust rule
/// that pins the id alone, as one for approved Steps does, never matches it.
/// AWS accepts each of its characters in a session tag's value, and joins two
/// values of one field with none of them.
pub const BEFORE_APPROVAL_PREFIX: &str = "before-approval-";

/// The longest credential subject (a token's `sub`, a certificate's CN):
/// 61 characters of `[a-z0-9]`. An identity id is 26.
pub const MAX_CREDENTIAL_SUBJECT_CHARS: usize = 61;

const _: () = assert!(
    CLOUD_IDENTITY_ID_PREFIX.len() + CLOUD_IDENTITY_ID_RANDOM_CHARS <= MAX_CREDENTIAL_SUBJECT_CHARS
);

/// Why a credential was not signed, or why signing material was refused.
#[derive(Debug, thiserror::Error)]
pub enum SigningError {
    /// A key, certificate or issuer is unusable; the message says which and
    /// why, never the key's bytes.
    #[error("{0}")]
    Material(String),
    /// The request is refused: a CSR that fails its checks, or an identity
    /// of the other form.
    #[error("{0}")]
    Refused(String),
    /// Signing itself failed.
    #[error("signing failed: {0}")]
    Sign(String),
}

/// What a credential says of the Environment that governs its Step's Run.
/// [`CloudIdentity::credential_environment`] picks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialEnvironment {
    /// The Run has none: [`NO_ENVIRONMENT`].
    None,
    /// The Environment admitted the Step: its id, which a trust rule pins,
    /// and its name, for people reading the claims.
    Admitted { id: EnvironmentId, name: String },
    /// The identity is usable before approval (ADR 0107), so the credential
    /// does not say that the Environment admitted the Step, whether or not an
    /// approval did: [`BEFORE_APPROVAL_PREFIX`] and the Environment's id, and
    /// no name, which a trust rule could pin.
    BeforeApproval { id: EnvironmentId },
}

impl CredentialEnvironment {
    /// What the `scarab.environment` claim and the certificate's OU say.
    pub fn as_named(&self) -> Cow<'_, str> {
        match self {
            CredentialEnvironment::None => NO_ENVIRONMENT.into(),
            CredentialEnvironment::Admitted { id, .. } => id.as_str().into(),
            CredentialEnvironment::BeforeApproval { id } => {
                format!("{BEFORE_APPROVAL_PREFIX}{id}").into()
            }
        }
    }

    /// The Environment's name, for the claim that shows it.
    fn name(&self) -> Option<&str> {
        match self {
            CredentialEnvironment::Admitted { name, .. } => Some(name),
            CredentialEnvironment::None | CredentialEnvironment::BeforeApproval { .. } => None,
        }
    }
}

/// The Step a credential is signed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialStep {
    pub org: String,
    pub project: String,
    /// The forge's id of the repository the Run was created from, while the
    /// Project is that repository; `None` otherwise, and when Scarab has not
    /// recorded it. Unique on one forge host only. A repository deleted and
    /// created again under the name has another id, which the Project's name
    /// does not show.
    pub repository_id: Option<u64>,
    pub environment: CredentialEnvironment,
    pub run_id: String,
    pub attempt: String,
    pub step_id: String,
}

/// The public material a cloud is configured with once, so it trusts what
/// this install signs without fetching anything from Scarab.
#[derive(Debug, Clone, PartialEq)]
pub struct TrustMaterial {
    /// The `iss` of every token.
    pub issuer: String,
    /// Every token public key, as a JWKS document.
    pub jwks: serde_json::Value,
    /// Every CA certificate, as PEM blocks one after the other.
    pub ca_bundle_pem: String,
}

/// An install's token issuer, token keys and CA, used for nothing but cloud
/// identities.
pub struct CloudIdentitySigner {
    issuer: TokenIssuer,
    tokens: TokenKeys,
    ca: CertificateAuthority,
}

impl std::fmt::Debug for CloudIdentitySigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudIdentitySigner")
            .field("issuer", &self.issuer)
            .field("token_keys", &self.tokens.kids())
            .field("keys", &"[elided]")
            .finish()
    }
}

impl CloudIdentitySigner {
    pub fn new(issuer: TokenIssuer, tokens: TokenKeys, ca: CertificateAuthority) -> Self {
        Self { issuer, tokens, ca }
    }

    /// What `scarab identity export` prints.
    pub fn trust(&self) -> TrustMaterial {
        TrustMaterial {
            issuer: self.issuer.as_str().to_string(),
            jwks: self.tokens.jwks(),
            ca_bundle_pem: self.ca.bundle_pem(),
        }
    }

    /// A token for `step` as `identity`, which must be a `token` identity
    /// whose target, if it has targets, is chosen
    /// ([`CloudIdentityService::for_target`](crate::CloudIdentityService::for_target)),
    /// issued at `now` (unix seconds) with the token id `jti`.
    pub fn sign_token(
        &self,
        identity: &CloudIdentity,
        step: &CredentialStep,
        now: i64,
        jti: [u8; 16],
    ) -> Result<SignedToken, SigningError> {
        let audience = identity.service.audience().ok_or_else(|| {
            SigningError::Refused(format!(
                "cloud identity `{}` gets no token: {}",
                identity.name,
                match identity.form() {
                    CloudIdentityForm::Certificate => "it is a certificate identity",
                    CloudIdentityForm::Token => "it has targets, and none is chosen",
                }
            ))
        })?;
        self.tokens.sign(
            &self.issuer,
            &identity.id,
            TokenDestination {
                audience,
                target: identity.service.target(),
            },
            step,
            now,
            jti,
        )
    }

    /// A certificate for `step` as `identity`, which must be a
    /// `certificate` identity, for the public key of the CSR `csr_der`,
    /// valid from a minute before `now` (unix seconds), with the serial
    /// `serial`.
    pub fn sign_certificate(
        &self,
        identity: &CloudIdentity,
        step: &CredentialStep,
        csr_der: &[u8],
        now: i64,
        serial: [u8; 16],
    ) -> Result<SignedCertificate, SigningError> {
        if identity.form() != CloudIdentityForm::Certificate {
            return Err(SigningError::Refused(format!(
                "cloud identity `{}` is a token identity; it gets no certificate",
                identity.name
            )));
        }
        if !identity.service.target_names().is_empty() {
            return Err(SigningError::Refused(format!(
                "cloud identity `{}` gets no certificate: it has targets, and none is chosen",
                identity.name
            )));
        }
        self.sign_certificate_for(
            &identity.id,
            identity.service.target(),
            step,
            csr_der,
            now,
            serial,
        )
    }

    /// A certificate for `step` as the `certificate` identity `identity`, with
    /// the target `target` of it (`None` for one with no targets), for the key of the CSR `csr_der`, as
    /// [`sign_certificate`](Self::sign_certificate) signs one. For a step
    /// credential exchange, which core starts only for a `certificate`
    /// identity and which holds the identity's id, its target and the Step,
    /// not the whole identity.
    pub fn sign_certificate_for(
        &self,
        identity: &crate::CloudIdentityId,
        target: Option<&crate::CloudIdentityTargetName>,
        step: &CredentialStep,
        csr_der: &[u8],
        now: i64,
        serial: [u8; 16],
    ) -> Result<SignedCertificate, SigningError> {
        self.ca
            .sign_leaf(identity, target, step, csr_der, now, serial)
    }

    /// The CA certificate that signs every leaf, as DER: the chain a
    /// plugin presents with a leaf.
    pub fn issuer_certificate_der(&self) -> &[u8] {
        self.ca.signing_certificate_der()
    }
}

#[cfg(test)]
mod tests;
