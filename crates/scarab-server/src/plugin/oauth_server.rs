//! The OAuth 2.1 authorization server for Plugin endpoints (ADR-0086 §7).
//! (`oauth.rs` is the other direction: Scarab signing people in through a
//! login provider.)
//!
//! An app such as claude.ai gets a token for one Plugin endpoint, acting for
//! one person, through the authorization code flow with PKCE (`S256` only).
//!
//! - **Clients** are public and identified only by a Client ID Metadata
//!   Document: `client_id` is an https URL, fetched (no redirects, public
//!   addresses only, size and time caps, no credentials: the library
//!   fetcher, [`crate::base::library_fetch::HttpsFetcher`]) only from a host an
//!   org admin listed ([`scarab_identity::OAuthClientMetadataHost`]). Its
//!   `client_id` must equal the URL, it may not declare a shared-secret auth
//!   method, and `redirect_uri` must be one of its `redirect_uris` exactly.
//!   There is no client registration endpoint.
//! - **The resource** (RFC 8707) is one endpoint's canonical URL
//!   ([`crate::plugin::endpoint_address::canonical_endpoint_url`]); the token's
//!   audience is that URL, and the endpoint accepts it nowhere else.
//! - **Consent** is a person in a browser session confirming with a passkey,
//!   every time (`oauth.consent` is an always-ask crown jewel), with the
//!   client's metadata host, the installation and the exact operations
//!   shown. A token never consents: the route is browser-only.
//! - **Operations** are the endpoint's `may`, narrowed to the closed
//!   delegable list ([`crate::step_up::ops::delegable`]) and to what the
//!   person ticked. The token's role ceiling is the person's role in the org
//!   at consent; their live role still caps it on every call.
//! - **Codes** are single use, live [`OAUTH_AUTHORIZATION_CODE_LIFETIME_MS`](scarab_identity::OAUTH_AUTHORIZATION_CODE_LIFETIME_MS),
//!   and are bound to the client, the redirect URI, the PKCE challenge and
//!   the resource.
//! - **Access tokens** are `oauth` PrincipalTokens (`scarab_oat_`, one
//!   hour), stored under the restricted hash.
//! - **Refresh secrets** are never stored: `scarab_ort_<grant>.<generation>.
//!   <mac>`, the mac an HMAC of the grant id and generation under
//!   `SCARAB_OAUTH_REFRESH_KEY`, which every replica shares. Using the
//!   current one moves the grant to the next generation. Using the one
//!   before it within [`OAUTH_REFRESH_RETRY_WINDOW_MS`](scarab_identity::OAUTH_REFRESH_RETRY_WINDOW_MS) of that move (a
//!   lost response) gets the same successor, once; a second retry inside
//!   the window is refused without revoking. Any other reuse revokes the
//!   grant. Every access token carries its grant's id, so revoking a grant
//!   (disconnect, uninstall, a removed metadata host, a reused secret)
//!   revokes all of its tokens in the same transaction.
//! - **A killed, held or delisted installation** keeps its grants: the
//!   token endpoint answers 503 `temporarily_unavailable` until it runs
//!   again. Only an installation that is gone ends them.

use base64::Engine as _;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

/// The largest client metadata document read.
pub const MAX_CLIENT_METADATA_BYTES: usize = 16 * 1024;

/// The domain refresh macs are computed in.
const REFRESH_MAC_DOMAIN: &[u8] = b"scarab-oauth-refresh-v1\0";

/// A PKCE value (verifier or `S256` challenge): 43 to 128 of the
/// unreserved characters.
pub(crate) fn pkce_shaped(v: &str) -> bool {
    (43..=128).contains(&v.len())
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
}

/// `base64url(sha256(verifier))`, the `S256` challenge of `verifier`.
pub fn pkce_s256_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn refresh_mac(key: &[u8], grant_id: &str, generation: i64) -> Hmac<Sha256> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(REFRESH_MAC_DOMAIN);
    mac.update(grant_id.as_bytes());
    mac.update(b"\0");
    mac.update(generation.to_string().as_bytes());
    mac
}

/// The refresh secret of grant `grant_id` at `generation`.
pub fn refresh_secret(key: &[u8], grant_id: &str, generation: i64) -> String {
    let mac = refresh_mac(key, grant_id, generation)
        .finalize()
        .into_bytes();
    format!(
        "{}{grant_id}.{generation}.{}",
        scarab_identity::OAUTH_REFRESH_TOKEN_PREFIX,
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac)
    )
}

/// The grant id and generation a presented refresh secret names, when its
/// mac is one `key` made (checked in constant time).
pub fn verify_refresh_secret(key: &[u8], presented: &str) -> Option<(String, i64)> {
    let rest = presented.strip_prefix(scarab_identity::OAUTH_REFRESH_TOKEN_PREFIX)?;
    let mut parts = rest.split('.');
    let (grant_id, generation, mac) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || grant_id.is_empty() {
        return None;
    }
    let generation: i64 = generation.parse().ok().filter(|g| *g >= 0)?;
    let mac = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(mac)
        .ok()?;
    refresh_mac(key, grant_id, generation)
        .verify_slice(&mac)
        .ok()?;
    Some((grant_id.to_string(), generation))
}

/// The host of a client id, when it is an https URL with a path, no
/// fragment, no query and no userinfo.
pub(crate) fn client_id_host(client_id: &str) -> Option<String> {
    let url = reqwest::Url::parse(client_id).ok()?;
    let ok = url.scheme() == "https"
        && url.fragment().is_none()
        && url.query().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.path() != "/"
        && !url.path().is_empty();
    ok.then(|| url.host_str().map(str::to_ascii_lowercase))
        .flatten()
}

/// Check a client metadata document against the request: its `client_id`
/// is the URL it came from, it declares no shared-secret auth method, and
/// it lists `redirect_uri` exactly.
pub fn check_client_metadata(
    document: &serde_json::Value,
    client_id: &str,
    redirect_uri: &str,
) -> Result<(), String> {
    if document.get("client_id").and_then(|v| v.as_str()) != Some(client_id) {
        return Err("the client's metadata document names another client_id".into());
    }
    match document
        .get("token_endpoint_auth_method")
        .and_then(|v| v.as_str())
    {
        None | Some("none") => {}
        Some(other) => {
            return Err(format!(
                "the client declares token_endpoint_auth_method `{other}`; only public \
                 clients (`none`) are accepted"
            ))
        }
    }
    let listed = document
        .get("redirect_uris")
        .and_then(|v| v.as_array())
        .is_some_and(|uris| uris.iter().any(|u| u.as_str() == Some(redirect_uri)));
    if !listed {
        return Err("redirect_uri is not one of the client's redirect_uris".into());
    }
    let redirect =
        reqwest::Url::parse(redirect_uri).map_err(|_| "redirect_uri is not a URL".to_string())?;
    if redirect.scheme() != "https" || redirect.fragment().is_some() {
        return Err("redirect_uri must be an https URL with no fragment".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::endpoint_address::{canonical_endpoint_url, parse_resource};

    const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

    #[test]
    fn a_refresh_secret_verifies_only_under_its_key_and_unaltered() {
        let s = refresh_secret(KEY, "g1", 3);
        assert_eq!(verify_refresh_secret(KEY, &s), Some(("g1".to_string(), 3)));
        assert_eq!(
            verify_refresh_secret(b"another key, another key, another", &s),
            None
        );
        let bumped = s.replacen(".3.", ".4.", 1);
        assert_eq!(verify_refresh_secret(KEY, &bumped), None);
        assert_ne!(refresh_secret(KEY, "g1", 4), s);
        assert_eq!(verify_refresh_secret(KEY, "scarab_ort_g1.3"), None);
    }

    #[test]
    fn pkce_s256_matches_rfc_7636_appendix_b() {
        assert_eq!(
            pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn a_resource_is_only_the_canonical_endpoint_url() {
        let public = "https://ci.example.com";
        let url = canonical_endpoint_url(public, "acme", "0123456789", "mcp");
        assert_eq!(
            parse_resource(public, &url),
            Some(("acme".into(), "0123456789".into(), "mcp".into()))
        );
        assert_eq!(parse_resource(public, &format!("{url}?x=1")), None);
        assert_eq!(parse_resource("https://other.example.com", &url), None);
    }

    #[test]
    fn a_client_document_must_name_itself_and_list_the_redirect_exactly() {
        let id = "https://claude.ai/oauth/mcp-oauth-client-metadata";
        let redirect = "https://claude.ai/api/mcp/auth_callback";
        let doc = serde_json::json!({ "client_id": id, "redirect_uris": [redirect] });
        assert_eq!(check_client_metadata(&doc, id, redirect), Ok(()));
        assert!(check_client_metadata(&doc, id, &format!("{redirect}/")).is_err());
        let other = serde_json::json!({ "client_id": "https://evil.example/x", "redirect_uris": [redirect] });
        assert!(check_client_metadata(&other, id, redirect).is_err());
        let secret = serde_json::json!({
            "client_id": id, "redirect_uris": [redirect],
            "token_endpoint_auth_method": "client_secret_basic"
        });
        assert!(check_client_metadata(&secret, id, redirect).is_err());
        assert_eq!(client_id_host(id), Some("claude.ai".into()));
        assert_eq!(client_id_host("http://claude.ai/x"), None);
        assert_eq!(client_id_host("https://claude.ai/"), None);
        assert_eq!(client_id_host("https://u:p@claude.ai/x"), None);
    }
}
