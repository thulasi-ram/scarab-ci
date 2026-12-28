//! The OAuth authorization server's records (ADR-0086 §7): which hosts an
//! org lets Scarab fetch client metadata documents from, authorization
//! codes, and grants. Pure shapes and the store port; the server holds the
//! flow, the HMAC key and the fetch.

use async_trait::async_trait;

use crate::{ChangeRecord, IdentityError, PrincipalToken, Role};

/// How long an access token lives (ADR-0086 §6).
pub const OAUTH_ACCESS_TOKEN_LIFETIME_MS: i64 = 60 * 60 * 1000;
/// How long an authorization code lives.
pub const OAUTH_AUTHORIZATION_CODE_LIFETIME_MS: i64 = 2 * 60 * 1000;
/// A grant ends this long after consent, whatever its use.
pub const OAUTH_GRANT_MAX_LIFETIME_MS: i64 = 90 * 24 * 60 * 60 * 1000;
/// A grant ends this long after its last use.
pub const OAUTH_GRANT_IDLE_LIFETIME_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// One retry of the same refresh within this long gets the same successor; a
/// second retry inside it is refused without revoking, and a reuse after it
/// revokes the grant.
pub const OAUTH_REFRESH_RETRY_WINDOW_MS: i64 = 30 * 1000;

/// A host an org lets Scarab fetch client metadata documents from. Every path
/// on it is trusted: an admin should not list a host that serves content its
/// users upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthClientMetadataHost {
    pub org: String,
    /// Lowercase, no port, no path (`claude.ai`).
    pub host: String,
    /// The Principal who added it, and when (Unix-ms).
    pub added_by: String,
    pub added_at: i64,
}

/// An authorization code, as stored by its SHA-256 (never the code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthAuthorizationCode {
    pub org: String,
    pub installation_id: String,
    /// The endpoint's path, of `installation_id`. `None` for one stored before
    /// this was recorded, whose `resource` names the path itself.
    pub endpoint_path: Option<String>,
    /// The one endpoint URL the token will be bound to (RFC 8707).
    pub resource: String,
    /// The client metadata document's URL.
    pub client_id: String,
    /// The host the document was fetched from, as the consent page showed.
    pub client_host: String,
    pub redirect_uri: String,
    /// The PKCE `S256` challenge.
    pub code_challenge: String,
    pub principal_subject: String,
    /// The ApiOperations the user consented to.
    pub operations: Vec<String>,
    /// The user's role in the org at consent: the token's ceiling.
    pub role: Role,
    pub created_at: i64,
    pub expires_at: i64,
    /// The id the grant this code becomes will have, fixed at consent: a
    /// replay of a spent code with the right verifier revokes that grant.
    pub grant_id: String,
}

/// One consent, turned into tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthGrant {
    pub id: String,
    pub org: String,
    pub installation_id: String,
    /// The endpoint's path, of `installation_id`. `None` for one stored before
    /// this was recorded, whose `resource` names the path itself.
    pub endpoint_path: Option<String>,
    pub resource: String,
    pub client_id: String,
    pub client_host: String,
    pub principal_subject: String,
    pub operations: Vec<String>,
    pub role: Role,
    pub created_at: i64,
    pub last_used_at: i64,
    pub expires_at: i64,
    /// Which refresh secret is current: the one derived from this.
    pub generation: i64,
    /// When `generation` last moved (Unix-ms); `None` before the first
    /// rotation.
    pub rotated_at: Option<i64>,
    /// The grant's current access token (a PrincipalToken id). Every
    /// access token minted for the grant also carries the grant's id, so
    /// revoking the grant revokes all of them.
    pub access_token_id: Option<String>,
    /// Whether the refresh secret before the current one was already
    /// retried once since the last rotation.
    pub retried: bool,
    pub revoked_at: Option<i64>,
    pub revoked_reason: Option<String>,
    /// Whether the code it came from returned to an app on a person's
    /// computer (an http or loopback redirect). `None` for a grant made
    /// before this was recorded: the org's loopback-redirect switch treats
    /// it as one.
    pub loopback_redirect: Option<bool>,
}

impl OAuthGrant {
    /// Is it usable at `now_ms`: not revoked, inside its 90 days, and used
    /// within the last 30?
    pub fn is_live(&self, now_ms: i64) -> bool {
        self.revoked_at.is_none()
            && now_ms < self.expires_at
            && now_ms - self.last_used_at < OAUTH_GRANT_IDLE_LIFETIME_MS
    }
}

/// What [`OAuthStore::set_loopback_redirects`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopbackRedirectsSet {
    /// The switch held the value the caller read, and now holds the new
    /// one. `false`: it had changed meanwhile, and nothing was written.
    pub changed: bool,
    /// How many grants turning the switch off revoked.
    pub revoked_grants: u64,
}

/// Where the OAuth authorization server keeps its records.
#[async_trait]
pub trait OAuthStore: Send + Sync {
    /// The hosts `org` lets Scarab fetch client metadata documents from.
    async fn client_metadata_hosts(
        &self,
        org: &str,
    ) -> Result<Vec<OAuthClientMetadataHost>, IdentityError>;

    /// Add a host (an existing one is left as it is).
    async fn put_client_metadata_host(
        &self,
        host: &OAuthClientMetadataHost,
    ) -> Result<(), IdentityError>;

    /// Remove a host and, in the same transaction, revoke every live grant
    /// of `org` whose client came from it, and those grants' access tokens;
    /// `false` when the host was not listed.
    async fn delete_client_metadata_host(
        &self,
        org: &str,
        host: &str,
        now_ms: i64,
    ) -> Result<bool, IdentityError>;

    /// Whether `org` lets apps on a person's computer connect: redirects
    /// that are http or go to a loopback host. On until an admin turns it
    /// off.
    async fn loopback_redirects_allowed(&self, org: &str) -> Result<bool, IdentityError>;

    /// Set `org`'s loopback-redirect switch to `allowed`, only when it holds
    /// `expected_old` (an org with no stored value holds `true`). When it
    /// goes from on to off, in the same transaction, revoke every live grant
    /// of `org` whose `loopback_redirect` is not `false` (grants made before
    /// it was recorded included) and those grants' access tokens. `record` is
    /// written with the change, the number of grants as `grants_revoked` in
    /// its detail.
    async fn set_loopback_redirects(
        &self,
        org: &str,
        allowed: bool,
        expected_old: bool,
        by: &str,
        now_ms: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<LoopbackRedirectsSet, IdentityError>;

    /// Store a fresh code under `code_hash` (SHA-256 hex of the code).
    async fn put_authorization_code(
        &self,
        code: &OAuthAuthorizationCode,
        code_hash: &str,
    ) -> Result<(), IdentityError>;

    /// Spend the code `code_hash` at `now_ms`, once, only when it was
    /// issued to `client_id` for `redirect_uri` with `code_challenge`:
    /// `None` when no unspent, unexpired code matches all four. One
    /// conditional write, so two redemptions can never both succeed, and a
    /// wrong verifier or client never spends the code.
    async fn consume_authorization_code(
        &self,
        code_hash: &str,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
        now_ms: i64,
    ) -> Result<Option<OAuthAuthorizationCode>, IdentityError>;

    /// The code `code_hash`, without spending it, when it is unspent,
    /// unexpired at `now_ms` and was issued to `client_id` for
    /// `redirect_uri` with `code_challenge`: what the token endpoint checks
    /// before it spends the code, so a refusal it can recover from (the
    /// endpoint not running) leaves the code usable.
    async fn pending_authorization_code(
        &self,
        code_hash: &str,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
        now_ms: i64,
    ) -> Result<Option<OAuthAuthorizationCode>, IdentityError>;

    /// The grant id of a code that matches all four and was already spent:
    /// a replay by someone who holds the code and its verifier.
    async fn replayed_authorization_code(
        &self,
        code_hash: &str,
        client_id: &str,
        redirect_uri: &str,
        code_challenge: &str,
    ) -> Result<Option<String>, IdentityError>;

    /// Delete codes expired before `now_ms`; returns how many.
    async fn delete_expired_authorization_codes(&self, now_ms: i64) -> Result<u64, IdentityError>;

    /// Store a new grant. A grant whose `loopback_redirect` is not `false`
    /// is stored only while its org's loopback-redirect switch is on, read
    /// in the same transaction so that a concurrent turn-off either sees
    /// the grant and revokes it or is seen and refuses it: `false` when
    /// refused, and nothing is stored.
    async fn put_oauth_grant(&self, grant: &OAuthGrant) -> Result<bool, IdentityError>;

    /// Store an `oauth` access token minted for grant `grant_id`, under
    /// `stored_hash`, stamped with the grant's id.
    async fn put_oauth_access_token(
        &self,
        token: &PrincipalToken,
        stored_hash: &str,
        grant_id: &str,
    ) -> Result<(), IdentityError>;

    async fn oauth_grant(&self, id: &str) -> Result<Option<OAuthGrant>, IdentityError>;

    /// The grant access token `token_id` was minted for, revoked or not;
    /// `None` for a token no grant minted.
    async fn oauth_grant_of_token(
        &self,
        token_id: &str,
    ) -> Result<Option<OAuthGrant>, IdentityError>;

    /// Every grant `principal` holds, newest first.
    async fn oauth_grants_of(&self, principal: &str) -> Result<Vec<OAuthGrant>, IdentityError>;

    /// Move grant `id` from `from_generation` to the next, at `now_ms`, with
    /// `access_token_id` as its current access token, clearing `retried`:
    /// one conditional write that refuses (`false`) when the generation or
    /// the current access token (`previous_access_token_id`) moved meanwhile,
    /// or the grant is revoked.
    async fn rotate_oauth_grant(
        &self,
        id: &str,
        from_generation: i64,
        previous_access_token_id: Option<&str>,
        access_token_id: &str,
        now_ms: i64,
    ) -> Result<bool, IdentityError>;

    /// Make `access_token_id` grant `id`'s current access token without
    /// moving its generation (the one retry inside the window), setting
    /// `retried`; `false` when the generation or the current access token
    /// moved, it was already retried, or the grant is revoked.
    async fn replace_oauth_grant_access_token(
        &self,
        id: &str,
        generation: i64,
        previous_access_token_id: Option<&str>,
        access_token_id: &str,
        now_ms: i64,
    ) -> Result<bool, IdentityError>;

    /// Revoke grant `id` at `now_ms` for `reason`, and in the same
    /// transaction every access token minted for it; returns it as it was
    /// when this call revoked it, `None` when unknown or already revoked.
    /// `record` is written with the revocation.
    async fn revoke_oauth_grant(
        &self,
        id: &str,
        reason: &str,
        now_ms: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<OAuthGrant>, IdentityError>;
}
