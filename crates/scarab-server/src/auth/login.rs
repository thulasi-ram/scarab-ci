//! Where a login goes: which configured provider a login names, and the
//! fresh login a first passkey enrollment needs (ADR-0069 §4, ADR-0073 §2).

use std::sync::Arc;

use crate::auth::AuthPorts;
use crate::base::error::ApiError;
use crate::base::oauth::{percent_encode, OAuthAuthenticator};
use crate::base::people::People;

/// Where a `fresh_login_required` refusal sends the browser: a fresh login
/// that lands on passkey enrollment (ADR-0073 §2, §10). The refusal adds the
/// caller's `provider` ([`fresh_login_url`]).
pub const FRESH_LOGIN_URL: &str = "/v1/auth/login?next=/settings/security%3Fenroll%3D1";

/// The provider a login names, or the default when it names none
/// (ADR-0069 §4): the only provider, else the `unqualified_ids` one. With
/// several and no default, the caller must choose — guessing would sign
/// someone into the wrong identity. `Ok(None)` = no OAuth provider at all.
pub(crate) fn oauth_provider<'p>(
    oauth_providers: &'p [Arc<OAuthAuthenticator>],
    id: Option<&str>,
) -> Result<Option<&'p Arc<OAuthAuthenticator>>, ApiError> {
    if oauth_providers.is_empty() {
        return Ok(None);
    }
    match id.filter(|i| !i.is_empty()) {
        Some(id) => oauth_providers
            .iter()
            .find(|p| p.provider_id() == id)
            .map(Some)
            .ok_or_else(|| ApiError::BadRequest(format!("unknown login provider `{id}`"))),
        None if oauth_providers.len() == 1 => Ok(oauth_providers.first()),
        None => oauth_providers
            .iter()
            .find(|p| p.unqualified_ids())
            .map(Some)
            .ok_or_else(|| {
                ApiError::BadRequest(
                    "several login providers are configured — name one with `provider`".into(),
                )
            }),
    }
}

/// The login provider `subject` signs in again through (git-bug 584bd03),
/// `None` when there is no OAuth provider or none can be told.
///
/// A fresh login must be THIS Principal's: an unnamed login answers 400
/// with several providers and no default, and with a default it would
/// send a non-default user through the default provider — signing them
/// in as someone else. So, among the configured providers:
/// 1. the providers the identity store has pinned to `subject` — the one
///    its id is prefixed with if it is among them, else the first;
/// 2. without a store (or a pinned configured one): the id's
///    `provider:` prefix (ADR-0069 §2 mints `provider:handle`);
/// 3. else the default — a bare id is the `unqualified_ids` provider's.
pub(crate) async fn login_provider_for(st: &AuthPorts<'_>, subject: &str) -> Option<String> {
    let configured = |id: &str| st.oauth_providers.iter().any(|p| p.provider_id() == id);
    // The prefix is the handle's (ADR-0080): an id carries none.
    let handle = People::lookup(st.identities, [subject])
        .await
        .handle(subject);
    let prefix = handle
        .split_once(':')
        .map(|(p, _)| p)
        .filter(|p| configured(p));
    if let Some(store) = st.identities.as_ref() {
        // A store error falls through to the id's spelling: this only
        // picks where the login goes, never who it signs in as.
        let pinned: Vec<String> = store
            .identities_of(subject)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|i| i.provider)
            .filter(|p| configured(p))
            .collect();
        if let Some(p) = prefix.filter(|p| pinned.iter().any(|q| q == p)) {
            return Some(p.to_string());
        }
        if let Some(p) = pinned.into_iter().next() {
            return Some(p);
        }
    }
    if let Some(p) = prefix {
        return Some(p.to_string());
    }
    oauth_provider(st.oauth_providers, None)
        .ok()
        .flatten()
        .map(|p| p.provider_id().to_string())
}

/// The `fresh_login_required` refusal's `login_url` for `subject`:
/// [`FRESH_LOGIN_URL`] naming the provider it signs in with.
pub(crate) async fn fresh_login_url(st: &AuthPorts<'_>, subject: &str) -> String {
    match login_provider_for(st, subject).await {
        Some(p) => format!("{FRESH_LOGIN_URL}&provider={}", percent_encode(&p)),
        None => FRESH_LOGIN_URL.to_string(),
    }
}
