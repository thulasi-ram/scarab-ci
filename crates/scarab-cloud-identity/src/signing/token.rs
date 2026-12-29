//! RS256 tokens for `token` identities, and the JWKS a cloud is configured
//! with to verify them.

use std::borrow::Cow;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use rsa::pkcs1::{DecodeRsaPrivateKey, EncodeRsaPrivateKey};
use rsa::pkcs8::DecodePrivateKey;
use rsa::traits::PublicKeyParts;
use rsa::{PrivateKey, PublicKey};
use serde::Serialize;

use super::{CredentialStep, SigningError};
use crate::{CloudIdentityId, CloudIdentityTargetName};

/// How long a token lives: 10 minutes (ADR-0090).
pub const TOKEN_LIFETIME_SECS: i64 = 10 * 60;

/// The smallest RSA modulus, in bits, a token key may have.
const MIN_RSA_KEY_BITS: u32 = 2048;

/// The `iss` of every token: an `https://` URL naming the install. Nothing
/// fetches it; a cloud is given the JWKS directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenIssuer(String);

impl TokenIssuer {
    pub fn parse(s: &str) -> Result<Self, SigningError> {
        let shaped = s
            .strip_prefix("https://")
            .is_some_and(|rest| !rest.is_empty())
            && s.bytes().all(|b| b.is_ascii_graphic());
        if shaped {
            Ok(Self(s.to_string()))
        } else {
            Err(SigningError::Material(format!(
                "cloud identity issuer `{}` must be an `https://` URL without spaces",
                s.escape_debug()
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A token public key as the JWKS lists it.
struct PublicJwk {
    /// The RFC 7638 thumbprint.
    kid: String,
    n: String,
    e: String,
}

impl PublicJwk {
    fn of(public: &PublicKey) -> Self {
        let n = URL_SAFE_NO_PAD.encode(public.n_bytes());
        let e = URL_SAFE_NO_PAD.encode(public.e_bytes());
        Self {
            kid: jwk_thumbprint(&n, &e),
            n,
            e,
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": self.kid,
            "n": self.n,
            "e": self.e,
        })
    }
}

/// The RFC 7638 thumbprint of an RSA public key: SHA-256 over the JWK's
/// required members `e`, `kty` and `n`, in that order with no whitespace,
/// base64url without padding. The same key always gets the same `kid`.
fn jwk_thumbprint(n: &str, e: &str) -> String {
    use sha2::{Digest, Sha256};
    // `n` and `e` are base64url, so neither needs JSON escaping.
    let canonical = format!(r#"{{"e":"{e}","kty":"RSA","n":"{n}"}}"#);
    URL_SAFE_NO_PAD.encode(Sha256::digest(canonical.as_bytes()))
}

/// The token keys: the first signs, and every one is in the JWKS, so a key
/// change adds the next key after the current one, moves it first once
/// every cloud has the new JWKS, and drops the old one after the last token
/// it signed has expired.
pub struct TokenKeys {
    signing: EncodingKey,
    published: Vec<PublicJwk>,
}

/// Where a token is for: the cloud it is shown to, and which target of the
/// identity that is, both from the identity's chosen service.
pub(super) struct TokenDestination<'a> {
    pub(super) audience: &'a str,
    pub(super) target: Option<&'a CloudIdentityTargetName>,
}

impl TokenKeys {
    /// The RSA private keys in `pem`, one or more `PRIVATE KEY` (PKCS#8) or
    /// `RSA PRIVATE KEY` (PKCS#1) blocks; text between blocks is ignored.
    /// Any other block, and a key under 2048 bits, is refused. An error
    /// names the block by its position, never by its bytes.
    pub fn from_pem(pem: &str) -> Result<Self, SigningError> {
        let err = |m: String| SigningError::Material(format!("cloud identity token keys: {m}"));
        let blocks = pem::parse_many(pem).map_err(|e| err(format!("not PEM: {e}")))?;
        let mut keys = Vec::with_capacity(blocks.len());
        for (i, block) in blocks.iter().enumerate() {
            let n = i + 1;
            let key = match block.tag() {
                "PRIVATE KEY" => PrivateKey::from_pkcs8_der(block.contents()).ok(),
                "RSA PRIVATE KEY" => PrivateKey::from_pkcs1_der(block.contents()).ok(),
                other => {
                    return Err(err(format!(
                        "block {n} is `{other}`; only RSA private keys are accepted"
                    )))
                }
            }
            .ok_or_else(|| err(format!("block {n} is not an RSA private key")))?;
            let bits = key.n().bit_width();
            if bits < MIN_RSA_KEY_BITS {
                return Err(err(format!(
                    "block {n} is a {bits}-bit RSA key; at least {MIN_RSA_KEY_BITS} bits are required"
                )));
            }
            keys.push(key);
        }
        let Some(first) = keys.first() else {
            return Err(err("no RSA private key found".into()));
        };
        let der = first
            .to_pkcs1_der()
            .map_err(|_| err("block 1 cannot be encoded".into()))?;
        let signing = EncodingKey::from_rsa_der(der.as_bytes());
        let mut published: Vec<PublicJwk> = Vec::with_capacity(keys.len());
        for key in &keys {
            let jwk = PublicJwk::of(key.as_public_key());
            if !published.iter().any(|p| p.kid == jwk.kid) {
                published.push(jwk);
            }
        }
        Ok(Self { signing, published })
    }

    /// The JWKS: every key, the signing key first, each once.
    pub fn jwks(&self) -> serde_json::Value {
        let keys: Vec<serde_json::Value> = self.published.iter().map(PublicJwk::to_json).collect();
        serde_json::json!({ "keys": keys })
    }

    /// The `kid` of each key, the signing key first.
    pub fn kids(&self) -> Vec<&str> {
        self.published.iter().map(|k| k.kid.as_str()).collect()
    }

    pub(super) fn sign(
        &self,
        issuer: &TokenIssuer,
        identity: &CloudIdentityId,
        to: TokenDestination<'_>,
        step: &CredentialStep,
        now: i64,
        jti: [u8; 16],
    ) -> Result<SignedToken, SigningError> {
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some(self.published[0].kid.clone());
        let expires_at = now + TOKEN_LIFETIME_SECS;
        let claims = TokenClaims {
            iss: issuer.as_str(),
            sub: identity.as_str(),
            aud: to.audience,
            iat: now,
            nbf: now,
            exp: expires_at,
            jti: URL_SAFE_NO_PAD.encode(jti),
            scarab: ScarabClaims {
                org: &step.org,
                project: &step.project,
                repository_id: step.repository_id.map(|id| id.to_string()),
                environment: step.environment.as_named(),
                environment_name: step.environment.name(),
                run_id: &step.run_id,
                attempt: &step.attempt,
                step_id: &step.step_id,
                target: to.target.map(CloudIdentityTargetName::as_str),
            },
        };
        let jwt = jsonwebtoken::encode(&header, &claims, &self.signing)
            .map_err(|e| SigningError::Sign(e.to_string()))?;
        Ok(SignedToken { jwt, expires_at })
    }
}

/// A signed token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedToken {
    /// The compact JWT.
    pub jwt: String,
    /// Its `exp`, unix seconds.
    pub expires_at: i64,
}

/// The JWT body.
#[derive(Serialize)]
struct TokenClaims<'a> {
    iss: &'a str,
    /// The identity id.
    sub: &'a str,
    aud: &'a str,
    iat: i64,
    nbf: i64,
    exp: i64,
    jti: String,
    scarab: ScarabClaims<'a>,
}

/// What the token says about the Step.
#[derive(Serialize)]
struct ScarabClaims<'a> {
    org: &'a str,
    project: &'a str,
    /// The forge's id of the repository, as a string: a trust condition
    /// compares strings, and a JSON number loses digits past 2^53 in many
    /// readers. Left out when the Step has none
    /// ([`CredentialStep::repository_id`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    repository_id: Option<String>,
    /// The Environment's id, or `none`.
    environment: Cow<'a, str>,
    /// Left out when the Run has no Environment.
    #[serde(skip_serializing_if = "Option::is_none")]
    environment_name: Option<&'a str>,
    run_id: &'a str,
    attempt: &'a str,
    step_id: &'a str,
    /// The identity's target the token is for (ADR 0105). Left out for an
    /// identity with none.
    #[serde(skip_serializing_if = "Option::is_none")]
    target: Option<&'a str>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example RSA public key of RFC 7638 §3.1 and its thumbprint.
    const RFC7638_N: &str = "0vx7agoebGcQSuuPiLJXZptN9nndrQmbXEps2aiAFbWhM78LhWx4cbbfAAtVT86zwu1RK7aPFFxuhDR1L6tSoc_BJECPebWKRXjBZCiFV4n3oknjhMstn64tZ_2W-5JsGY4Hc5n9yBXArwl93lqt7_RN5w6Cf0h4QyQ5v-65YGjQR0_FDW2QvzqY368QQMicAtaSqzs8KJZgnYb9c7d0zgdAZHzu6qMQvRL5hajrn1n91CbOpbISD08qNLyrdkt-bFTWhAI4vMQFh6WeZu0fM4lFd2NcRwr3XPksINHaQ-G_xBniIqbw0Ls1jF44-csFCur-kEgU8awapJzKnqDKgw";
    const RFC7638_E: &str = "AQAB";
    const RFC7638_THUMBPRINT: &str = "NzbLsXh8uDCcd-6MNwXF4W_7noWXFZAfHkxZsRGC9Xs";

    /// Kills: members out of order, whitespace in the canonical JSON, a
    /// padded or non-URL-safe encoding: a `kid` no verifier computes.
    #[test]
    fn kid_is_the_rfc_7638_thumbprint() {
        assert_eq!(jwk_thumbprint(RFC7638_N, RFC7638_E), RFC7638_THUMBPRINT);
        let uint = |b64: &str| {
            rsa::BoxedUint::from_be_slice_vartime(&URL_SAFE_NO_PAD.decode(b64).unwrap())
        };
        let key = PublicKey::new(uint(RFC7638_N), uint(RFC7638_E)).unwrap();
        assert_eq!(PublicJwk::of(&key).kid, RFC7638_THUMBPRINT);
    }

    #[test]
    fn the_issuer_is_an_https_url() {
        assert!(TokenIssuer::parse("https://scarab.example").is_ok());
        for bad in [
            "",
            "https://",
            "http://scarab.example",
            "scarab",
            "https://a b",
        ] {
            assert!(TokenIssuer::parse(bad).is_err(), "{bad}");
        }
    }
}
