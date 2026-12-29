//! X.509 client certificates for `certificate` identities, under the
//! install's cloud identity CA.

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, SerialNumber,
};
use time::OffsetDateTime;
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::oid_registry::{OID_EC_P256, OID_KEY_TYPE_EC_PUBLIC_KEY, OID_PKCS1_RSAENCRYPTION};
use x509_parser::prelude::FromDer;
use x509_parser::x509::SubjectPublicKeyInfo;

use super::{CredentialStep, SigningError};
use crate::{CloudIdentityId, CloudIdentityTargetName};

/// How long before the signing time a certificate is valid from: a minute,
/// for clocks that run behind.
const NOT_BEFORE_SKEW_SECS: i64 = 60;

/// How long after the signing time a certificate is valid: 5 minutes
/// (ADR-0090).
pub const CERTIFICATE_LIFETIME_SECS: i64 = 5 * 60;

/// How long a CA certificate from [`ca_certificate`] is valid: 10 years.
const CA_LIFETIME_DAYS: i64 = 3_653;

/// The longest L of a certificate's subject, in characters (X.520,
/// `ub-locality-name`).
const MAX_LOCALITY_CHARS: usize = 128;

/// The attribute type of UID (RFC 4519 §2.39), which carries the target.
const UID: [u64; 7] = [0, 9, 2342, 19_200_300, 100, 1, 1];

/// The smallest RSA modulus, in bits, a CSR's key may have.
const MIN_RSA_KEY_BITS: usize = 2048;

/// A signed certificate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedCertificate {
    pub pem: String,
    /// The same certificate as DER.
    pub der: Vec<u8>,
    /// Its notAfter, unix seconds.
    pub expires_at: i64,
}

/// The install's cloud identity CA: the certificates every cloud trusts and
/// the key of the first, which signs.
pub struct CertificateAuthority {
    /// Every CA certificate, the signing one first, as DER.
    bundle: Vec<Vec<u8>>,
    issuer: Issuer<'static, KeyPair>,
}

impl CertificateAuthority {
    /// The CA from `bundle_pem` (one or more `CERTIFICATE` blocks) and
    /// `key_pem` (the first certificate's private key, PKCS#8). Every
    /// certificate must be a CA (`CA:true`, and `keyCertSign` when it says
    /// what its key is for), and the key must be the first certificate's.
    pub fn from_pem(bundle_pem: &str, key_pem: &str) -> Result<Self, SigningError> {
        let err = |m: String| SigningError::Material(format!("cloud identity CA: {m}"));
        let blocks = pem::parse_many(bundle_pem).map_err(|e| err(format!("not PEM: {e}")))?;
        if blocks.is_empty() {
            return Err(err("the bundle holds no certificate".into()));
        }
        let mut bundle = Vec::with_capacity(blocks.len());
        for (i, block) in blocks.iter().enumerate() {
            let n = i + 1;
            if block.tag() != "CERTIFICATE" {
                return Err(err(format!(
                    "block {n} of the bundle is `{}`, not a certificate",
                    block.tag()
                )));
            }
            let (rest, cert) = x509_parser::parse_x509_certificate(block.contents())
                .map_err(|_| err(format!("certificate {n} cannot be read")))?;
            if !rest.is_empty() {
                return Err(err(format!("certificate {n} has trailing bytes")));
            }
            let ca = cert
                .basic_constraints()
                .map_err(|_| err(format!("certificate {n} has unreadable basic constraints")))?
                .is_some_and(|bc| bc.value.ca);
            if !ca {
                return Err(err(format!("certificate {n} is not a CA (no `CA:true`)")));
            }
            let usage = cert
                .key_usage()
                .map_err(|_| err(format!("certificate {n} has an unreadable key usage")))?;
            if usage.is_some_and(|u| !u.value.key_cert_sign()) {
                return Err(err(format!(
                    "certificate {n} may not sign certificates (no `keyCertSign`)"
                )));
            }
            bundle.push(block.contents().to_vec());
        }
        let key = KeyPair::from_pem(key_pem)
            .map_err(|_| err("the key is not a PKCS#8 private key rcgen can sign with".into()))?;
        let (_, first) = x509_parser::parse_x509_certificate(&bundle[0])
            .map_err(|_| err("certificate 1 cannot be read".into()))?;
        if first.public_key().subject_public_key.data.as_ref() != key.public_key_raw() {
            return Err(err("the key is not the first certificate's".into()));
        }
        let issuer = Issuer::from_ca_cert_der(&bundle[0].as_slice().into(), key)
            .map_err(|e| err(format!("certificate 1: {e}")))?;
        Ok(Self { bundle, issuer })
    }

    /// The signing CA certificate as DER: the issuer of every leaf.
    pub fn signing_certificate_der(&self) -> &[u8] {
        &self.bundle[0]
    }

    /// Every CA certificate as PEM, the signing one first.
    pub fn bundle_pem(&self) -> String {
        let blocks: Vec<pem::Pem> = self
            .bundle
            .iter()
            .map(|der| pem::Pem::new("CERTIFICATE", der.clone()))
            .collect();
        pem::encode_many_config(
            &blocks,
            pem::EncodeConfig::new().set_line_ending(pem::LineEnding::LF),
        )
    }

    /// A leaf for the key of the CSR `csr_der`, for `step` as `identity`.
    ///
    /// The CSR proves its sender holds the key (its signature is checked);
    /// nothing else in it is used. Its subject and extensions are ignored:
    /// the leaf's subject is CN = the identity id, OU = the Environment id
    /// or `none`, O = the org, L = the Project, ST = the forge's id of the
    /// repository, UID = the name of the identity's target the credential is
    /// for. An identity with no targets gives no UID. A Project whose name is not fit for L gives no L, and a
    /// Step with no repository id no ST: a name cut short or a placeholder
    /// could be another repository's. Only a P-256 ECDSA or
    /// an RSA key of at least 2048 bits is accepted.
    pub(super) fn sign_leaf(
        &self,
        identity: &CloudIdentityId,
        target: Option<&CloudIdentityTargetName>,
        step: &CredentialStep,
        csr_der: &[u8],
        now: i64,
        serial: [u8; 16],
    ) -> Result<SignedCertificate, SigningError> {
        let public_key = csr_public_key(csr_der)?;
        let mut params = CertificateParams::default();
        params.distinguished_name = {
            let mut dn = DistinguishedName::new();
            dn.push(DnType::OrganizationName, step.org.as_str());
            dn.push(
                DnType::OrganizationalUnitName,
                step.environment.as_named().into_owned(),
            );
            dn.push(DnType::CommonName, identity.as_str());
            if names_a_repository(&step.project) {
                dn.push(DnType::LocalityName, step.project.as_str());
            }
            if let Some(id) = step.repository_id {
                dn.push(DnType::StateOrProvinceName, id.to_string());
            }
            if let Some(target) = target {
                dn.push(DnType::CustomDnType(UID.to_vec()), target.as_str());
            }
            dn
        };
        params.not_before = unix(now - NOT_BEFORE_SKEW_SECS)?;
        let expires_at = now + CERTIFICATE_LIFETIME_SECS;
        params.not_after = unix(expires_at)?;
        params.serial_number = Some(SerialNumber::from_slice(&serial));
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.use_authority_key_identifier_extension = true;
        let cert = params
            .signed_by(&public_key, &self.issuer)
            .map_err(|e| SigningError::Sign(e.to_string()))?;
        Ok(SignedCertificate {
            pem: cert.pem(),
            der: cert.der().to_vec(),
            expires_at,
        })
    }
}

/// A CA certificate for the key `key_pem` (PKCS#8): subject CN = `Scarab
/// cloud identity CA <install_name>`, `CA:true` with a path length of 0,
/// `keyCertSign` and `cRLSign`, valid for 10 years from `now` (unix
/// seconds), with the serial `serial`. As PEM.
pub fn ca_certificate(
    key_pem: &str,
    install_name: &str,
    now: i64,
    serial: [u8; 16],
) -> Result<String, SigningError> {
    let key = KeyPair::from_pem(key_pem).map_err(|_| {
        SigningError::Material("cloud identity CA: the key is not a PKCS#8 private key".into())
    })?;
    let mut params = CertificateParams::default();
    params.distinguished_name = {
        let mut dn = DistinguishedName::new();
        dn.push(
            DnType::CommonName,
            format!("Scarab cloud identity CA {install_name}"),
        );
        dn
    };
    params.not_before = unix(now)?;
    params.not_after = unix(now + CA_LIFETIME_DAYS * 24 * 3_600)?;
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let cert = params
        .self_signed(&key)
        .map_err(|e| SigningError::Sign(e.to_string()))?;
    Ok(cert.pem())
}

/// `t` (unix seconds) as a certificate time.
fn unix(t: i64) -> Result<OffsetDateTime, SigningError> {
    OffsetDateTime::from_unix_timestamp(t)
        .map_err(|_| SigningError::Sign(format!("{t} is not a certificate time")))
}

/// The public key of the CSR `csr_der`, once its signature verifies with
/// that key and the key is P-256 ECDSA or RSA of at least 2048 bits.
fn csr_public_key(csr_der: &[u8]) -> Result<rcgen::SubjectPublicKeyInfo, SigningError> {
    let refused = |m: &str| SigningError::Refused(format!("certificate signing request: {m}"));
    let (rest, csr) = X509CertificationRequest::from_der(csr_der)
        .map_err(|_| refused("not a DER-encoded PKCS#10 request"))?;
    if !rest.is_empty() {
        return Err(refused("trailing bytes after the request"));
    }
    csr.verify_signature()
        .map_err(|_| refused("its signature does not verify with its own key"))?;
    let spki = &csr.certification_request_info.subject_pki;
    check_key(spki).map_err(|m| refused(&m))?;
    rcgen::SubjectPublicKeyInfo::from_der(spki.raw)
        .map_err(|_| refused("its public key cannot be read"))
}

/// Whether `spki` is a key a leaf may hold: P-256 ECDSA, or RSA of at least
/// [`MIN_RSA_KEY_BITS`]. The message says why not.
fn check_key(spki: &SubjectPublicKeyInfo<'_>) -> Result<(), String> {
    let alg = &spki.algorithm.algorithm;
    if *alg == OID_KEY_TYPE_EC_PUBLIC_KEY {
        let curve = spki
            .algorithm
            .parameters
            .as_ref()
            .and_then(|p| p.as_oid().ok());
        return match curve {
            Some(c) if c == OID_EC_P256 => Ok(()),
            _ => Err("an EC key must be on P-256".into()),
        };
    }
    if *alg == OID_PKCS1_RSAENCRYPTION {
        let Ok(x509_parser::public_key::PublicKey::RSA(rsa)) = spki.parsed() else {
            return Err("its RSA key cannot be read".into());
        };
        let bits = modulus_bits(rsa.modulus);
        return if bits >= MIN_RSA_KEY_BITS {
            Ok(())
        } else {
            Err(format!(
                "a {bits}-bit RSA key; at least {MIN_RSA_KEY_BITS} bits are required"
            ))
        };
    }
    Err("only P-256 ECDSA and RSA keys are accepted".into())
}

/// The bit length of a big-endian unsigned integer, leading zeros skipped.
pub(super) fn modulus_bits(modulus: &[u8]) -> usize {
    let digits: &[u8] = match modulus.iter().position(|b| *b != 0) {
        Some(first) => &modulus[first..],
        None => &[],
    };
    match digits.first() {
        Some(top) => digits.len() * 8 - top.leading_zeros() as usize,
        None => 0,
    }
}

/// Whether L may hold `project`: the characters GitHub and Forgejo allow in a
/// repository's name, and no more of them than an L takes. A cloud's rule
/// puts L into the name of a resource, where `/`, `*` or `$` could reach
/// another one.
fn names_a_repository(project: &str) -> bool {
    (1..=MAX_LOCALITY_CHARS).contains(&project.len())
        && project
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
