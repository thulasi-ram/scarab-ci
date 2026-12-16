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

/// The provider a sign-in names, or the default when it names none
/// (ADR-0069 §4): among the providers people sign in with, the only one,
/// else the `unqualified_ids` one. With several and no default, the caller
/// must choose — guessing would sign someone into the wrong identity.
/// Naming a link-only provider is refused, never answered `Ok(None)`: that
/// means no OAuth provider at all, and the caller would fall back to its
/// non-OAuth authenticator.
pub(crate) fn sign_in_provider<'p>(
    oauth_providers: &'p [Arc<OAuthAuthenticator>],
    id: Option<&str>,
) -> Result<Option<&'p Arc<OAuthAuthenticator>>, ApiError> {
    if oauth_providers.is_empty() {
        return Ok(None);
    }
    let sign_in = || oauth_providers.iter().filter(|p| p.login());
    match id.filter(|i| !i.is_empty()) {
        Some(id) => {
            let p = oauth_provider(oauth_providers, id)?;
            if p.login() {
                return Ok(Some(p));
            }
            let names: Vec<&str> = sign_in().map(|p| p.provider_id()).collect();
            Err(ApiError::BadRequest(format!(
                "`{id}` is link-only: sign in with {}, then link it under Account settings",
                names.join(" or ")
            )))
        }
        None => {
            let mut only = sign_in();
            if let (Some(p), None) = (only.next(), only.next()) {
                return Ok(Some(p));
            }
            sign_in()
                .find(|p| p.unqualified_ids())
                .map(Some)
                .ok_or_else(|| {
                    ApiError::BadRequest(
                        "several login providers are configured — name one with `provider`".into(),
                    )
                })
        }
    }
}

/// The configured provider `id` names, link-only ones included: what an
/// account is linked through (ADR-0069 §6). 404 with no OAuth provider.
pub(crate) fn oauth_provider<'p>(
    oauth_providers: &'p [Arc<OAuthAuthenticator>],
    id: &str,
) -> Result<&'p Arc<OAuthAuthenticator>, ApiError> {
    if oauth_providers.is_empty() {
        return Err(ApiError::NotFound);
    }
    oauth_providers
        .iter()
        .find(|p| p.provider_id() == id)
        .ok_or_else(|| ApiError::BadRequest(format!("unknown login provider `{id}`")))
}

/// Where a fresh login of one Principal goes ([`login_route`]).
enum LoginRoute {
    /// Through this provider.
    Provider(String),
    /// Unnamed: no OAuth provider, or none can be told.
    Unnamed,
    /// Every configured provider holding one of the Principal's accounts is
    /// link-only (these, by id): no login signs in as them.
    LinkOnly(Vec<String>),
}

/// The login provider `subject` signs in again through (git-bug 584bd03).
///
/// A fresh login must be THIS Principal's: an unnamed login answers 400
/// with several providers and no default, and with a default it would
/// send a non-default user through the default provider — signing them
/// in as someone else. So, among the providers people sign in with:
/// 1. the providers the identity store has pinned to `subject` — the one
///    its id is prefixed with if it is among them, else the first; and
///    [`LoginRoute::LinkOnly`] when every configured provider pinned to it
///    is link-only;
/// 2. without a store (or a pinned configured one): the id's
///    `provider:` prefix (ADR-0069 §2 mints `provider:handle`);
/// 3. else the default — a bare id is the `unqualified_ids` provider's.
async fn login_route(st: &AuthPorts<'_>, subject: &str) -> LoginRoute {
    let configured = |id: &str| st.oauth_providers.iter().find(|p| p.provider_id() == id);
    let signs_in = |id: &str| configured(id).is_some_and(|p| p.login());
    // The prefix is the handle's (ADR-0080): an id carries none.
    let handle = People::lookup(st.identities, [subject])
        .await
        .handle(subject);
    let prefix = handle
        .split_once(':')
        .map(|(p, _)| p)
        .filter(|p| signs_in(p));
    if let Some(store) = st.identities.as_ref() {
        // A store error falls through to the id's spelling: this only
        // picks where the login goes, never who it signs in as.
        let held: Vec<String> = store
            .identities_of(subject)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|i| i.provider)
            .filter(|p| configured(p).is_some())
            .collect();
        let pinned: Vec<&String> = held.iter().filter(|p| signs_in(p)).collect();
        if let Some(p) = prefix.filter(|p| pinned.iter().any(|q| q.as_str() == *p)) {
            return LoginRoute::Provider(p.to_string());
        }
        if let Some(p) = pinned.first() {
            return LoginRoute::Provider(p.to_string());
        }
        // Only link-only accounts: the default provider would sign in
        // whoever its account is, not this Principal.
        if !held.is_empty() {
            return LoginRoute::LinkOnly(held);
        }
    }
    if let Some(p) = prefix {
        return LoginRoute::Provider(p.to_string());
    }
    match sign_in_provider(st.oauth_providers, None) {
        Ok(Some(p)) => LoginRoute::Provider(p.provider_id().to_string()),
        _ => LoginRoute::Unnamed,
    }
}

/// How a Principal logs in again, fresh: the login URL, or why there is
/// none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FreshLogin {
    /// [`FRESH_LOGIN_URL`], naming the provider it signs in with when one
    /// can be told.
    Url(String),
    /// The Principal holds accounts on link-only providers only, so no
    /// login signs in as them; the text says what to do instead (sign in
    /// with a provider people sign in with, then link the account).
    LinkFirst(String),
}

impl FreshLogin {
    /// The login URL, `None` for [`FreshLogin::LinkFirst`].
    pub fn url(&self) -> Option<&str> {
        match self {
            FreshLogin::Url(u) => Some(u),
            FreshLogin::LinkFirst(_) => None,
        }
    }

    /// Why there is no login URL, `None` when there is one.
    pub fn link_first(&self) -> Option<&str> {
        match self {
            FreshLogin::Url(_) => None,
            FreshLogin::LinkFirst(m) => Some(m),
        }
    }
}

/// How `subject` logs in again fresh (the `fresh_login_required` refusal,
/// `GET /v1/me/security`): [`FRESH_LOGIN_URL`] naming the provider it signs
/// in with, or, for someone holding only link-only accounts, what to do.
pub(crate) async fn fresh_login(st: &AuthPorts<'_>, subject: &str) -> FreshLogin {
    let name = |id: &str| {
        st.oauth_providers
            .iter()
            .find(|p| p.provider_id() == id)
            .map_or(id, |p| p.name())
            .to_string()
    };
    match login_route(st, subject).await {
        LoginRoute::Provider(p) => {
            FreshLogin::Url(format!("{FRESH_LOGIN_URL}&provider={}", percent_encode(&p)))
        }
        LoginRoute::Unnamed => FreshLogin::Url(FRESH_LOGIN_URL.to_string()),
        LoginRoute::LinkOnly(held) => {
            let sign_in: Vec<String> = st
                .oauth_providers
                .iter()
                .filter(|p| p.login())
                .map(|p| p.name().to_string())
                .collect();
            let held: Vec<String> = held.iter().map(|id| name(id)).collect();
            FreshLogin::LinkFirst(format!(
                "Your account is on {held}, which this server does not sign anyone in with. \
                 Sign in with {sign_in}, then link {held} under Account settings › Profile.",
                held = held.join(" and "),
                sign_in = sign_in.join(" or "),
            ))
        }
    }
}
