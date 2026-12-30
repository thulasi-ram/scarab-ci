//! The authenticated caller of a request, and the session it rode on.

use scarab_identity::{Action, Principal};

use crate::auth::roles::{live_role_in, live_roles};
use crate::auth::session::AuthVia;
use crate::auth::AuthState;
use crate::base::error::ApiError;

/// A session id — a bearer credential — held only to seal it into a Bearer
/// session's request. Its `Debug` never prints it.
#[derive(Clone)]
pub(crate) struct SessionSecret(pub(crate) String);

impl std::fmt::Debug for SessionSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionSecret(<redacted>)")
    }
}

/// The authenticated caller of a request: who they are, plus — when the
/// credential was an issued API token — the narrowing that token carries.
///
/// This type exists because a token is **not** a principal. Building one and
/// handing it onward as a bare [`Principal`] would silently give the token
/// everything its owner has: every scoped decision in this layer would resolve
/// the OWNER's bindings and never learn the caller was restricted to one repo.
/// Keeping the grant attached, and asking [`Caller::role_in`] rather than
/// `rbac.role_of` directly, is what makes the restriction real instead of
/// decorative.
#[derive(Debug, Clone)]
pub(crate) struct Caller {
    pub(crate) principal: Principal,
    /// `Some` when an issued API token authenticated this request.
    pub(crate) grant: Option<scarab_identity::ApiToken>,
    /// How the credential was presented. `None` only for the dev-insecure
    /// synthetic Owner (no session store wired), which presented nothing.
    pub(crate) via: Option<AuthVia>,
    /// The session behind the request, when it was one (cookie or Bearer) —
    /// what a StepUpConfirmation is bound to (ADR-0073 §4, §7).
    pub(crate) session: Option<SessionFacts>,
    /// The Plugin installation (its id) acting for this caller through
    /// PluginApi with a DelegatedCallerHandle (ADR-0086 §4). A delegated
    /// call never raises or satisfies a step-up.
    pub(crate) plugin_installation: Option<String>,
}

/// What ADR-0073 needs to know about the session a request rode on.
#[derive(Debug, Clone)]
pub(crate) struct SessionFacts {
    /// The session id itself — the bearer credential. Kept only so a
    /// StepUpConfirmationRequest raised over a Bearer session can seal it and
    /// re-check, at replay, that the session is still live. Never logged.
    pub(crate) id: SessionSecret,
    /// Hex SHA-256 of the session id: confirmations are keyed by it, never
    /// by the id itself.
    pub(crate) id_hash: String,
    /// Until when it counts as a fresh browser login (first-passkey rule).
    pub(crate) fresh_login_until: Option<i64>,
}

impl Caller {
    /// A caller with no token narrowing and no session behind it — the
    /// dev-insecure synthetic Owner.
    pub(super) fn dev_insecure_owner(principal: Principal) -> Self {
        Self {
            principal,
            grant: None,
            via: None,
            session: None,
            plugin_installation: None,
        }
    }

    /// May a window / action StepUpConfirmation stand for this caller? Only a
    /// human's own browser: a cookie session, never a token or a session
    /// presented as Bearer (ADR-0073 §7).
    pub(crate) fn is_browser_session(&self) -> bool {
        self.grant.is_none() && self.via == Some(AuthVia::Cookie) && self.session.is_some()
    }

    /// The `caller` column of an OrgSecurityEventLog row.
    pub(crate) fn event_label(&self) -> String {
        match (&self.grant, self.via) {
            (Some(token), _) => match &self.plugin_installation {
                Some(installation) => {
                    format!(
                        "api_token:{} via plugin_installation:{installation}",
                        token.id
                    )
                }
                None => format!("api_token:{}", token.id),
            },
            (None, Some(AuthVia::Cookie)) => "session:cookie".to_string(),
            (None, Some(AuthVia::Bearer)) => "session:bearer".to_string(),
            (None, None) => "dev:insecure".to_string(),
        }
    }

    /// How this caller was signed in, as an Upload row records it
    /// (`signed_in_via`, ADR 0096 §3).
    pub(crate) fn signed_in_via(&self) -> scarab_engine::ports::SignedInVia {
        use scarab_engine::ports::SignedInVia;
        if self.plugin_installation.is_some() {
            return SignedInVia::Plugin;
        }
        match (&self.grant, self.via) {
            (Some(token), _) if token.kind == scarab_identity::PrincipalTokenKind::Oauth => {
                SignedInVia::Oauth
            }
            (Some(_), _) => SignedInVia::ApiToken,
            (None, Some(AuthVia::Cookie)) => SignedInVia::Session,
            (None, Some(AuthVia::Bearer)) => SignedInVia::CliSession,
            (None, None) => SignedInVia::DevInsecure,
        }
    }

    /// Is this caller an app acting for a person: an OAuth token or a
    /// Plugin? An app may not put a file into a Run (ADR 0096 §3): it
    /// neither uploads one nor names an Upload in a dispatch.
    pub(crate) fn is_app(&self) -> bool {
        use scarab_engine::ports::SignedInVia;
        matches!(
            self.signed_in_via(),
            SignedInVia::Oauth | SignedInVia::Plugin
        )
    }

    /// May this caller act on an **untenanted** resource — one belonging to no
    /// Org or Project (an inline dev run, the catch-all default)?
    ///
    /// Never, for a token. A token's authority is a scope it covers, and an
    /// untenanted resource sits in no scope to be covered; answering anything
    /// else here would be a hole straight through the scoping the rest of this
    /// type enforces.
    pub(crate) fn may_globally(&self, action: Action) -> bool {
        self.grant.is_none() && self.principal.can(action)
    }

    /// The role this caller effectively holds in `scope`, token ceiling applied.
    pub(crate) async fn role_in<S: AuthState + ?Sized>(
        &self,
        st: &S,
        scope: &scarab_identity::Scope,
    ) -> Result<Option<scarab_identity::Role>, ApiError> {
        let live = live_role_in(st, &self.principal, scope).await?;
        match &self.grant {
            None => Ok(live),
            Some(token) if token.covers(scope) => Ok(token.effective_role(live)),
            Some(_) => Ok(None),
        }
    }

    /// This caller as whoever asks for a role change in `scope`, for the
    /// store to read their bindings as it writes: what [`Caller::role_in`]
    /// answers, decided there. `None` when their token does not cover it.
    pub(crate) fn role_changer(
        &self,
        scope: &scarab_identity::Scope,
    ) -> Option<scarab_identity::RoleChanger> {
        let ceiling = match &self.grant {
            None => None,
            Some(token) if token.covers(scope) => Some(token.role),
            Some(_) => return None,
        };
        Some(scarab_identity::RoleChanger {
            subject: self.principal.subject.clone(),
            global: self.principal.roles.iter().copied().max(),
            ceiling,
            caller: self.event_label(),
        })
    }

    /// How this caller's writes arrived (ADR-0086 §6): the PrincipalToken
    /// that authenticated it, or `None` for a session.
    pub(crate) fn delegation_trail(&self) -> Option<scarab_engine::DelegationTrail> {
        self.grant
            .as_ref()
            .map(|token| scarab_engine::DelegationTrail {
                token_id: token.id.clone(),
                token_name: Some(token.name.clone()),
                token_kind: token.kind.as_str().to_string(),
                oauth_client: token.oauth_client.clone(),
                plugin_installation: self.plugin_installation.clone(),
            })
    }

    /// May the person behind this caller perform `action` in `scope`, by
    /// their own live role, whatever the token they called with is capped
    /// to? What a list of what waits on a person asks: a read-only token
    /// may list the gates its owner can decide.
    pub(crate) async fn person_may<S: AuthState + ?Sized>(
        &self,
        st: &S,
        action: Action,
        scope: &scarab_identity::Scope,
    ) -> Result<bool, ApiError> {
        Ok(live_role_in(st, &self.principal, scope)
            .await?
            .is_some_and(|role| role.allows(action)))
    }

    /// The tenants in which this caller may perform `action`, its token's
    /// scope and role cap applied: what [`Caller::may`] answers, for every
    /// tenant at once. A cross-org list hands it to its store.
    pub(crate) async fn tenants_where<S: AuthState + ?Sized>(
        &self,
        st: &S,
        action: Action,
    ) -> Result<scarab_engine::TenantScope, ApiError> {
        let roles = live_roles(st, &self.principal).await?;
        Ok(self.token_capped(roles.tenants_where(action), action))
    }

    /// The tenants this caller may read (its token's cap applied) in which
    /// the person behind it may write by their own live role, whatever the
    /// token is capped to: where [`Caller::may`] allows Read and
    /// [`Caller::person_may`] allows Write, for every tenant at once. What
    /// the list of the gates waiting on a person reads.
    pub(crate) async fn readable_person_writable_tenants<S: AuthState + ?Sized>(
        &self,
        st: &S,
    ) -> Result<scarab_engine::TenantScope, ApiError> {
        let roles = live_roles(st, &self.principal).await?;
        let readable = self.token_capped(roles.tenants_where(Action::Read), Action::Read);
        Ok(readable.intersect(&roles.tenants_where(Action::Write)))
    }

    /// `live`, narrowed to what this caller's token covers when `action` is
    /// within its role cap; nothing when it is not.
    fn token_capped(
        &self,
        live: scarab_engine::TenantScope,
        action: Action,
    ) -> scarab_engine::TenantScope {
        match &self.grant {
            None => live,
            Some(token) if token.role.allows(action) => {
                let covered = match &token.scope {
                    scarab_identity::Scope::Org(org) => scarab_engine::TenantScope::org(org),
                    scarab_identity::Scope::Project { org, name } => {
                        scarab_engine::TenantScope::project(org, name)
                    }
                };
                live.intersect(&covered)
            }
            Some(_) => scarab_engine::TenantScope::none(),
        }
    }

    /// May this caller perform `action` in `scope`?
    pub(crate) async fn may<S: AuthState + ?Sized>(
        &self,
        st: &S,
        action: Action,
        scope: &scarab_identity::Scope,
    ) -> Result<bool, ApiError> {
        Ok(self
            .role_in(st, scope)
            .await?
            .is_some_and(|role| role.allows(action)))
    }
}
