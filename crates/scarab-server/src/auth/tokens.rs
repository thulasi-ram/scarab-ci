//! PrincipalTokens on the request path (ADR-0049 amendment): who a
//! `scarab_pat_…` or `scarab_sat_…` bearer is, the live roles its person or
//! its service account holds, and the count of its uses, written back in
//! batches.

use scarab_identity::{
    ApiTokenStore, Principal, PrincipalToken, PrincipalTokenKind, Role, Scope, ServiceAccountError,
    API_TOKEN_PREFIX, SERVICE_ACCOUNT_TOKEN_PREFIX,
};

use crate::auth::roles::token_owner_roles;
use crate::auth::{AuthPorts, AuthVia, Caller};
use crate::base::error::ApiError;
use crate::base::people::People;

/// How coarsely a token's `last_used_at` and call count are written back.
/// Observability, not accounting: the questions they answer are "is anyone
/// still using this?" and "which tokens carry the load?", and one write per
/// token per minute answers both without putting an UPDATE on the hot path of
/// every request a busy CI robot makes.
const API_TOKEN_TOUCH_INTERVAL_MS: i64 = 60_000;

/// Calls by API token that this process has counted and not yet written
/// (git-bug a4cb94f). Every authenticated token request adds one; the count
/// reaches the store in batches: when the token's `last_used_at` is a minute
/// old, when a token list is read, and from the server's one-minute flusher.
#[derive(Debug, Default)]
pub struct ApiTokenUses {
    /// token id → (calls not yet written, unix-ms of the latest of them).
    pending: std::sync::Mutex<std::collections::HashMap<String, (u64, i64)>>,
}

impl ApiTokenUses {
    fn record(&self, id: &str, now_ms: i64) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(id.to_string()).or_insert((0, now_ms));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = entry.1.max(now_ms);
    }

    /// Count again what [`Self::take`] gave and the store did not take: the
    /// next flush writes it.
    fn give_back(&self, id: &str, uses: u64, last_ms: i64) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let entry = pending.entry(id.to_string()).or_insert((0, last_ms));
        entry.0 = entry.0.saturating_add(uses);
        entry.1 = entry.1.max(last_ms);
    }

    fn take(&self, id: &str) -> Option<(u64, i64)> {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
    }

    fn drain(&self) -> Vec<(String, u64, i64)> {
        std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()))
            .into_iter()
            .map(|(id, (uses, last))| (id, uses, last))
            .collect()
    }

    /// Write every call this process has counted and not yet stored. What the
    /// store does not take is counted again for the next flush: a token whose
    /// first use is lost reads as never used, and a mint sent again replaces
    /// the value of such a token. The server binary calls this every minute and at shutdown.
    pub async fn flush(&self, store: Option<&dyn ApiTokenStore>) {
        let Some(store) = store else {
            return;
        };
        for (id, uses, last) in self.drain() {
            if let Err(e) = store.touch(&id, last, uses).await {
                tracing::warn!(token = %id, error = %e, "a token's use was not recorded; trying again within a minute");
                self.give_back(&id, uses, last);
            }
        }
    }
}

tokio::task_local! {
    /// Whether this request's API token use has been counted. Set by
    /// [`count_token_use_once`] around each routed request.
    static TOKEN_USE_COUNTED: std::cell::Cell<bool>;
}

/// Run one routed request so that its API token is counted once, however
/// many times it is authenticated. The step-up guard wraps every route in it.
pub(crate) async fn count_token_use_once<F: std::future::Future>(request: F) -> F::Output {
    TOKEN_USE_COUNTED
        .scope(std::cell::Cell::new(false), request)
        .await
}

/// `work`, a part of this request that runs in a task of its own, counting
/// the request's API token as the request does: not again when it has been.
pub(crate) fn counting_with_this_request<F: std::future::Future>(
    work: F,
) -> impl std::future::Future<Output = F::Output> {
    let counted = TOKEN_USE_COUNTED.try_with(|c| c.get()).unwrap_or(false);
    TOKEN_USE_COUNTED.scope(std::cell::Cell::new(counted), work)
}

/// Is this the first time the current request's token is counted? Outside
/// [`count_token_use_once`] every authentication counts.
pub(crate) fn first_token_use_of_request() -> bool {
    TOKEN_USE_COUNTED
        .try_with(|counted| !counted.replace(true))
        .unwrap_or(true)
}

/// Whose token a bearer on the core routes claims to be, by its prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenHolder {
    Person,
    ServiceAccount,
}

impl TokenHolder {
    /// `None`: not a token the core routes take (a session id, or an
    /// `oauth` token, which is good only at its endpoint).
    pub(crate) fn of(bearer: &str) -> Option<Self> {
        if bearer.starts_with(API_TOKEN_PREFIX) {
            Some(Self::Person)
        } else if bearer.starts_with(SERVICE_ACCOUNT_TOKEN_PREFIX) {
            Some(Self::ServiceAccount)
        } else {
            None
        }
    }

    /// May a token of this kind and audience authenticate on the core routes?
    fn holds(self, token: &PrincipalToken) -> bool {
        match self {
            Self::Person => usable_on_core_routes(token),
            Self::ServiceAccount => {
                token.kind == PrincipalTokenKind::Service && token.audience.is_none()
            }
        }
    }
}

/// Authenticate a `scarab_pat_…` or `scarab_sat_…` bearer (ADR-0049 amendment,
/// ADR-0110): hash it, load the row, check it is live, and build the
/// [`Caller`] that its owner's identity plus its own grant describe.
///
/// Every failure answers the same 401 on the wire — unknown, expired and
/// revoked are indistinguishable neighbours to a caller holding a bad string,
/// and telling them apart would turn this into an oracle for which tokens exist.
pub(crate) async fn authenticate_api_token(
    st: &AuthPorts<'_>,
    plaintext: &str,
    held_by: TokenHolder,
    via: AuthVia,
) -> Result<Caller, ApiError> {
    // A token is a Bearer credential, full stop. Honouring one from the cookie
    // jar would put it back on the ambient path CSRF exists to defend — and the
    // Bearer branch above is exempt from CSRF *precisely because* a Bearer
    // caller presents its credential deliberately.
    if via != AuthVia::Bearer {
        return Err(ApiError::Unauthorized);
    }
    let Some(store) = st.api_tokens.as_ref() else {
        return Err(ApiError::Unauthorized);
    };
    let token = store
        .by_hash(
            &scarab_identity::api_token_hash(plaintext),
            &scarab_identity::restricted_api_token_hash(plaintext),
        )
        .await
        .map_err(|_| ApiError::Unauthorized)?
        .ok_or(ApiError::Unauthorized)?;
    let now = st.clock.now().await.0;
    if !token.is_live(now) || !held_by.holds(&token) {
        return Err(ApiError::Unauthorized);
    }
    let service_account_roles = match held_by {
        TokenHolder::Person => None,
        TokenHolder::ServiceAccount => {
            let roles = service_account_roles(st, &token).await.ok().flatten();
            Some(roles.ok_or(ApiError::Unauthorized)?)
        }
    };
    // Observability, coarse and best-effort: a failure to record the use must
    // never fail the request that was being observed. Every request is
    // counted in memory, once even when it authenticates twice (the step-up
    // guard and then the handler); the batch is written once the stored last
    // use is a minute old (and by `flush_api_token_uses`).
    if first_token_use_of_request() {
        st.api_token_uses.record(&token.id, now);
        if token
            .last_used_at
            .is_none_or(|prev| now - prev >= API_TOKEN_TOUCH_INTERVAL_MS)
        {
            if let Some((uses, last)) = st.api_token_uses.take(&token.id) {
                if let Err(e) = store.touch(&token.id, last, uses).await {
                    tracing::warn!(token = %token.id, error = %e, "a token's use was not recorded; trying again within a minute");
                    st.api_token_uses.give_back(&token.id, uses, last);
                }
            }
        }
    }
    // The owners list names people: it gives a service account nothing,
    // whatever an entry says.
    let roles = match held_by {
        TokenHolder::Person => token_owner_roles(st, &token.owner_subject).await,
        TokenHolder::ServiceAccount => Vec::new(),
    };
    // The owner's handle: what a dispatch through the token records as its
    // Actor (ADR-0080 §4).
    let handle = People::lookup(st.identities, [token.owner_subject.as_str()])
        .await
        .handle(&token.owner_subject);
    Ok(Caller {
        principal: Principal {
            subject: token.owner_subject.clone(),
            handle,
            display_name: Some(format!("API token \u{201c}{}\u{201d}", token.name)),
            roles,
        },
        grant: Some(token),
        via: Some(via),
        session: None,
        plugin_installation: None,
        service_account_roles,
    })
}

/// The roles of the service account that `token` belongs to now. `None` when it
/// is disabled, deleted or of another org than the token.
pub(super) async fn service_account_roles(
    st: &AuthPorts<'_>,
    token: &PrincipalToken,
) -> Result<Option<Vec<(Scope, Role)>>, ServiceAccountError> {
    let Some(store) = st.service_accounts else {
        return Ok(None);
    };
    let account = store.service_account(&token.owner_subject).await?;
    Ok(account
        .filter(|a| a.is_live() && a.org == token.scope.org())
        .map(|a| a.bound_roles()))
}

/// May `token`, a person's, authenticate a request to the core API (ADR-0086
/// §6)? Only an issued token or one made for an agent, with no audience. An `oauth` token is bound to the one
/// URL it was granted for and is never accepted on the core routes; an
/// issued token never carries an audience, so one that does is refused
/// rather than trusted.
pub(crate) fn usable_on_core_routes(token: &PrincipalToken) -> bool {
    matches!(
        token.kind,
        PrincipalTokenKind::Issued | PrincipalTokenKind::Agent
    ) && token.audience.is_none()
}
