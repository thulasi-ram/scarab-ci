//! The authenticated caller of a request, and the session it rode on.

use scarab_identity::{bound_role_in, Action, Principal, PrincipalTokenKind, Role, Scope};

use crate::auth::roles::{live_role_in, live_roles, LiveRoles};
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
    /// The roles of the service account behind the request (ADR-0110), read
    /// with its token. They are all it has: the role bindings of people are
    /// never asked for it. `None` for everybody else.
    pub(crate) service_account_roles: Option<Vec<(Scope, Role)>>,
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

/// [`Caller::event_label`] of a login session presented `via`.
pub(super) fn session_label(via: AuthVia) -> &'static str {
    match via {
        AuthVia::Cookie => "session:cookie",
        AuthVia::Bearer => "session:bearer",
    }
}

/// [`Caller::event_label`] of a token, and of the plugin that uses it for its
/// owner.
pub(crate) fn token_label(
    token: &scarab_identity::ApiToken,
    plugin_installation: Option<&str>,
) -> String {
    let holder = match token.kind {
        PrincipalTokenKind::Issued | PrincipalTokenKind::Oauth => "api_token",
        PrincipalTokenKind::Agent => "agent_token",
        PrincipalTokenKind::Service => "service_account_token",
    };
    match plugin_installation {
        Some(installation) => {
            format!(
                "{holder}:{} via plugin_installation:{installation}",
                token.id
            )
        }
        None => format!("{holder}:{}", token.id),
    }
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
            service_account_roles: None,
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
            (Some(token), _) => token_label(token, self.plugin_installation.as_deref()),
            (None, Some(via)) => session_label(via).to_string(),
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
            (Some(token), _) => match token.kind {
                PrincipalTokenKind::Issued => SignedInVia::ApiToken,
                PrincipalTokenKind::Oauth => SignedInVia::Oauth,
                PrincipalTokenKind::Agent => SignedInVia::AgentToken,
                PrincipalTokenKind::Service => SignedInVia::ServiceAccount,
            },
            (None, Some(AuthVia::Cookie)) => SignedInVia::Session,
            (None, Some(AuthVia::Bearer)) => SignedInVia::CliSession,
            (None, None) => SignedInVia::DevInsecure,
        }
    }

    /// Is this caller anything but a person: a Plugin, an app's OAuth token,
    /// a token its owner made for an agent, or a service account
    /// ([`used_by_its_owner`](scarab_identity::PrincipalTokenKind::used_by_its_owner))?
    /// An app may not put a file into a Run (ADR 0096 §3): it neither uploads
    /// one nor names an Upload in a dispatch. Nor may it give a secret input.
    pub(crate) fn is_app(&self) -> bool {
        self.plugin_installation.is_some()
            || self
                .grant
                .as_ref()
                .is_some_and(|token| !token.kind.used_by_its_owner())
    }

    /// The role the Principal behind this caller holds in `scope` now: a
    /// service account's own, or a person's.
    async fn principal_role_in<S: AuthState + ?Sized>(
        &self,
        st: &S,
        scope: &Scope,
    ) -> Result<Option<Role>, ApiError> {
        match &self.service_account_roles {
            Some(bound) => Ok(bound_role_in(bound, scope)),
            None => live_role_in(st, &self.principal, scope).await,
        }
    }

    /// [`Self::principal_role_in`] for every scope at once.
    async fn principal_roles<S: AuthState + ?Sized>(&self, st: &S) -> Result<LiveRoles, ApiError> {
        match &self.service_account_roles {
            Some(bound) => Ok(LiveRoles::of_service_account(bound.clone())),
            None => live_roles(st, &self.principal).await,
        }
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
        let live = self.principal_role_in(st, scope).await?;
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
    /// may list the gates its owner can decide. Never for a service account,
    /// which has no person behind it.
    pub(crate) async fn person_may<S: AuthState + ?Sized>(
        &self,
        st: &S,
        action: Action,
        scope: &scarab_identity::Scope,
    ) -> Result<bool, ApiError> {
        if self.service_account_roles.is_some() {
            return Ok(false);
        }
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
        let roles = self.principal_roles(st).await?;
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
        let roles = self.principal_roles(st).await?;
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

    /// Refuse when `named`, the people this request newly lets approve, hold
    /// the caller, and the caller administers `scope` only through the role
    /// they hold on all orgs (ADR-0111 §2). Its holder is no approver through
    /// it, so somebody who administers the org itself names them.
    pub(crate) async fn refuse_naming_itself<S: AuthState + ?Sized>(
        &self,
        st: &S,
        scope: &Scope,
        mut named: impl Iterator<Item = &str>,
    ) -> Result<(), ApiError> {
        let subject = self.principal.subject.as_str();
        if !named.any(|n| n == subject) || self.may_globally(Action::Administer) {
            return Ok(());
        }
        let Some(rbac) = st.auth_ports().rbac else {
            return Ok(());
        };
        let administers = |role: Option<Role>| role.is_some_and(|r| r.allows(Action::Administer));
        let read = |e: scarab_identity::IdentityError| ApiError::from(e);
        // A role given in the scope, which a maintainer's or a service
        // account's request does not rest on either.
        if administers(rbac.given_role_of(subject, scope).await.map_err(read)?)
            || !administers(rbac.all_orgs_role_of(subject).await.map_err(read)?)
        {
            return Ok(());
        }
        Err(ApiError::Denied(
            "you are an Admin here through your role on all orgs, so you cannot name yourself \
             an approver: ask somebody who is an Admin of this org itself"
                .into(),
        ))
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a kind of token taken for the person who owns it, so an app, an
    /// agent or a service account uploads a file or gives a secret input.
    #[test]
    fn only_a_token_its_owner_uses_is_not_an_app() {
        for (kind, is_app, via) in [
            (PrincipalTokenKind::Issued, false, "api_token"),
            (PrincipalTokenKind::Oauth, true, "oauth"),
            (PrincipalTokenKind::Agent, true, "agent_token"),
            (PrincipalTokenKind::Service, true, "service_account"),
        ] {
            let caller = Caller {
                principal: Principal {
                    subject: "p_1".into(),
                    handle: "amy".into(),
                    display_name: None,
                    roles: vec![],
                },
                grant: Some(scarab_identity::PrincipalToken {
                    id: "t1".into(),
                    name: "t1".into(),
                    owner_subject: "p_1".into(),
                    scope: Scope::Org("acme".into()),
                    role: Role::Viewer,
                    expires_at: 2,
                    created_by: "p_1".into(),
                    created_at: 1,
                    last_used_at: None,
                    use_count: 0,
                    revoked_at: None,
                    kind,
                    operations: None,
                    audience: None,
                    oauth_client: None,
                }),
                via: Some(AuthVia::Bearer),
                session: None,
                plugin_installation: None,
                service_account_roles: None,
            };
            assert_eq!(caller.is_app(), is_app, "{kind:?}");
            assert_eq!(caller.signed_in_via().as_str(), via, "{kind:?}");
        }
    }
}
