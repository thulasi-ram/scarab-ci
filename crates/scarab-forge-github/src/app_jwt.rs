//! GitHub App credentials and the JWT signed with them.

use scarab_forge::ForgeError;

/// How long an App JWT is valid (GitHub max is 10 minutes; stay under it).
const APP_JWT_TTL_SECS: i64 = 540;

/// GitHub App credentials: the App id + its RSA private key (PEM). The
/// vendor-specific auth *config* ADR-0046 keeps out of the port.
#[derive(Clone)]
pub struct GithubApp {
    pub app_id: String,
    pub private_key_pem: String,
}

#[derive(serde::Serialize)]
struct AppJwtClaims {
    iat: i64,
    exp: i64,
    iss: String,
}

/// Sign the App JWT GitHub exchanges for installation tokens. `iat` is
/// backdated 60s against clock drift; `exp` stays under GitHub's 10m cap.
/// Free-standing so the claim shape unit-tests without a network.
pub fn sign_app_jwt(app: &GithubApp, now_unix_secs: i64) -> Result<String, ForgeError> {
    let claims = AppJwtClaims {
        iat: now_unix_secs - 60,
        exp: now_unix_secs + APP_JWT_TTL_SECS,
        iss: app.app_id.clone(),
    };
    let key = jsonwebtoken::EncodingKey::from_rsa_pem(app.private_key_pem.as_bytes())
        .map_err(|e| ForgeError::Api(format!("App private key: {e}")))?;
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
        &claims,
        &key,
    )
    .map_err(|e| ForgeError::Api(format!("App JWT: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_jwt_carries_the_documented_claims() {
        use rsa::pkcs8::EncodePrivateKey;
        // A throwaway RSA key: sign with the private half, verify with the public.
        let mut rng = rsa::rand_core::OsRng;
        let private = rsa::RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let pem = private
            .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
            .unwrap()
            .to_string();
        let app = GithubApp {
            app_id: "12345".into(),
            private_key_pem: pem,
        };

        let now = 1_700_000_000;
        let jwt = sign_app_jwt(&app, now).expect("signs");

        use rsa::pkcs1::EncodeRsaPublicKey;
        let public_pem = rsa::RsaPublicKey::from(&private)
            .to_pkcs1_pem(rsa::pkcs8::LineEnding::LF)
            .unwrap();
        let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
        validation.set_required_spec_claims(&["exp", "iss"]);
        validation.set_issuer(&["12345"]);
        validation.validate_exp = false; // fixed historical `now`
        let decoded = jsonwebtoken::decode::<serde_json::Value>(
            &jwt,
            &jsonwebtoken::DecodingKey::from_rsa_pem(public_pem.as_bytes()).unwrap(),
            &validation,
        )
        .expect("verifies with the public key");
        // iat backdated 60s against drift; exp under GitHub's 10-minute cap.
        assert_eq!(decoded.claims["iat"], now - 60);
        assert_eq!(decoded.claims["exp"], now + 540);
        assert_eq!(decoded.claims["iss"], "12345");
    }
}
