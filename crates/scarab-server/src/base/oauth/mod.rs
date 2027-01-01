//! The forge-agnostic OAuth/OIDC login adapter (ADR-0049 C1): implements the
//! [`Authenticator`] port by exchanging an authorization code at the
//! provider's token endpoint and resolving the user from the `id_token` (OIDC)
//! or the userinfo endpoint (plain OAuth2). Explicit endpoints make GitHub,
//! Forgejo, and any OIDC issuer the *same* provider shape — identity is never
//! forge-coupled (CONTEXT: IAM is forge-agnostic).
//!
//! Two provider shapes, one adapter (ADR-0049 amendment):
//!
//! - **OIDC mode** (`SCARAB_OAUTH_ISSUER` set): a returned `id_token` IS the
//!   authenticated assertion, so it is verified — RS256 signature against the
//!   issuer's JWKS (found via OIDC discovery, cached here), `iss`, `aud ==
//!   client_id`, `exp`, and the browser flow's `nonce` — and its claims win over
//!   userinfo. A present-but-invalid `id_token` **fails** the login; it never
//!   falls back to userinfo.
//! - **Plain OAuth2** (no issuer configured, e.g. GitHub): no `id_token` is
//!   expected or trusted; the access token is presented at userinfo, unchanged.
//!
//! The browser redirect/callback dance (state cookie, CSRF, session cookie)
//! lives in the HTTP layer (`api/auth/login.rs`); this adapter owns the per-login secrets
//! ([`LoginFlow`]: state + PKCE verifier + nonce, opaque in one cookie) and the
//! code→Principal exchange, so the API/CLI `POST /v1/auth/login` path reuses it
//! as-is — [`Authenticator::authenticate`] is [`OAuthAuthenticator::exchange`]
//! with no verifier and no nonce.

use std::collections::HashMap;

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine;
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use rand::RngCore;
use scarab_identity::{
    Authenticator, IdentityError, IdentityStore, Principal, ProviderIdentity, Role,
};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;

use crate::base::config::{
    is_email_owner_entry, is_plain_http_off_loopback, owner_entry_email, OAuthConfig,
};

/// The orgs a person belongs to as their forge reports it at sign-in.
/// The forge account a Forgejo connection serves, by its immutable id.
pub(crate) mod forge_account;
mod forge_orgs;
mod left_org;
mod member_checks;
mod org_listing;
mod person_access;
use forge_orgs::ForgeOrgMemberships;
pub use left_org::LeftOrg;
pub use org_listing::{ListingPass, OrgMemberListing, LISTING_EVERY, ORG_LISTING_LEASE};
pub use person_access::PersonAccess;

/// Percent-encode a query value (RFC 3986: everything but unreserved).
pub(crate) fn percent_encode(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for b in v.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The largest answer body read from an OAuth or OIDC provider: the cap the
/// forge adapters read under
/// ([`FORGE_BODY_MAX_BYTES`](scarab_forge::FORGE_BODY_MAX_BYTES)).
const PROVIDER_BODY_MAX_BYTES: usize = scarab_forge::FORGE_BODY_MAX_BYTES;

/// The body of `resp`, read chunk by chunk and stopped once it passes
/// [`PROVIDER_BODY_MAX_BYTES`]: the part read is dropped, never parsed, and
/// the error names the status and the cap and carries none of the body.
async fn read_capped(mut resp: reqwest::Response) -> Result<Vec<u8>, String> {
    let status = resp.status();
    let mut body = scarab_forge::CappedBody::new(PROVIDER_BODY_MAX_BYTES);
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if !body.push(&chunk) {
            return Err(format!(
                "{status}: the answer was over {PROVIDER_BODY_MAX_BYTES} bytes and was not read"
            ));
        }
    }
    Ok(body.into_bytes())
}

/// A provider's JSON answer, read under [`PROVIDER_BODY_MAX_BYTES`].
async fn read_json(resp: reqwest::Response) -> Result<serde_json::Value, String> {
    let body = read_capped(resp).await?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

/// Why a provider endpoint said no, safe to log: the RFC 6749 §5.2 `error` /
/// `error_description` pair when the body is one, else the first 200 chars of
/// it. Never the request — that carries the client secret and the code. A
/// body over [`PROVIDER_BODY_MAX_BYTES`] is not read; the reason then says so.
async fn oauth_error(resp: reqwest::Response) -> String {
    let body = match read_capped(resp).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(why) => return why,
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body) {
        if let Some(error) = v.get("error").and_then(|e| e.as_str()) {
            return match v.get("error_description").and_then(|d| d.as_str()) {
                Some(d) if !d.is_empty() => format!("{error}: {d}"),
                _ => error.to_string(),
            };
        }
    }
    body.chars().take(200).collect()
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// 32 bytes of OS entropy as base64url — the shape both the PKCE verifier
/// (RFC 7636 §4.1: 43 chars of unreserved alphabet) and the OIDC nonce want.
fn random_urlsafe() -> String {
    let mut raw = [0u8; 32];
    let mut rng = rand::rngs::OsRng;
    rng.fill_bytes(&mut raw);
    b64url(&raw)
}

/// The per-login secrets minted when the browser is redirected out and replayed
/// when it comes back (ADR-0049 amendment). All three live in the single
/// `HttpOnly` state cookie, so they are bound to *this* browser and *this*
/// login attempt:
///
/// - `state` — the login-CSRF echo the provider must return.
/// - `verifier` — the PKCE (RFC 7636) secret; only its S256
///   [`challenge`](Self::challenge) leaves the server on the redirect.
/// - `nonce` — the value the issuer must stamp into the `id_token`, which
///   binds the token to this authorize request (OIDC replay guard).
/// - `provider` — which configured provider this login went to (ADR-0069),
///   so every provider shares ONE callback URL. Empty = the default provider
///   (a flow minted before ADR-0069, still completing across a deploy).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginFlow {
    pub state: String,
    pub verifier: String,
    pub nonce: String,
    pub provider: String,
    /// Non-empty = a LINK flow (ADR-0069 §6), not a sign-in: the hex SHA-256
    /// of the session that started it. The callback links only into that same
    /// session, so a code cannot be replayed into someone else's account.
    pub link: String,
    /// Where the browser lands after a sign-in callback (ADR-0073 §10): a
    /// same-origin relative path that passed [`safe_next`]. Empty = `/`.
    /// Carried base64url so it can never contain the `.` separator.
    pub next: String,
    /// A link flow's expiry (Unix ms, ADR-0073): the callback refuses the
    /// link after it, and the link binding covers it, so a link begun under
    /// a step-up dies with that step-up. The 7th cookie part, decimal.
    pub link_expires_at: Option<i64>,
}

/// The longest `next` a login may carry: long enough for an OAuth
/// authorization request (`/oauth/authorize?client_id=…&redirect_uri=…&…`)
/// to survive the sign-in, and short enough that the state cookie, which
/// holds it base64url-encoded (a third larger) beside the other parts, stays
/// under the 4096 bytes browsers keep for one cookie.
pub const MAX_NEXT_LEN: usize = 2048;

/// `next` if it is a safe post-login landing: a relative path that starts
/// with `/`, not `//` (scheme-relative: another host), with no `\` (which
/// browsers fold into `/`), no control characters, at most
/// [`MAX_NEXT_LEN`] bytes. Anything else is `None` — never an open redirect.
pub fn safe_next(next: &str) -> Option<&str> {
    let ok = next.starts_with('/')
        && !next.starts_with("//")
        && !next.contains('\\')
        && !next.chars().any(|c| c.is_control())
        && next.len() <= MAX_NEXT_LEN;
    ok.then_some(next)
}

impl LoginFlow {
    /// Mint a fresh flow (high-entropy state, PKCE verifier, nonce).
    pub fn generate() -> Self {
        Self {
            state: random_urlsafe(),
            verifier: random_urlsafe(),
            nonce: random_urlsafe(),
            provider: String::new(),
            link: String::new(),
            next: String::new(),
            link_expires_at: None,
        }
    }

    /// The same flow, landing on `next` after the callback. An unsafe `next`
    /// (see [`safe_next`]) is dropped.
    pub fn with_next(mut self, next: &str) -> Self {
        self.next = safe_next(next).unwrap_or_default().to_string();
        self
    }

    /// The same flow, made a link with link component `link` (ADR-0069 §6;
    /// ADR-0073: the binding the guarded link POST minted), refused by the
    /// callback after `expires_at`.
    pub fn for_link(mut self, link: &str, expires_at: i64) -> Self {
        self.link = link.to_string();
        self.link_expires_at = Some(expires_at);
        self
    }

    /// The same flow, bound to `provider` (an `[a-z0-9-]+` id, so it can never
    /// carry the `.` separator).
    pub fn for_provider(mut self, provider: &str) -> Self {
        self.provider = provider.to_string();
        self
    }

    /// The PKCE `code_challenge`: base64url(SHA-256(verifier)), method `S256`.
    pub fn challenge(&self) -> String {
        b64url(Sha256::digest(self.verifier.as_bytes()).as_slice())
    }

    /// The opaque state-cookie value carrying the whole flow. Every component
    /// is base64url or a provider id, so `.` is an unambiguous separator.
    pub fn to_cookie(&self) -> String {
        let next = b64url(self.next.as_bytes());
        let expires = self
            .link_expires_at
            .map(|e| e.to_string())
            .unwrap_or_default();
        let parts = [
            self.state.as_str(),
            self.verifier.as_str(),
            self.nonce.as_str(),
            self.provider.as_str(),
            self.link.as_str(),
            next.as_str(),
            expires.as_str(),
        ];
        // Up to the last non-empty optional part (the first three always).
        let n = (3..parts.len())
            .rev()
            .find(|&i| !parts[i].is_empty())
            .map_or(3, |i| i + 1);
        parts[..n].join(".")
    }

    /// Parse the state cookie back. A single component is accepted as a
    /// state-only (pre-PKCE) flow so a login already in flight across a deploy
    /// still completes — with no verifier to replay and no nonce to check.
    pub fn from_cookie(v: &str) -> Option<Self> {
        let mut parts = v.split('.');
        let state = parts.next().filter(|s| !s.is_empty())?;
        let verifier = parts.next().unwrap_or_default();
        let nonce = parts.next().unwrap_or_default();
        let provider = parts.next().unwrap_or_default();
        let link = parts.next().unwrap_or_default();
        let next = parts.next().unwrap_or_default();
        let expires = parts.next().unwrap_or_default();
        if parts.next().is_some() {
            return None;
        }
        // The 7th part is a link flow's expiry: decimal Unix ms, or absent.
        let link_expires_at = if expires.is_empty() {
            None
        } else if expires.bytes().all(|b| b.is_ascii_digit()) {
            Some(expires.parse::<i64>().ok()?)
        } else {
            return None;
        };
        // The 6th part is base64url of a path that passed `safe_next` when
        // the flow began; re-checked here because a cookie is client input.
        let next = if next.is_empty() {
            String::new()
        } else {
            let raw = base64::Engine::decode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                next.as_bytes(),
            )
            .ok()?;
            let raw = String::from_utf8(raw).ok()?;
            safe_next(&raw)?.to_string()
        };
        Some(Self {
            state: state.to_string(),
            verifier: verifier.to_string(),
            nonce: nonce.to_string(),
            provider: provider.to_string(),
            link: link.to_string(),
            next,
            link_expires_at,
        })
    }

    /// The verifier to replay at the token endpoint, if this flow has one.
    pub fn verifier(&self) -> Option<&str> {
        Some(self.verifier.as_str()).filter(|v| !v.is_empty())
    }

    /// The nonce the `id_token` must carry, if this flow has one.
    pub fn nonce(&self) -> Option<&str> {
        Some(self.nonce.as_str()).filter(|v| !v.is_empty())
    }
}

/// The account an OAuth round-trip proved, and the access token the
/// provider issued with it, if any: what a link records org memberships
/// with once it has committed. The token stays in this module: no accessor,
/// not serialized, and redacted from `Debug`. A merge that waits for a
/// passkey stores only the identity ([`ProvenIdentity::without_token`]).
pub struct ProvenIdentity {
    identity: ProviderIdentity,
    access_token: Option<String>,
}

impl ProvenIdentity {
    /// An identity proved earlier, whose token was not kept: Forgejo cannot
    /// be asked for its orgs then, so their rows stay as they are; GitHub is
    /// asked with the installation tokens.
    pub fn without_token(identity: ProviderIdentity) -> Self {
        ProvenIdentity {
            identity,
            access_token: None,
        }
    }

    /// The proved account.
    pub fn identity(&self) -> &ProviderIdentity {
        &self.identity
    }
}

impl std::fmt::Debug for ProvenIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProvenIdentity")
            .field("identity", &self.identity)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[redacted]"),
            )
            .finish()
    }
}

/// The redirect policy of every client that carries sign-in secrets: at
/// most 10 redirects, as reqwest's default, and none that
/// [`redirect_allowed`] refuses.
pub(crate) fn no_redirect_to_plain_http() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        // reqwest lists the request's own URL first.
        let first = attempt.previous().first().map(|u| u.as_str());
        if attempt.previous().len() > 10 {
            attempt.error("too many redirects")
        } else if !redirect_allowed(first.unwrap_or_default(), attempt.url().as_str()) {
            attempt.error("redirect to plain http off loopback")
        } else {
            attempt.follow()
        }
    })
}

/// Whether a request that started at `first` may follow a redirect to
/// `next`: not to plain http off loopback unless `first` was already that
/// (which boot allows only under `SCARAB_OAUTH_ALLOW_HTTP`). A token endpoint
/// answering 307 or 308 makes reqwest send the same body again, client secret
/// included, to wherever it points.
fn redirect_allowed(first: &str, next: &str) -> bool {
    !is_plain_http_off_loopback(next) || is_plain_http_off_loopback(first)
}

/// Whether the key set at `jwks_uri` may be fetched for `issuer`: not over
/// plain http off loopback unless the issuer is too. The issuer passed the
/// boot check; a key set read in the clear can be swapped, and every
/// id_token it verifies forged.
fn jwks_uri_allowed(issuer: &str, jwks_uri: &str) -> bool {
    !is_plain_http_off_loopback(jwks_uri) || is_plain_http_off_loopback(issuer)
}

/// `url` for an error or a log line: no user name, password, query or
/// fragment, which can carry credentials.
fn url_shown(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => "a URL that does not parse".to_string(),
    }
}

/// [`Authenticator`] over a configured OAuth/OIDC provider.
pub struct OAuthAuthenticator {
    cfg: OAuthConfig,
    http: reqwest::Client,
    /// The issuer's signing keys, `kid` → `(n, e)`, fetched lazily via OIDC
    /// discovery on the first `id_token` and refetched when a `kid` is unknown
    /// (that is what key rotation looks like from here).
    jwks: RwLock<HashMap<String, (String, String)>>,
    /// Where a sign-in is pinned to a Principal (ADR-0069). `None` (unit
    /// tests, dev) maps claims straight to a subject with no record kept —
    /// and therefore with none of the recycled-login protection.
    identities: Option<Arc<dyn IdentityStore>>,
    /// Records, at each sign-in, the orgs the person belongs to on the
    /// forge (git-bug 205c39b). `None` = not recorded (no forge, or a test).
    forge_org_memberships: Option<ForgeOrgMemberships>,
    /// What a sign-in takes away from someone the forge says left an org
    /// (flow audit 0.14.0 M9). `None` = nothing is taken away.
    left_org: Option<Arc<LeftOrg>>,
    /// Brings back a removed person whom the owners list names. `None` =
    /// whoever was removed stays out.
    person_access: Option<Arc<PersonAccess>>,
}

impl OAuthAuthenticator {
    pub fn new(cfg: OAuthConfig) -> Self {
        Self {
            cfg,
            // A sign-in waits on these calls (token exchange, JWKS): a
            // provider that hangs fails the sign-in instead of holding it.
            http: reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(30))
                .redirect(no_redirect_to_plain_http())
                .build()
                .expect("build the sign-in HTTP client"),
            jwks: RwLock::new(HashMap::new()),
            identities: None,
            forge_org_memberships: None,
            left_org: None,
            person_access: None,
        }
    }

    /// This provider's stable id (ADR-0069).
    pub fn provider_id(&self) -> &str {
        &self.cfg.provider_id
    }

    /// The login button's label.
    pub fn name(&self) -> &str {
        &self.cfg.name
    }

    /// Do people sign in with this provider? `false` = link-only: accounts
    /// on it are linked to someone already signed in, and
    /// [`exchange`](Self::exchange) refuses.
    pub fn login(&self) -> bool {
        self.cfg.login
    }

    /// Does this provider mint the pre-ADR-0069 bare ids (the default one)?
    pub fn unqualified_ids(&self) -> bool {
        self.cfg.unqualified_ids
    }

    /// The forge instance this provider's identities are accounts on
    /// (ADR-0069 §5), trailing `/` trimmed — compare to a connection's
    /// `base_url` the same way.
    pub fn forge_url(&self) -> Option<&str> {
        self.cfg.forge_url.as_deref()
    }

    /// The handle a new Principal for a forge account would be minted under —
    /// for a forge import, which knows only `(id, login)`. On a forge the
    /// legacy subject IS the login (no OIDC `sub`).
    pub fn base_handle_for_forge_account(&self, identity: &ProviderIdentity) -> String {
        self.base_handle(identity, &identity.handle)
    }

    /// Pin every sign-in through `store` (ADR-0069): the Principal is the one
    /// holding `(provider, external_id)`, never whoever's id the handle spells.
    pub fn with_identities(mut self, store: Arc<dyn IdentityStore>) -> Self {
        self.identities = Some(store);
        self
    }

    /// At each sign-in, ask the forge which orgs the person belongs to and
    /// record each Scarab org one of `connections` serves for them
    /// (git-bug 205c39b). GitHub is asked through each connection's adapter
    /// from `adapters`, with its installation token. Only a provider with a
    /// `forge_url` and an identity store records anything.
    pub fn with_forge_org_memberships(
        mut self,
        connections: Arc<dyn scarab_forge::ForgeConnectionStore>,
        adapters: Arc<dyn scarab_forge::ForgeAdapters>,
    ) -> Self {
        self.forge_org_memberships = Some(ForgeOrgMemberships::new(connections, adapters));
        self
    }

    /// When a sign-in's check finds that the person left an org they had a
    /// membership row for, take away what they held there ([`LeftOrg`]).
    pub fn with_left_org(mut self, left_org: Arc<LeftOrg>) -> Self {
        self.left_org = Some(left_org);
        self
    }

    /// A sign-in of a removed person whom the owners list names restores them
    /// ([`PersonAccess`]).
    pub fn with_person_access(mut self, access: Arc<PersonAccess>) -> Self {
        self.person_access = Some(access);
        self
    }

    /// The provider authorize URL the browser is sent to (`GET /v1/auth/login`),
    /// carrying the login-CSRF `state`, the PKCE `code_challenge` (S256), and —
    /// in OIDC mode — the `nonce` the `id_token` must echo.
    pub fn authorize_redirect(&self, redirect_uri: &str, flow: &LoginFlow) -> String {
        let q = percent_encode;
        let mut url = format!(
            "{}?response_type=code&client_id={}&redirect_uri={}&state={}\
             &code_challenge={}&code_challenge_method=S256",
            self.cfg.authorize_url,
            q(&self.cfg.client_id),
            q(redirect_uri),
            q(&flow.state),
            q(&flow.challenge()),
        );
        if !self.cfg.scopes.is_empty() {
            url.push_str(&format!("&scope={}", q(&self.cfg.scopes)));
        }
        // A nonce is only meaningful where an id_token is verified.
        if self.cfg.oidc_issuer.is_some() && !flow.nonce.is_empty() {
            url.push_str(&format!("&nonce={}", q(&flow.nonce)));
        }
        url
    }

    /// Exchange an authorization `code` for the provider identity and map it to
    /// a [`Principal`], replaying the authorize request's `redirect_uri` and
    /// the browser flow's PKCE `verifier`, and checking the `id_token` against
    /// its `expected_nonce`.
    ///
    /// `redirect_uri` must be byte-identical to the one sent to
    /// [`authorize_redirect`](Self::authorize_redirect): RFC 6749 §4.1.3
    /// requires it whenever the authorize request carried one. GitHub does not
    /// enforce that; Authentik does, and refuses the client (`invalid_client`)
    /// before it even looks at the code.
    ///
    /// All three are `Option` because the API/CLI `POST /v1/auth/login` path
    /// has no browser flow to carry them ([`Authenticator::authenticate`]
    /// passes `None`s) — they are threaded through, never assumed.
    ///
    /// The one way a sign-in reaches the identity store, so the one place a
    /// link-only provider is refused: before the code is sent anywhere, so a
    /// forged callback costs the provider nothing.
    pub async fn exchange(
        &self,
        code: &str,
        redirect_uri: Option<&str>,
        verifier: Option<&str>,
        expected_nonce: Option<&str>,
    ) -> Result<Principal, IdentityError> {
        if !self.cfg.login {
            return Err(IdentityError::LinkOnly(self.cfg.provider_id.clone()));
        }
        let (claims, from_id_token, access_token) = self
            .exchange_claims(code, redirect_uri, verifier, expected_nonce)
            .await?;
        let (identity, legacy) = self.identity_from(&claims, from_id_token)?;
        let principal = self.principal_for(&identity, &legacy).await?;
        let proven = ProvenIdentity {
            identity,
            access_token,
        };
        self.record_memberships(&proven, &principal.subject).await;
        Ok(principal)
    }

    /// Record the orgs `principal` belongs to on this provider's forge,
    /// through the account `proven` proved: at a sign-in, and once a link
    /// of that account has committed. Forgejo is asked with the proof's
    /// access token, GitHub with each connection's installation token; a
    /// forge that cannot be asked keeps the rows it holds. Only a provider
    /// with a `forge_url`, an identity store and the forge check wired
    /// records anything. Bounded by the forge check's deadline. Never fails
    /// the caller:
    /// [`ForgeOrgMemberships::record`] logs what goes wrong.
    pub(crate) async fn record_memberships(&self, proven: &ProvenIdentity, principal: &str) {
        if let (Some(memberships), Some(store), Some(forge_url)) = (
            self.forge_org_memberships.as_ref(),
            self.identities.as_deref(),
            self.cfg.forge_url.as_deref(),
        ) {
            memberships
                .record(
                    store,
                    self.left_org.as_deref(),
                    forge_url,
                    forge_orgs::SignedIn {
                        account: &proven.identity,
                        principal,
                        token: proven.access_token.as_deref(),
                    },
                    now_ms(),
                )
                .await;
        }
    }

    /// The account an authorization `code` proves — WITHOUT signing anyone in
    /// (ADR-0069 §6 linking): the caller is already signed in, and this proves
    /// they also control this provider's account.
    pub async fn exchange_identity(
        &self,
        code: &str,
        redirect_uri: Option<&str>,
        verifier: Option<&str>,
        expected_nonce: Option<&str>,
    ) -> Result<ProvenIdentity, IdentityError> {
        let (claims, from_id_token, access_token) = self
            .exchange_claims(code, redirect_uri, verifier, expected_nonce)
            .await?;
        Ok(ProvenIdentity {
            identity: self.identity_from(&claims, from_id_token)?.0,
            access_token,
        })
    }

    /// Code → verified claims, whether they came from a verified
    /// `id_token` (else userinfo), and the access token the provider issued,
    /// if any (what Forgejo's org list is asked with).
    async fn exchange_claims(
        &self,
        code: &str,
        redirect_uri: Option<&str>,
        verifier: Option<&str>,
        expected_nonce: Option<&str>,
    ) -> Result<(serde_json::Value, bool, Option<String>), IdentityError> {
        let mut pairs: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", &self.cfg.client_id),
            ("client_secret", &self.cfg.client_secret),
        ];
        if let Some(r) = redirect_uri.filter(|r| !r.is_empty()) {
            pairs.push(("redirect_uri", r));
        }
        // PKCE (RFC 7636): the provider recomputes S256(verifier) and compares
        // it to the challenge it stored at authorize time.
        if let Some(v) = verifier.filter(|v| !v.is_empty()) {
            pairs.push(("code_verifier", v));
        }
        let form = pairs
            .iter()
            .map(|(k, v)| format!("{k}={}", percent_encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        let token_resp = self
            .http
            .post(&self.cfg.token_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form)
            .send()
            .await
            .map_err(|e| IdentityError::Issuance(format!("token endpoint: {}", e.without_url())))?;
        if !token_resp.status().is_success() {
            let status = token_resp.status();
            let why = oauth_error(token_resp).await;
            tracing::warn!(provider = %self.cfg.provider_id, %status, error = %why, "OAuth token endpoint refused the code exchange");
            return Err(IdentityError::AuthFailed);
        }
        let token = read_json(token_resp)
            .await
            .map_err(|e| IdentityError::Issuance(format!("token body: {e}")))?;

        // OIDC mode with an id_token: the token IS the assertion. Verify it and
        // prefer its claims; a bad one fails the login outright — falling back
        // to userinfo here would make the verification decorative.
        let access = token
            .get("access_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from);
        let id_token = token
            .get("id_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        if let (Some(issuer), Some(id_token)) = (self.cfg.oidc_issuer.as_deref(), id_token) {
            let claims = self.verify_id_token(id_token, issuer).await?;
            if let Some(expected) = expected_nonce.filter(|n| !n.is_empty()) {
                let got = claims.get("nonce").and_then(|v| v.as_str());
                if got != Some(expected) {
                    return Err(IdentityError::AuthFailed);
                }
            }
            return Ok((claims, true, access));
        }

        let Some(bearer) = access.as_deref() else {
            return Err(IdentityError::AuthFailed);
        };
        let user_resp = self
            .http
            .get(&self.cfg.userinfo_url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "scarab")
            .bearer_auth(bearer)
            .send()
            .await
            .map_err(|e| {
                IdentityError::Issuance(format!("userinfo endpoint: {}", e.without_url()))
            })?;
        if !user_resp.status().is_success() {
            let status = user_resp.status();
            let why = oauth_error(user_resp).await;
            tracing::warn!(provider = %self.cfg.provider_id, %status, error = %why, "OAuth userinfo endpoint refused the access token");
            return Err(IdentityError::AuthFailed);
        }
        let user = read_json(user_resp)
            .await
            .map_err(|e| IdentityError::Issuance(format!("userinfo body: {e}")))?;
        Ok((user, false, access))
    }

    /// Read who signed in out of provider claims (ADR-0069 §1): the
    /// [`ProviderIdentity`] keyed by the provider's **immutable** id, plus the
    /// legacy subject an `unqualified_ids` provider keeps minting.
    ///
    /// - `external_id`: OIDC `sub`, else the numeric `id` (GitHub/Forgejo
    ///   `/user`). Never `login` — a login is released on rename.
    /// - `handle`: from a verified `id_token`, the verified email (else `sub`);
    ///   from userinfo, the forge `login` (else verified email). Never
    ///   `preferred_username`, which some IdPs let users edit.
    /// - legacy: `sub` → `login` → `id`, exactly the pre-ADR-0069 subject.
    fn identity_from(
        &self,
        claims: &serde_json::Value,
        from_id_token: bool,
    ) -> Result<(ProviderIdentity, String), IdentityError> {
        let sub = claim_str(claims, "sub");
        let login = claim_str(claims, "login");
        let id = claim_str(claims, "id");
        let external_id = sub
            .clone()
            .or_else(|| id.clone())
            .ok_or(IdentityError::AuthFailed)?;
        let legacy = sub
            .clone()
            .or_else(|| login.clone())
            .or_else(|| id.clone())
            .ok_or(IdentityError::AuthFailed)?;
        let email = verified_email(claims);
        let handle = if from_id_token {
            email.clone().or(sub)
        } else {
            login.or_else(|| email.clone())
        }
        .unwrap_or_default();
        let display_name = claims
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from);
        let identity = ProviderIdentity {
            provider: self.cfg.provider_id.clone(),
            external_id,
            handle,
            email: email.clone().or_else(|| claim_str(claims, "email")),
            email_verified: email.is_some(),
            display_name,
        };
        Ok((identity, legacy))
    }

    /// The handle a new Principal for `identity` is minted under (ADR-0069 §2).
    fn base_handle(&self, identity: &ProviderIdentity, legacy: &str) -> String {
        scarab_identity::base_handle(identity, self.cfg.unqualified_ids.then_some(legacy))
    }

    /// Whether this provider's sign-ins may adopt a legacy placeholder
    /// (ADR-0080 §6): only an `unqualified_ids` provider produces the bare
    /// strings the pre-0052 server stored.
    pub fn placeholder_rule(&self) -> scarab_identity::Placeholder {
        if self.cfg.unqualified_ids {
            scarab_identity::Placeholder::AdoptExact
        } else {
            scarab_identity::Placeholder::Never
        }
    }

    /// Map provider claims to a [`Principal`] **without** an identity store:
    /// the subject is the would-be minted handle, unpinned. Roles are the C1
    /// bootstrap: configured owners get `Owner`, everyone else `Viewer`.
    #[cfg(test)]
    fn principal_from(&self, claims: &serde_json::Value) -> Result<Principal, IdentityError> {
        let (identity, legacy) = self.identity_from(claims, false)?;
        let handle = self.base_handle(&identity, &legacy);
        Ok(self.principal_with(handle.clone(), handle, &identity, &[]))
    }

    /// Map a provider identity to a [`Principal`], pinned through the identity
    /// store when one is wired (ADR-0069). Its `subject` is the Principal's
    /// id and `handle` its handle (ADR-0080). A person whose access was removed
    /// is refused, unless the owners list names them (ADR-0111 §3).
    async fn principal_for(
        &self,
        identity: &ProviderIdentity,
        legacy: &str,
    ) -> Result<Principal, IdentityError> {
        let base = self.base_handle(identity, legacy);
        let Some(store) = &self.identities else {
            return Ok(self.principal_with(base.clone(), base, identity, &[]));
        };
        let sign_in = || store.sign_in(identity, &base, self.placeholder_rule(), now_ms());
        let person = sign_in().await?;
        let aliases: Vec<String> = store
            .aliases_of(&person.id)
            .await?
            .into_iter()
            .flat_map(|a| [a.id, a.handle])
            .collect();
        let removed = person.removed_at.is_some();
        let principal = self.principal_with(person.id, person.handle, identity, &aliases);
        if removed {
            let named = principal.roles.contains(&Role::Owner);
            let Some(access) = self.person_access.as_ref().filter(|_| named) else {
                return Err(IdentityError::AccessRemoved);
            };
            access.readmit_owner(&principal.subject, now_ms()).await?;
            // The first one recorded nothing about a removed person.
            sign_in().await?;
        }
        Ok(principal)
    }

    /// `aliases`: the ids and handles of Principals folded into this one by a
    /// merge (ADR-0069 §6) — an owners entry naming one of them still means
    /// this person.
    fn principal_with(
        &self,
        id: String,
        handle: String,
        identity: &ProviderIdentity,
        aliases: &[String],
    ) -> Principal {
        let verified = identity
            .email
            .as_deref()
            .filter(|_| identity.email_verified);
        let names: Vec<&str> = [id.as_str(), handle.as_str()]
            .into_iter()
            .chain(aliases.iter().map(String::as_str))
            .collect();
        let role = if self.is_owner(&names, verified) {
            Role::Owner
        } else {
            Role::Viewer
        };
        Principal {
            subject: id,
            handle,
            display_name: identity.display_name.clone(),
            roles: vec![role],
        }
    }

    /// The configured bootstrap owners entries (ids, or matchers by verified
    /// email) — counted as admins by the ADR-0073 Org security summary.
    pub fn owners(&self) -> &[String] {
        &self.cfg.owners
    }

    /// The C1 global bootstrap role `subject` holds **right now**, decided by
    /// subject match against the configured owners (ADR-0049 amendment).
    ///
    /// Deliberately narrower than [`principal_for`](Self::principal_for)'s
    /// login-time decision, in two ways that can only ever return *less*
    /// authority. It does not honour an owner entry that matched a VERIFIED
    /// EMAIL: the stored email is as old as the person's last sign-in, and a
    /// token outlives a sign-in by months. (A session lasts 24 hours, so it
    /// may: `auth::roles::is_install_owner`.) And it never returns the blanket
    /// `Viewer` login hands every human: a machine credential has no business
    /// inheriting a read of the whole install.
    ///
    /// Used to resolve an API token owner's live global role on each request —
    /// and, by the mint endpoint, to bound the grant. Sharing one function
    /// across both keeps "what you were allowed to mint" and "what the token
    /// will actually do" the same answer: an email-matched owner is told at
    /// mint that they need a binding, rather than being handed a token that
    /// silently holds nothing.
    ///
    /// `names`: the Principal's id and handle, and those of the Principals
    /// merged into it — an owners entry is typed as a handle, and may be an
    /// id (ADR-0080 §4).
    pub fn bootstrap_owner_role(&self, names: &[&str]) -> Option<Role> {
        self.cfg
            .owners
            .iter()
            .any(|o| names.contains(&o.as_str()))
            .then_some(Role::Owner)
    }

    /// An owner entry matches the Principal id **or** a VERIFIED email
    /// (ADR-0049 amendment, scoped per provider by ADR-0069): with a real OIDC
    /// issuer `sub` is an opaque per-client id, so id-only bootstrap means
    /// pasting UUIDs before anyone can administer anything. Email is only ever
    /// a *matcher*, and only when THIS provider asserts `email_verified`:
    ///
    /// - `<provider>:<email>` matches only when `<provider>` is this one —
    ///   otherwise the weakest IdP willing to call an address verified would
    ///   mint a global Owner;
    /// - a bare email matches any provider, which boot permits only when there
    ///   is exactly one.
    ///
    /// `names`: the Principal's id and handle (and its aliases'); an entry
    /// matches either form (ADR-0080 §4).
    fn is_owner(&self, names: &[&str], verified_email: Option<&str>) -> bool {
        self.entries_name(&self.cfg.owners, names, verified_email)
    }

    /// Whether one of the owners `entries` names somebody of these names, or
    /// whose email this provider verified.
    pub(crate) fn entries_name(
        &self,
        entries: &[String],
        names: &[&str],
        verified_email: Option<&str>,
    ) -> bool {
        entries.iter().any(|o| {
            names.contains(&o.as_str())
                || verified_email.is_some_and(|email| {
                    let (provider, addr) = owner_entry_email(o);
                    provider.is_none_or(|p| p == self.cfg.provider_id)
                        && addr.eq_ignore_ascii_case(email)
                })
        })
    }

    /// [`is_owner`](Self::is_owner), for the step-up reset's "is the target
    /// an install-wide owner?" (ADR-0073 §10) — the one owners matcher.
    pub(crate) fn matches_owner(&self, names: &[&str], verified_email: Option<&str>) -> bool {
        self.is_owner(names, verified_email)
    }

    /// Verify an `id_token`: RS256 signature against the issuer's JWKS, plus
    /// `exp`, `iss` and `aud`, each required (`set_issuer`/`set_audience`
    /// alone only reject a claim that is present and differs), `nbf` when
    /// present, and OIDC Core 3.1.3.7's `azp`: required and equal to
    /// `client_id` when `aud` names more than one audience, and equal to it
    /// whenever present.
    ///
    /// jsonwebtoken 10 refuses a JOSE header with a custom field that is not a
    /// string (9.x ignored it), in `decode_header` and again inside `decode`.
    /// So the header is read here into [`IdTokenHeader`] (only `alg`, `kid`,
    /// `crit`), and the check runs in two jsonwebtoken calls:
    ///
    /// 1. `crypto::verify` checks the RS256 signature over the token's own
    ///    signing input (`header.payload`, as sent). The algorithm is fixed
    ///    here, never taken from the header.
    /// 2. `decode` checks the claims of that same payload under a minimal
    ///    `{"alg":"RS256"}` header, with its signature check turned off. That
    ///    is sound only because step 1 already passed: the payload and the
    ///    signature are the bytes step 1 verified, only the header is swapped.
    async fn verify_id_token(
        &self,
        token: &str,
        issuer: &str,
    ) -> Result<serde_json::Value, IdentityError> {
        let parts = IdTokenParts::split(token)
            .ok_or_else(|| self.refused(issuer, None, "not a JWS with a readable header", None))?;
        let kid = parts.header.kid.as_deref();
        // Fail closed on anything but RS256 — `none`/HMAC would let the token
        // be forged with data the caller controls. A `crit` header names
        // extensions the reader must understand; this reader understands none.
        if parts.header.alg != "RS256" {
            return Err(self.refused(issuer, kid, "header alg is not RS256", None));
        }
        if parts.header.crit.is_some() {
            return Err(self.refused(issuer, kid, "header names crit extensions", None));
        }
        let (n, e) = match self.cached_jwk(kid).await {
            Some(k) => k,
            None => {
                self.refresh_jwks(issuer).await?;
                self.cached_jwk(kid).await.ok_or_else(|| {
                    self.refused(
                        issuer,
                        kid,
                        "no RS256 signing key in the JWKS has this kid",
                        None,
                    )
                })?
            }
        };
        let key = DecodingKey::from_rsa_components(&n, &e)
            .map_err(|_| self.refused(issuer, kid, "the JWKS key is not a valid RSA key", None))?;
        let signed = jsonwebtoken::crypto::verify(
            parts.signature,
            parts.signing_input.as_bytes(),
            &key,
            Algorithm::RS256,
        )
        .unwrap_or(false);
        if !signed {
            return Err(self.refused(issuer, kid, "the RS256 signature does not verify", None));
        }
        let mut validation = Validation::new(Algorithm::RS256);
        // The signature was checked above, over the header as sent; `decode`
        // sees a rewritten header, so its own signature check would fail.
        // Deprecated for `dangerous::insecure_decode`, which checks no claims;
        // this keeps jsonwebtoken's `exp`/`iss`/`aud` checks.
        #[allow(deprecated)]
        validation.insecure_disable_signature_validation();
        // Issuers differ on the trailing slash; accept the configured form and
        // its trimmed twin, nothing else.
        let trimmed = issuer.trim_end_matches('/').to_string();
        validation.set_issuer(&[issuer.to_string(), trimmed]);
        validation.set_audience(std::slice::from_ref(&self.cfg.client_id));
        // A token missing one of these, or with one that does not parse (a
        // numeric `aud`), is refused rather than passed unchecked.
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.validate_exp = true;
        validation.validate_nbf = true;
        let claims_only = format!(
            "{}.{}.{}",
            b64url(br#"{"alg":"RS256"}"#),
            parts.payload,
            parts.signature
        );
        let data = match decode::<serde_json::Value>(&claims_only, &key, &validation) {
            Ok(data) => data,
            Err(e) => {
                // The signature verified, so the payload is the issuer's.
                let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(parts.payload)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
                let why = format!("claim check failed: {}", claim_failure(e.kind()));
                return Err(self.refused(issuer, kid, &why, claims.as_ref()));
            }
        };
        if !authorized_party_ok(&data.claims, &self.cfg.client_id) {
            let why = "azp is missing for several audiences, or is not this client";
            return Err(self.refused(issuer, kid, why, Some(&data.claims)));
        }
        Ok(data.claims)
    }

    /// Log why an `id_token` was refused, then answer `AuthFailed`. The log
    /// names the check, the issuer and the `kid`, and of the claims only
    /// `iss`, `aud` and `azp`: never the token or any other claim. A token
    /// reaches here only from the token endpoint, after a code exchange, so
    /// these lines cannot be sent at will and are not rate-limited.
    fn refused(
        &self,
        issuer: &str,
        kid: Option<&str>,
        why: &str,
        claims: Option<&serde_json::Value>,
    ) -> IdentityError {
        let claim = |name: &str| {
            let shown = claims
                .and_then(|c| c.get(name))
                .map(|v| v.to_string())
                .unwrap_or_default();
            shown.chars().take(200).collect::<String>()
        };
        tracing::warn!(
            provider = %self.cfg.provider_id,
            issuer,
            kid = kid.unwrap_or_default(),
            token_iss = %claim("iss"),
            token_aud = %claim("aud"),
            token_azp = %claim("azp"),
            reason = why,
            "OIDC id_token refused"
        );
        IdentityError::AuthFailed
    }

    /// The cached `(n, e)` for a `kid`. A token with no `kid` resolves only when
    /// the issuer publishes exactly one key (no ambiguity to guess through).
    async fn cached_jwk(&self, kid: Option<&str>) -> Option<(String, String)> {
        let keys = self.jwks.read().await;
        match kid {
            Some(kid) => keys.get(kid).cloned(),
            None if keys.len() == 1 => keys.values().next().cloned(),
            None => None,
        }
    }

    /// Fetch the issuer's JWKS through OIDC discovery and replace the cache.
    async fn refresh_jwks(&self, issuer: &str) -> Result<(), IdentityError> {
        let discovery_url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let discovery: serde_json::Value = self.fetch_json(&discovery_url).await?;
        let jwks_uri = discovery
            .get("jwks_uri")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                IdentityError::Issuance(format!("{}: no jwks_uri", url_shown(&discovery_url)))
            })?
            .to_string();
        if !jwks_uri_allowed(issuer, &jwks_uri) {
            return Err(IdentityError::Issuance(format!(
                "{}: jwks_uri is plain http off loopback, the issuer is not",
                url_shown(&discovery_url)
            )));
        }
        let jwks: serde_json::Value = self.fetch_json(&jwks_uri).await?;
        let mut keys = HashMap::new();
        for k in jwks
            .get("keys")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let kty = k.get("kty").and_then(|v| v.as_str()).unwrap_or_default();
            let (Some(n), Some(e)) = (
                k.get("n").and_then(|v| v.as_str()),
                k.get("e").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            // Only RSA signing keys: a key marked for encryption, or for
            // another algorithm, never verifies an id_token.
            let field = |name: &str| k.get(name).and_then(|v| v.as_str());
            if kty != "RSA"
                || field("use").is_some_and(|u| u != "sig")
                || field("alg").is_some_and(|a| a != "RS256")
            {
                continue;
            }
            let kid = k
                .get("kid")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            keys.insert(kid, (n.to_string(), e.to_string()));
        }
        if keys.is_empty() {
            return Err(IdentityError::Issuance(format!(
                "{}: no RSA signing keys",
                url_shown(&jwks_uri)
            )));
        }
        *self.jwks.write().await = keys;
        Ok(())
    }

    async fn fetch_json(&self, url: &str) -> Result<serde_json::Value, IdentityError> {
        let resp = self
            .http
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::USER_AGENT, "scarab")
            .send()
            .await
            .map_err(|e| {
                IdentityError::Issuance(format!("{}: {}", url_shown(url), e.without_url()))
            })?;
        if !resp.status().is_success() {
            return Err(IdentityError::Issuance(format!(
                "{}: HTTP {}",
                url_shown(url),
                resp.status()
            )));
        }
        read_json(resp)
            .await
            .map_err(|e| IdentityError::Issuance(format!("{}: {e}", url_shown(url))))
    }
}

/// Which claim check failed, by name only: a JSON or base64 error's text
/// can quote a claim's value, so it is not logged.
fn claim_failure(kind: &jsonwebtoken::errors::ErrorKind) -> String {
    use jsonwebtoken::errors::ErrorKind as K;
    match kind {
        K::MissingRequiredClaim(c) => format!("required claim {c} is missing or unreadable"),
        K::InvalidClaimFormat(c) => format!("claim {c} has the wrong type"),
        K::ExpiredSignature => "exp is in the past".into(),
        K::ImmatureSignature => "nbf is in the future".into(),
        K::InvalidIssuer => "iss is not the configured issuer".into(),
        K::InvalidAudience => "aud does not name this client".into(),
        K::InvalidToken | K::Base64(_) | K::Json(_) | K::Utf8(_) => {
            "the payload is not a JSON object".into()
        }
        _ => "another check".into(),
    }
}

/// OIDC Core 3.1.3.7 (rules 4 and 5): an `id_token` whose `aud` names more
/// than one audience must carry `azp`, and an `azp`, when present, must be
/// this client's id.
fn authorized_party_ok(claims: &serde_json::Value, client_id: &str) -> bool {
    let several_audiences = claims
        .get("aud")
        .and_then(|a| a.as_array())
        .is_some_and(|a| a.len() > 1);
    match claims.get("azp") {
        Some(azp) => azp.as_str() == Some(client_id),
        None => !several_audiences,
    }
}

/// The JOSE header fields an `id_token` check reads. Any other field, of any
/// JSON type, is ignored.
#[derive(serde::Deserialize)]
struct IdTokenHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(default)]
    crit: Option<serde_json::Value>,
}

/// A compact JWS split into its three segments, with the header read.
struct IdTokenParts<'a> {
    header: IdTokenHeader,
    /// `header.payload` exactly as sent: what the signature covers.
    signing_input: &'a str,
    payload: &'a str,
    signature: &'a str,
}

impl<'a> IdTokenParts<'a> {
    /// `None` unless the token has exactly three segments and the first is
    /// base64url JSON with a string `alg`.
    fn split(token: &'a str) -> Option<Self> {
        let mut segments = token.split('.');
        let (Some(header), Some(payload), Some(signature), None) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) else {
            return None;
        };
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(header)
            .ok()?;
        Some(Self {
            header: serde_json::from_slice(&json).ok()?,
            signing_input: &token[..header.len() + 1 + payload.len()],
            payload,
            signature,
        })
    }
}

/// A claim as a plain string: a JSON string as-is, a number in decimal. The
/// pre-ADR-0069 mapping used `Value::to_string`, which kept the quotes of a
/// string-typed `id` (`"\"123\""`).
fn claim_str(claims: &serde_json::Value, key: &str) -> Option<String> {
    match claims.get(key)? {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// The `email` claim, but only when the provider asserts it is verified.
/// `email_verified` is a bool in OIDC; some issuers stringify it, and nothing
/// else counts as verified (a missing claim never does).
fn verified_email(claims: &serde_json::Value) -> Option<String> {
    let verified = match claims.get("email_verified") {
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    };
    if !verified {
        return None;
    }
    claims
        .get("email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

#[async_trait]
impl Authenticator for OAuthAuthenticator {
    /// The API/CLI shape (`POST /v1/auth/login`): no browser flow, hence no
    /// redirect URI to replay, no PKCE verifier and no nonce to check. Callers that *do* have one (the
    /// browser callback, or a CLI that ran its own authorize) use
    /// [`OAuthAuthenticator::exchange`] directly.
    async fn authenticate(&self, credential: &str) -> Result<Principal, IdentityError> {
        self.exchange(credential, None, None, None).await
    }
}

/// The owners entries nobody has signed in as, each once: they name an account
/// only by a login, so the first person to sign in with that login becomes an
/// Owner of every Org. An entry that can only match a verified email is left
/// out. One store read.
pub(crate) async fn owners_nobody_signed_in_as(
    identities: &dyn scarab_identity::IdentityStore,
    entries: &[String],
) -> Result<Vec<String>, scarab_identity::IdentityError> {
    let mut entries = entries.to_vec();
    entries.sort();
    entries.dedup();
    let people = identities.lookup_many(&entries).await?;
    entries.retain(|entry| {
        !is_email_owner_entry(entry)
            && !people.iter().any(|p| {
                (p.id == *entry || p.handle == *entry)
                    && (p.claimed_at.is_some() || p.merged_into.is_some())
            })
    });
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Someone who signed in, and an email entry, need no warning.
    #[tokio::test]
    async fn owners_entries_nobody_signed_in_as_are_named() {
        let ids = scarab_testkit::InMemoryIdentities::new();
        ids.seed(
            "alice",
            &ProviderIdentity {
                provider: "default".into(),
                external_id: "1".into(),
                handle: "alice".into(),
                email: None,
                email_verified: false,
                display_name: None,
            },
        );
        ids.seed_placeholder("kept");
        let entries = ["alice", "alcie", "kept", "okta:ada@example.com", "alcie"].map(String::from);
        let named = owners_nobody_signed_in_as(&ids, &entries).await.unwrap();
        assert_eq!(named, ["alcie", "kept"]);
    }

    /// The RFC 7636 appendix-B test vector — proves the challenge is
    /// base64url(SHA-256(ascii(verifier))) and not something a provider will
    /// silently reject.
    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        let flow = LoginFlow {
            state: "s".into(),
            verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into(),
            nonce: "n".into(),
            provider: String::new(),
            link: String::new(),
            next: String::new(),
            link_expires_at: None,
        };
        assert_eq!(
            flow.challenge(),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    /// A request that started on https or loopback never follows a
    /// redirect to plain http off loopback; one the operator pointed at
    /// plain http (SCARAB_OAUTH_ALLOW_HTTP) may stay there.
    #[test]
    fn redirects_never_downgrade_to_plain_http_off_loopback() {
        let https = "https://idp.example/token";
        let off = "http://idp.example/token";
        let local = "http://127.0.0.1:9/token";
        assert!(redirect_allowed(https, "https://other.example/token"));
        assert!(redirect_allowed(https, local));
        assert!(!redirect_allowed(https, off));
        assert!(!redirect_allowed(local, off));
        assert!(redirect_allowed(off, "http://other.example/token"));
    }

    #[test]
    fn a_key_set_is_read_in_the_clear_only_for_a_plain_http_issuer() {
        assert!(jwks_uri_allowed(
            "https://idp.example",
            "https://idp.example/keys"
        ));
        assert!(!jwks_uri_allowed(
            "https://idp.example",
            "http://idp.example/keys"
        ));
        assert!(!jwks_uri_allowed(
            "http://localhost:5556",
            "http://idp.example/keys"
        ));
        assert!(jwks_uri_allowed(
            "http://idp.example",
            "http://idp.example/keys"
        ));
    }

    #[test]
    fn urls_in_errors_carry_no_credentials() {
        assert_eq!(
            url_shown("https://user:pw@idp.example/keys?token=t#f"),
            "https://idp.example/keys"
        );
        assert_eq!(url_shown("not a url"), "a URL that does not parse");
    }

    #[test]
    fn login_flow_round_trips_through_one_cookie() {
        let flow = LoginFlow::generate();
        assert_eq!(
            LoginFlow::from_cookie(&flow.to_cookie()),
            Some(flow.clone())
        );
        assert_eq!(flow.verifier(), Some(flow.verifier.as_str()));
        assert_eq!(flow.nonce(), Some(flow.nonce.as_str()));
        // Every component is high-entropy base64url, so `.` stays a separator.
        assert_eq!(flow.to_cookie().split('.').count(), 3);
        assert_ne!(flow.state, flow.verifier);
    }

    #[test]
    fn state_only_cookie_is_a_pre_pkce_flow() {
        let flow = LoginFlow::from_cookie("just-a-state").expect("state-only accepted");
        assert_eq!(flow.state, "just-a-state");
        assert_eq!(flow.verifier(), None, "nothing to replay");
        assert_eq!(flow.nonce(), None, "nothing to check");
        assert_eq!(LoginFlow::from_cookie(""), None);
        assert_eq!(LoginFlow::from_cookie("a.b.c.d.e.f.g"), None);
        let link = LoginFlow::generate()
            .for_provider("github")
            .for_link("abc123", 1_700_000_000_000);
        assert_eq!(
            LoginFlow::from_cookie(&link.to_cookie()),
            Some(link.clone())
        );
        // ADR-0069: a fourth component names the provider the flow went to.
        let bound = LoginFlow::generate().for_provider("okta");
        assert_eq!(
            LoginFlow::from_cookie(&bound.to_cookie()),
            Some(bound.clone())
        );
    }

    #[test]
    fn next_survives_the_cookie_and_only_a_relative_path_does() {
        let flow = LoginFlow::generate()
            .for_provider("github")
            .with_next("/settings/security?enroll=1");
        let back = LoginFlow::from_cookie(&flow.to_cookie()).expect("round trip");
        assert_eq!(back.next, "/settings/security?enroll=1");
        assert_eq!(back, flow);
        // Without a provider either, the next still rides in the 6th part.
        let bare = LoginFlow::generate().with_next("/x");
        assert_eq!(
            LoginFlow::from_cookie(&bare.to_cookie()),
            Some(bare.clone())
        );

        for bad in [
            "https://evil.example/",
            "//evil.example/",
            "/\\evil.example",
            "evil",
            "",
            "/a\nb",
        ] {
            assert_eq!(safe_next(bad), None, "{bad:?}");
            assert_eq!(LoginFlow::generate().with_next(bad).next, "", "{bad:?}");
        }
        assert_eq!(safe_next(&format!("/{}", "a".repeat(MAX_NEXT_LEN))), None);
        assert_eq!(safe_next("/ok"), Some("/ok"));

        // A forged cookie carrying an absolute URL is refused, not obeyed.
        let forged = format!(
            "s.v.n.github..{}",
            b64url("https://evil.example/".as_bytes())
        );
        assert_eq!(LoginFlow::from_cookie(&forged), None);
    }

    fn cfg(owners: Vec<String>) -> OAuthConfig {
        OAuthConfig {
            client_id: "cid".into(),
            client_secret: "sekret".into(),
            authorize_url: "https://idp.example/authorize".into(),
            token_url: "https://idp.example/token".into(),
            userinfo_url: "https://idp.example/userinfo".into(),
            oidc_issuer: None,
            scopes: String::new(),
            owners,
            provider_id: "default".into(),
            unqualified_ids: true,
            name: "Sign in".into(),
            forge_url: None,
            login: true,
        }
    }

    /// A link-only provider signs nobody in, and refuses before any call:
    /// its token endpoint here is an address nothing listens on, so a
    /// refusal that tried it first would come back as `Issuance`.
    #[tokio::test]
    async fn a_link_only_provider_refuses_the_exchange_before_calling_out() {
        let auth = OAuthAuthenticator::new(OAuthConfig {
            provider_id: "github".into(),
            token_url: "http://127.0.0.1:9/token".into(),
            login: false,
            ..cfg(vec![])
        });
        let err = auth
            .exchange("code", None, Some("verifier"), None)
            .await
            .unwrap_err();
        assert!(
            matches!(&err, IdentityError::LinkOnly(id) if id == "github"),
            "{err:?}"
        );
        let err = auth.authenticate("code").await.unwrap_err();
        assert!(matches!(err, IdentityError::LinkOnly(_)), "{err:?}");
    }

    /// Owner bootstrap by VERIFIED email — and only verified.
    #[test]
    fn owner_matches_subject_or_verified_email_only() {
        let auth = OAuthAuthenticator::new(cfg(vec!["ada@example.com".into()]));
        let verified = serde_json::json!({
            "sub": "8f3c-opaque", "email": "ada@example.com", "email_verified": true,
        });
        assert_eq!(
            auth.principal_from(&verified).unwrap().roles,
            vec![Role::Owner]
        );
        // The stored identity is still the stable `sub`, never the email.
        assert_eq!(
            auth.principal_from(&verified).unwrap().subject,
            "8f3c-opaque"
        );

        for unverified in [
            serde_json::json!({ "sub": "s", "email": "ada@example.com", "email_verified": false }),
            serde_json::json!({ "sub": "s", "email": "ada@example.com" }),
            serde_json::json!({ "sub": "s", "email_verified": true }),
        ] {
            assert_eq!(
                auth.principal_from(&unverified).unwrap().roles,
                vec![Role::Viewer],
                "unverified/absent email must not grant Owner: {unverified}"
            );
        }
    }

    /// ADR-0069: a qualified email owner entry is honoured only by the
    /// provider it names — another IdP asserting the same address verified
    /// must not mint an Owner.
    #[test]
    fn a_qualified_email_owner_entry_binds_to_its_provider() {
        let claims = serde_json::json!({
            "sub": "s1", "email": "ada@example.com", "email_verified": true,
        });
        let owners = vec!["okta:ada@example.com".to_string()];
        let okta = OAuthAuthenticator::new(OAuthConfig {
            provider_id: "okta".into(),
            unqualified_ids: false,
            ..cfg(owners.clone())
        });
        let other = OAuthAuthenticator::new(OAuthConfig {
            provider_id: "weak-idp".into(),
            unqualified_ids: false,
            ..cfg(owners)
        });
        assert_eq!(
            okta.principal_from(&claims).unwrap().roles,
            vec![Role::Owner]
        );
        assert_eq!(
            other.principal_from(&claims).unwrap().roles,
            vec![Role::Viewer],
            "the same verified address from another provider grants nothing"
        );
    }
}
