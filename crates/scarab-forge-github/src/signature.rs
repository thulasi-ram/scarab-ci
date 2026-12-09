//! Webhook signatures: GitHub's `X-Hub-Signature-256` HMAC over the body.

use hmac::{Hmac, Mac};
use scarab_forge::ForgeError;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Verify a GitHub `X-Hub-Signature-256` header (`sha256=<hex>`) against the raw
/// request `body` and the configured webhook `secret` (ADR-0032). Constant-time.
pub fn verify_signature(
    secret: &[u8],
    body: &[u8],
    header: Option<&str>,
) -> Result<(), ForgeError> {
    let hex = header
        .and_then(|h| h.strip_prefix("sha256="))
        .ok_or(ForgeError::BadSignature)?;
    let provided = decode_hex(hex).ok_or(ForgeError::BadSignature)?;
    // A zero-length key is no secret: anyone can compute its HMAC.
    if secret.is_empty() {
        return Err(ForgeError::BadSignature);
    }
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|_| ForgeError::BadSignature)?;
    mac.update(body);
    mac.verify_slice(&provided)
        .map_err(|_| ForgeError::BadSignature)
}

/// Which GitHub App a delivery says it comes from (git-bug 0765b19), read
/// from `X-GitHub-Hook-Installation-Target-Type` and `-ID`. Only an App's
/// webhook (type `integration`) names an App; a repository's or an
/// organization's webhook (token mode) names none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookApp {
    /// No App named: the server's own secret verifies it.
    Absent,
    App(u64),
    /// Type `integration` with an id that is not a number.
    Malformed,
}

/// [`HookApp`] of a delivery's two headers.
pub fn hook_app(target_type: Option<&str>, target_id: Option<&str>) -> HookApp {
    if target_type.map(str::trim) != Some("integration") {
        return HookApp::Absent;
    }
    match target_id.map(str::trim) {
        Some(id) if !id.is_empty() && id.len() <= 18 && id.bytes().all(|b| b.is_ascii_digit()) => {
            id.parse().map(HookApp::App).unwrap_or(HookApp::Malformed)
        }
        _ => HookApp::Malformed,
    }
}

/// Whether `header` has the shape of an `X-Hub-Signature-256` value
/// (`sha256=` and 64 hex digits): checked before any secret is looked up.
pub fn signature_shaped(header: Option<&str>) -> bool {
    header
        .and_then(|h| h.strip_prefix("sha256="))
        .is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Compute the `sha256=<hex>` signature GitHub would send for `body` under
/// `secret`. Used to register/sign; also handy for tests.
pub fn sign_hex(secret: &[u8], body: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(body);
    format!("sha256={}", to_hex(&mac.finalize().into_bytes()))
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"topsecret";

    #[test]
    fn signature_round_trips_and_rejects_tampering() {
        let body = br#"{"zen":"keep it simple"}"#;
        let sig = sign_hex(SECRET, body);
        assert!(verify_signature(SECRET, body, Some(&sig)).is_ok());

        // Wrong secret, tampered body, missing/garbage header all fail.
        assert!(verify_signature(b"wrong", body, Some(&sig)).is_err());
        assert!(verify_signature(SECRET, b"tampered", Some(&sig)).is_err());
        assert!(verify_signature(SECRET, body, None).is_err());
        assert!(verify_signature(SECRET, body, Some("sha256=zz")).is_err());
    }

    #[test]
    fn only_an_app_webhook_names_an_app() {
        assert_eq!(hook_app(None, Some("7")), HookApp::Absent);
        assert_eq!(hook_app(Some("repository"), Some("7")), HookApp::Absent);
        assert_eq!(hook_app(Some("integration"), Some("7")), HookApp::App(7));
        assert_eq!(
            hook_app(Some("integration"), Some("x7")),
            HookApp::Malformed
        );
        assert_eq!(hook_app(Some("integration"), None), HookApp::Malformed);
    }

    /// A zero-length key is no secret: anyone can compute its HMAC, so a
    /// delivery signed with it is refused (review RT-L3).
    #[test]
    fn an_empty_secret_verifies_nothing() {
        let body = br#"{"zen":"keep it simple"}"#;
        let sig = sign_hex(b"", body);
        assert!(verify_signature(b"", body, Some(&sig)).is_err());
    }
}
