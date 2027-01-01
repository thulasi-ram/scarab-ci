//! # scarab-identity — authN/authZ ports
//!
//! Pure domain crate (ADR-0010): identity is **forge-agnostic**. Login happens
//! via an [`Authenticator`] (OAuth/OIDC, e.g. GitHub) that yields a
//! [`Principal`]; a [`Session`] issued for that principal is kept in a
//! [`SessionStore`] and presented on later requests. Authorization is
//! **Scarab-native RBAC** — roles `{Owner, Admin, Member, Viewer}` (ADR-0032),
//! defined in our own terms and merely *seeded* from a forge.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// An org's Fork Run approval setting (ADR-0086 §9).
mod fork_run_approval;
pub use fork_run_approval::{
    fork_run_approval_org_key, ForkRunApproval, ForkRunApprovalStore,
    FORK_RUN_APPROVAL_SETTING_NAME,
};

/// An org's limits on leak checks (`secret.match`).
mod leak_checks;
pub use leak_checks::{
    LeakCheckLimits, LeakCheckLimitsStore, DEFAULT_LEAK_CHECKS_PER_DAY,
    DEFAULT_LEAK_CHECKS_PER_HOUR, MAX_LEAK_CHECKS_PER_DAY, MAX_LEAK_CHECKS_PER_HOUR,
};

/// Teams on an org's forge that approvers may name, with Scarab's copy of
/// their members (ADR-0098 §4).
mod forge_groups;
pub use forge_groups::{
    FailedRead, ForgeGroup, ForgeGroupMember, ForgeGroupStore, ForgeLogin, MembersChange,
    MembersEvent, CLAIM_MS, COPY_FRESH_MS, COPY_MAX_AGE_MS, READ_EVERY_MS,
};

/// Named sets of people an Environment's approvers may list (ADR-0098).
mod member_groups;
pub use member_groups::{
    group_name, names_a_group, ApproverKind, GroupMember, GroupUse, MemberGroup, MemberGroupError,
    MemberGroupId, MemberGroupKind, MemberGroupStore, NamedApproverEntry, MAX_APPROVER_NAME_CHARS,
    MAX_GROUP_MEMBERS, MAX_GROUP_NAME_CHARS,
};

/// Step-up confirmation ports (ADR-0073): passkeys, challenges,
/// confirmations, requests and the OrgSecurityEventLog.
mod plugin_endpoint_address;
pub use plugin_endpoint_address::{
    PluginEndpointAddress, PluginEndpointAddressChange, PluginEndpointAddressError,
    PluginEndpointAddressStore, PluginEndpointTarget,
};
mod oauth;
pub use oauth::{
    LoopbackRedirectsSet, OAuthAuthorizationCode, OAuthClientMetadataHost, OAuthGrant, OAuthStore,
    OAUTH_ACCESS_TOKEN_LIFETIME_MS, OAUTH_AUTHORIZATION_CODE_LIFETIME_MS,
    OAUTH_GRANT_IDLE_LIFETIME_MS, OAUTH_GRANT_MAX_LIFETIME_MS, OAUTH_REFRESH_RETRY_WINDOW_MS,
};
/// Service accounts (ADR-0110).
mod service_accounts;
pub use service_accounts::{
    bound_role_in, service_account_handle, service_account_name, PrincipalKind, ServiceAccount,
    ServiceAccountError, ServiceAccountRole, ServiceAccountStore, MAX_SERVICE_ACCOUNT_NAME_CHARS,
    MAX_SERVICE_ACCOUNT_ROLE, SERVICE_ACCOUNT_HANDLE_PROVIDER, SERVICE_ACCOUNT_OPERATIONS,
    SERVICE_ACCOUNT_TOKEN_PREFIX,
};
/// The log of sign-ins and sign-outs.
mod sign_in;
pub use sign_in::{SignInFilter, SignInKind, SignInLog, SignInRecord, SignInRefusal};
mod step_up;
pub use step_up::{
    security_event_kind, ChallengePurpose, ChallengeStore, ChangeRecord, ConfirmationKind,
    LoginKind, OrgSecurityEventLog, Passkey, PasskeyStore, PasskeyUse, SecurityEvent,
    SecurityEventFilter, StepUpConfirmation, StepUpConfirmationRequest,
    StepUpConfirmationRequestBeginOutcome, StepUpConfirmationRequestPendingCaps,
    StepUpConfirmationRequestRaiseOutcome, StepUpConfirmationRequestState,
    StepUpConfirmationRequester, StepUpStore, WebauthnChallenge, WhenUnrecorded, FRESH_LOGIN_MS,
    MAX_PENDING_STEP_UP_REQUESTS, MAX_PENDING_STEP_UP_REQUESTS_PER_HUMAN, STEP_UP_REQUEST_TTL_MS,
    STEP_UP_WINDOW_MS, WEBAUTHN_CHALLENGE_TTL_MS,
};

/// An authenticated principal (a human user or a machine identity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    /// The Principal's **id** (ADR-0080): random, immutable, the key every
    /// binding, token owner, approver list and passkey stores and the value
    /// new history records. Without an identity store (dev, tests) it is the
    /// same string as `handle`.
    pub subject: String,
    /// The readable **handle** (`github:alice`, ADR-0069 §2): what people
    /// type and read, and what `event.actor` and the CEL handle fields carry.
    #[serde(default)]
    pub handle: String,
    pub display_name: Option<String>,
    /// The principal's Scarab-native roles (seeded from the forge at login, but
    /// authoritative in Scarab).
    pub roles: Vec<Role>,
}

impl Principal {
    /// A Principal whose id and handle are the same string: what a caller
    /// with no identity store (dev mode, tests) or a machine identity is.
    pub fn unpinned(
        subject: impl Into<String>,
        display_name: Option<String>,
        roles: Vec<Role>,
    ) -> Self {
        let subject = subject.into();
        Principal {
            handle: subject.clone(),
            subject,
            display_name,
            roles,
        }
    }

    /// The handle, or the id for a snapshot that carries none.
    pub fn handle(&self) -> &str {
        if self.handle.is_empty() {
            &self.subject
        } else {
            &self.handle
        }
    }

    /// Is this principal allowed to perform `action` (by any of its roles)?
    pub fn can(&self, action: Action) -> bool {
        self.roles.iter().any(|r| r.allows(action))
    }
}

/// A Scarab-native RBAC role (ADR-0032), ordered least→most privileged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Role {
    Viewer,
    Member,
    Admin,
    Owner,
}

/// A capability a caller may need on a resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Read runs / logs / status.
    Read,
    /// Create or restart runs.
    Write,
    /// Administrative changes (RBAC, environments, settings).
    Administer,
}

impl Role {
    /// The stored and wire name: `viewer`, `member`, `admin` or `owner`.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Viewer => "viewer",
            Role::Member => "member",
            Role::Admin => "admin",
            Role::Owner => "owner",
        }
    }

    /// The role a name reads as; `None` for a name that is not one.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "viewer" => Some(Role::Viewer),
            "member" => Some(Role::Member),
            "admin" => Some(Role::Admin),
            "owner" => Some(Role::Owner),
            _ => None,
        }
    }

    /// Does this role grant `action`? Viewer reads; Member also writes; Admin and
    /// Owner also administer.
    pub fn allows(self, action: Action) -> bool {
        match action {
            Action::Read => true, // every role can read
            Action::Write => self >= Role::Member,
            Action::Administer => self >= Role::Admin,
        }
    }
}

/// The scope a role binding applies to (ADR-0049): an Org, or one of its
/// Projects. **No finer scope exists** — deploy authorization is the
/// Environment's protection rules (ADR-0037), orthogonal to RBAC.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Scope {
    Org(String),
    Project { org: String, name: String },
}

impl Scope {
    /// The org this scope belongs to (a Project's scope inherits from it).
    pub fn org(&self) -> &str {
        match self {
            Scope::Org(org) => org,
            Scope::Project { org, .. } => org,
        }
    }

    /// Is `other` this same scope? The org exactly, a Project's name
    /// ignoring ASCII case (flow audit 0.14.0 M7): GitHub and Forgejo name a
    /// repository case-insensitively, so `web-api` and `Web-API` are one
    /// Project, as overlays, grants and secrets already match them.
    pub fn is(&self, other: &Scope) -> bool {
        match (self, other) {
            (Scope::Org(a), Scope::Org(b)) => a == b,
            (Scope::Project { org: a, name: n }, Scope::Project { org: b, name: m }) => {
                a == b && n.eq_ignore_ascii_case(m)
            }
            _ => false,
        }
    }
}

/// One RBAC grant: `subject` holds `role` within `scope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub subject: String,
    pub scope: Scope,
    pub role: Role,
}

/// Where a binding came from (ADR-0049): forge imports **seed**; native
/// grants/revokes are **authoritative** — a re-sync never clobbers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingOrigin {
    Native,
    Import,
}

/// One person's change to another's role, or to their own, as
/// [`RbacStore::change_role`] writes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChange {
    pub subject: String,
    pub scope: Scope,
    /// The role to hold at `scope` from now on; `None` revokes.
    pub to: Option<Role>,
    pub by: RoleChanger,
    /// Unix ms, for the security events of what ends with the role.
    pub at: i64,
}

/// Whoever asks for a [`RoleChange`]: what the role they act with is made of,
/// besides their bindings, which the store reads as it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleChanger {
    pub subject: String,
    /// The role they hold in every Org, as a configured owner does.
    pub global: Option<Role>,
    /// The most their credential allows: an API token's own role.
    pub ceiling: Option<Role>,
    /// The `caller` of the security events the change writes.
    pub caller: String,
}

impl RoleChanger {
    /// The role they act with where their bindings give them `bound`.
    pub fn acts_as(&self, bound: Option<Role>) -> Option<Role> {
        let live = self.global.max(bound);
        match self.ceiling {
            Some(ceiling) => live.map(|role| role.min(ceiling)),
            None => live,
        }
    }
}

/// What [`RbacStore::change_role`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleChangeOutcome {
    Changed,
    /// Nothing written: whoever asks does not administer the scope (any
    /// more).
    NotAnAdmin,
    /// Nothing written: the role asked for is above `own`, the one whoever
    /// asks acts with.
    GrantsHigherRole {
        own: Role,
    },
    /// Nothing written: `subject` holds `held` at the scope, and it is above
    /// `own`, the one whoever asks acts with.
    HoldsHigherRole {
        own: Role,
        held: Role,
    },
    /// Nothing written: `subject` is the Org's only Owner, and the change
    /// would leave it none.
    LastOwner,
    /// Nothing written: whoever asks gives themselves a role, and administers
    /// the scope only through the role they hold on all orgs. A role of their
    /// own would outlive it.
    OwnRoleThroughAllOrgs,
}

/// The roles whoever asks for a [`RoleChange`] holds in its scope, the Org's
/// inherited, read under the lock the change is written under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangersRoles {
    /// The highest one they hold now, one on all orgs included.
    pub live: Option<Role>,
    /// The highest one given in the scope itself.
    pub given: Option<Role>,
}

impl RoleChange {
    /// Whether the change may be made: `changers` are the roles whoever asks
    /// holds in the scope; `current` is the one `subject` holds at exactly this scope; and `another_owner`
    /// whether someone else is an Owner of the Org. All three must be read
    /// under the lock the write is made under.
    /// [`RoleChangeOutcome::Changed`] = write it.
    pub fn decide(
        &self,
        changers: ChangersRoles,
        current: Option<Role>,
        another_owner: bool,
    ) -> RoleChangeOutcome {
        let acts_as = self.by.acts_as(changers.live);
        let Some(own) = acts_as.filter(|role| role.allows(Action::Administer)) else {
            return RoleChangeOutcome::NotAnAdmin;
        };
        if self.to > Some(own) {
            return RoleChangeOutcome::GrantsHigherRole { own };
        }
        if let Some(held) = current.filter(|held| *held > own) {
            return RoleChangeOutcome::HoldsHigherRole { own, held };
        }
        let administers = |role: Option<Role>| role.is_some_and(|r| r.allows(Action::Administer));
        if self.to.is_some()
            && self.subject == self.by.subject
            && !administers(self.by.global.max(changers.given))
        {
            return RoleChangeOutcome::OwnRoleThroughAllOrgs;
        }
        let ends_an_owner = matches!(self.scope, Scope::Org(_))
            && current == Some(Role::Owner)
            && self.to != Some(Role::Owner);
        if ends_an_owner && !another_owner {
            return RoleChangeOutcome::LastOwner;
        }
        RoleChangeOutcome::Changed
    }
}

/// A role one person holds on all orgs (ADR-0111 §2): in every Org the server
/// knows, one created later included, and nowhere else. It is never Owner, and
/// it is no global role: what belongs to no Org stays with the install's owners.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllOrgsRole {
    /// The person, by Principal id.
    pub subject: String,
    /// [`Role::Viewer`] or [`Role::Admin`] ([`AllOrgsRole::may_be`]).
    pub role: Role,
    /// Who gave it, by Principal id.
    pub granted_by: String,
    /// Unix ms.
    pub granted_at: i64,
}

impl AllOrgsRole {
    /// Whether `role` can be given on all orgs.
    pub fn may_be(role: Role) -> bool {
        matches!(role, Role::Viewer | Role::Admin)
    }
}

/// Scarab-native RBAC: subject→role grants scoped to orgs/projects.
/// Authoritative in Scarab (ADR-0010/0049), even when seeded from a forge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rbac {
    pub bindings: Vec<Binding>,
}

impl Rbac {
    pub fn grant(&mut self, subject: impl Into<String>, scope: Scope, role: Role) {
        self.bindings.push(Binding {
            subject: subject.into(),
            scope,
            role,
        });
    }

    /// The highest role `subject` holds in `scope`. **An Org role inherits
    /// down** to the org's Projects (ADR-0049): asking at a Project scope
    /// also considers the enclosing Org's bindings.
    pub fn role_of(&self, subject: &str, scope: &Scope) -> Option<Role> {
        let org_scope = Scope::Org(scope.org().to_string());
        self.bindings
            .iter()
            .filter(|b| b.subject == subject && (b.scope.is(scope) || b.scope == org_scope))
            .map(|b| b.role)
            .max()
    }

    /// May `subject` perform `action` in `scope`?
    pub fn can(&self, subject: &str, scope: &Scope, action: Action) -> bool {
        self.role_of(subject, scope)
            .is_some_and(|r| r.allows(action))
    }
}

/// Durable store of role bindings (ADR-0049): the native model authz reads on
/// the hot path — **never** a live forge call. `role_of` applies Org→Project
/// inheritance, exactly like [`Rbac::role_of`].
#[async_trait]
pub trait RbacStore: Send + Sync {
    /// Natively grant, change or revoke a role on a person's behalf, unless
    /// [`RoleChange::decide`] refuses it. The rows it is decided on, those of
    /// whoever asks included, are read in the transaction that writes, and
    /// two changes in one Org take turns: two Owners revoking each other
    /// cannot both succeed, and an Owner demoted a moment ago changes nothing
    /// as one. A native row always wins over an import; a revoke is a durable
    /// tombstone, which later imports cannot resurrect.
    ///
    /// Whoever ends up with no role on the Org itself maintains none of its
    /// Environments (ADR-0103): the grants are deleted, each with an event.
    async fn change_role(&self, change: &RoleChange) -> Result<RoleChangeOutcome, IdentityError>;
    /// The highest role `subject` holds in `scope` now: given there, in its
    /// Org, or on all orgs ([`AllOrgsRole`]) when the server knows the Org.
    async fn role_of(&self, subject: &str, scope: &Scope) -> Result<Option<Role>, IdentityError>;
    /// The highest role given to `subject` in `scope` itself or its Org,
    /// without the one they hold on all orgs: what ends with a revoke there.
    async fn given_role_of(
        &self,
        subject: &str,
        scope: &Scope,
    ) -> Result<Option<Role>, IdentityError>;
    /// The highest role `subject` holds **anywhere** — any Org, any Project,
    /// all orgs
    /// (ADR-0073's coarse role skip: a caller who holds no role at or above
    /// an operation's minimum anywhere is refused for the role, not asked
    /// for a step-up). Tombstones grant nothing.
    async fn max_role(&self, subject: &str) -> Result<Option<Role>, IdentityError>;
    /// All live bindings within `org` (org- and project-scoped), each with
    /// the origin of its row: granted natively, or seeded by a forge import.
    async fn bindings(&self, org: &str) -> Result<Vec<(Binding, BindingOrigin)>, IdentityError>;
    /// Every Org in which `subject` holds a role now (Org- or
    /// Project-scoped), sorted (ADR-0073 §10: an Owner may reset a member's
    /// passkeys only when Owner of every one of them). A role on all orgs
    /// makes it every Org the server knows.
    async fn orgs_of(&self, subject: &str) -> Result<Vec<String>, IdentityError>;
    /// Every role `subject` holds now, in every Org: one read of the
    /// subject's own rows, where [`RbacStore::bindings`] reads a whole Org. A
    /// role on all orgs is one binding for each Org the server knows, beside
    /// the ones given there.
    async fn bindings_of(&self, subject: &str) -> Result<Vec<Binding>, IdentityError>;
    /// The people who hold a role on all orgs, by id.
    async fn all_orgs_roles(&self) -> Result<Vec<AllOrgsRole>, IdentityError>;
    /// The role `subject` holds on all orgs.
    async fn all_orgs_role_of(&self, subject: &str) -> Result<Option<Role>, IdentityError>;
    /// Give `grant`, in place of the one its person holds. `false`: they hold
    /// that role on all orgs already, and nothing is written.
    async fn grant_all_orgs_role(&self, grant: &AllOrgsRole) -> Result<bool, IdentityError>;
    /// Take the role on all orgs from `subject`. `false`: they hold none.
    async fn revoke_all_orgs_role(&self, subject: &str) -> Result<bool, IdentityError>;
    /// A forge import at `scope` through login provider `via` (ADR-0069 §5),
    /// atomically: each `(subject, role)` is seeded as an `import` row — never
    /// clobbering a native grant or a native revoke — recording `via`. With
    /// `prune`, this scope's `import` rows seeded through `via` (or before
    /// provenance was recorded) whose subject is absent from `seeds` are
    /// deleted: leaving the forge leaves Scarab. Returns how many were pruned.
    ///
    /// The caller must only prune on a COMPLETE listing.
    async fn import_seeds(
        &self,
        scope: &Scope,
        via: &str,
        seeds: &[(String, Role)],
        prune: bool,
    ) -> Result<u64, IdentityError>;
    /// Delete every `import` row for `subject` within `org`, Org- and
    /// Project-scoped, whichever provider seeded it (flow audit 0.14.0 M9):
    /// the person left the forge org. Native rows and native revokes are
    /// untouched. Returns the bindings deleted.
    async fn drop_org_imports(
        &self,
        subject: &str,
        org: &str,
    ) -> Result<Vec<Binding>, IdentityError>;
}

/// A server-side login session for a [`Principal`] (ADR-0032: PG-backed in
/// production; the store is a port so the backend is swappable).
///
/// Neither bearer secret is kept at rest in the clear (git-bug 51d6bcb): a
/// store keys the session by [`session_id_hash`] of `id` and never writes
/// `id` itself, and the CSRF token exists on this struct only as its hash —
/// the plaintext lives in the login response and the browser's cookie, and is
/// checked with [`Session::csrf_matches`]. So a database read (a backup, a
/// replica, a leaked dump) yields nothing that rides a session.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// The session id — the bearer secret behind the `scarab_session` cookie
    /// and a CLI's `Bearer`. In memory only: stores persist its hash.
    pub id: String,
    pub principal: Principal,
    /// Unix-ms expiry.
    pub expires_at: i64,
    /// [`csrf_hash`] of the session's CSRF token (ADR-0049): the token is
    /// random, minted with the session, double-submitted by browsers
    /// (readable cookie → `x-csrf-token` header) on every mutation. Bearer
    /// (API/CLI) requests never need it. Empty = no CSRF token, which
    /// matches nothing.
    #[serde(default)]
    pub csrf_hash: String,
    /// Unix-ms the login that minted this session completed (ADR-0073 §2).
    /// `0` = a session from before this was recorded, which is never
    /// "fresh".
    #[serde(default)]
    pub created_at: i64,
    /// How the login happened: [`LoginKind::Browser`] (the OAuth callback)
    /// or [`LoginKind::Api`] (the API/CLI exchange). `Unrecorded` (`""`) =
    /// from before this was recorded, never fresh.
    #[serde(default)]
    pub login_kind: LoginKind,
}

/// Never prints the session id (a bearer secret) or the CSRF hash.
impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id", &"<redacted>")
            .field("principal", &self.principal)
            .field("expires_at", &self.expires_at)
            .field("csrf_hash", &"<redacted>")
            .field("created_at", &self.created_at)
            .field("login_kind", &self.login_kind)
            .finish()
    }
}

/// What a [`SessionStore`] keys a session by: the hex SHA-256 of its id
/// (the same digest the step-up tables call `session_hash`). A plain digest,
/// as for [`api_token_hash`]: the id is 122 bits of CSPRNG output, not a
/// password.
pub fn session_id_hash(id: &str) -> String {
    api_token_hash(id)
}

/// What a [`Session`] keeps of its CSRF token: the hex SHA-256.
pub fn csrf_hash(token: &str) -> String {
    api_token_hash(token)
}

/// Constant-time equality of two byte strings (the length is not secret).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Session {
    /// Does `presented` (the `x-csrf-token` header) carry this session's CSRF
    /// token? Fails closed: a session with no token matches nothing. The
    /// compare runs over the digests, in constant time.
    pub fn csrf_matches(&self, presented: Option<&str>) -> bool {
        let Some(presented) = presented else {
            return false;
        };
        if self.csrf_hash.is_empty() {
            return false;
        }
        ct_eq(csrf_hash(presented).as_bytes(), self.csrf_hash.as_bytes())
    }

    /// Is the session still valid at `now_ms`?
    pub fn is_valid(&self, now_ms: i64) -> bool {
        now_ms < self.expires_at
    }

    /// Until when this session counts as a **fresh browser login** — the one
    /// thing that may enroll a first passkey (ADR-0073 §2). `None` for an
    /// API-exchange login and for a session from before logins were stamped.
    pub fn fresh_login_until(&self) -> Option<i64> {
        (self.login_kind == LoginKind::Browser && self.created_at > 0)
            .then(|| self.created_at + FRESH_LOGIN_MS)
    }
}

/// What a record bound to a login session by its id's hash learns of it
/// ([`SessionStore::binding_by_id_hash`]): who signed in, and until when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionBinding {
    pub principal: Principal,
    /// Unix ms; the session ends then.
    pub expires_at: i64,
}

impl SessionBinding {
    /// Is the session still valid at `now_ms`, as [`Session::is_valid`]?
    pub fn is_valid(&self, now_ms: i64) -> bool {
        now_ms < self.expires_at
    }
}

/// Which sessions [`SessionStore::end_sessions`] ends, and who ends them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndSessions {
    /// The Principals whose sessions end, by id: a person, and the accounts
    /// linked into theirs.
    pub of: Vec<String>,
    /// The [`session_id_hash`] of the one that stays.
    pub keep: Option<String>,
    /// The id of the Principal who asked.
    pub by: String,
}

/// Durable store of login sessions (ADR-0032). A session id (an opaque,
/// unguessable token) maps to its [`Session`].
///
/// Every method takes the session id in the clear — it is what a request
/// presents — and an implementation keys by [`session_id_hash`] of it and
/// never persists the id itself; `get` hands back a session whose `id` is the
/// one it was asked for (git-bug 51d6bcb).
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// Store a session and write the sign-in to the [`SignInLog`], through
    /// `provider` (the configured login provider's id; `None` without one). A
    /// row that cannot be written is logged by the server and keeps nobody
    /// out: the session is stored without it.
    async fn put(&self, session: &Session, provider: Option<&str>) -> Result<(), IdentityError>;
    async fn get(&self, id: &str) -> Result<Option<Session>, IdentityError>;
    /// Who is signed in with the session whose id hashes to `id_hash`
    /// ([`session_id_hash`]), and until when: what a record that holds only
    /// the hash (a frame session is bound to the viewer's login session this
    /// way) may learn of it. Never the CSRF token's hash.
    async fn binding_by_id_hash(
        &self,
        id_hash: &str,
    ) -> Result<Option<SessionBinding>, IdentityError>;
    /// Revoke a session (logout at `now_ms`), and write the sign-out to the
    /// [`SignInLog`]. A row that cannot be written is logged by the server,
    /// and the session ends without it. Deleting an unknown id is a no-op and
    /// leaves no row, nor does a session that had already expired.
    async fn delete(&self, id: &str, now_ms: i64) -> Result<(), IdentityError>;
    /// End the sessions `end` names that are live at `now_ms`, and write a
    /// [`SignInKind::Ended`] row for each. All or nothing: when a row cannot
    /// be written, every session stays. How many ended.
    async fn end_sessions(&self, end: &EndSessions, now_ms: i64) -> Result<u64, IdentityError>;
    /// Delete up to `limit` sessions that have expired at `now_ms`, and on the
    /// store's own clock; how many. Fewer than `limit` means none are left.
    /// They leave no row in the [`SignInLog`].
    async fn delete_expired_sessions(&self, now_ms: i64, limit: u32) -> Result<u64, IdentityError>;
}

// ---------------------------------------------------------------------------
// Issued API tokens (ADR-0049 amendment): the credential a machine can hold.
// ---------------------------------------------------------------------------

/// The prefix every issued API token's plaintext carries.
///
/// Two payoffs, both practical. The server routes on it instead of guessing
/// whether a bearer string is a session id or a token, so an expired session id
/// and a bad token cannot be confused for one another. And a secret scanner —
/// GitHub push protection, gitleaks — can be taught exactly one pattern for
/// "this is a Scarab credential, and it is loose".
pub const API_TOKEN_PREFIX: &str = "scarab_pat_";

/// The prefix of an `oauth` PrincipalToken's access secret (ADR-0086 §6):
/// accepted only at the one Plugin endpoint it was granted for, never on the
/// core routes.
pub const OAUTH_ACCESS_TOKEN_PREFIX: &str = "scarab_oat_";

/// The prefix of an OAuth grant's refresh secret (ADR-0086 §6).
pub const OAUTH_REFRESH_TOKEN_PREFIX: &str = "scarab_ort_";

/// How long a token may be issued for, in days. An expiry is **mandatory**
/// (see [`PrincipalToken`]); this only bounds how far out it may be pushed.
pub const MAX_API_TOKEN_DAYS: u32 = 365;

/// The stored identity of a token plaintext: its SHA-256, lowercase hex.
///
/// Hashed at rest rather than stored verbatim because a Scarab deployment backs
/// its Postgres up — the public demo dumps to R2 nightly — and a plaintext
/// column would replicate every live credential into object storage on a
/// schedule. A backup outlives a token by a long way.
///
/// A plain digest, not a slow KDF: this is 32 bytes of CSPRNG output, not a
/// password. There is nothing to brute-force and no user-chosen weakness to
/// stretch. Verification is a lookup keyed on this digest, so no comparison in
/// Scarab's own code branches on secret material.
pub fn api_token_hash(plaintext: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(plaintext.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The prefix of a **restricted** token's stored hash
/// ([`restricted_api_token_hash`]).
pub const RESTRICTED_API_TOKEN_HASH_PREFIX: &str = "r1:";

/// The domain a restricted token's hash is computed in, so it can never equal
/// [`api_token_hash`] of the same plaintext.
const RESTRICTED_API_TOKEN_HASH_DOMAIN: &[u8] = b"scarab-principal-token-restricted-v1\0";

/// The stored identity of a **restricted** token's plaintext (one with an
/// operation list, a kind other than `issued`, or an audience):
/// `r1:` + SHA-256 (lowercase hex) of the domain and the plaintext.
///
/// A server built before PrincipalTokens had restrictions looks tokens up by
/// [`api_token_hash`] alone and knows nothing of the restriction columns, so
/// during a rolling upgrade it would let a restricted token do everything its
/// role allows. Stored under this hash, a restricted token is a token that
/// server cannot find.
pub fn restricted_api_token_hash(plaintext: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(RESTRICTED_API_TOKEN_HASH_DOMAIN);
    hasher.update(plaintext.as_bytes());
    let mut out = String::from(RESTRICTED_API_TOKEN_HASH_PREFIX);
    for byte in hasher.finalize() {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// A PrincipalToken's **record** (ADR-0086 §6): everything about a token
/// except the one thing that would let someone use it. The plaintext exists
/// exactly once, in the response to the mint call; what survives here is
/// [`api_token_hash`] of it, held by the store rather than on this struct.
///
/// A token is not a second authorization model. It is a *narrowing* of an
/// existing [`Principal`]'s authority along three axes at once: down to one
/// [`Scope`], down to a [`Role`] at or below what its owner holds there, and,
/// when it carries an operation list, down to those ApiOperations. Everything
/// downstream ([`Rbac`], tenancy scoping) is unchanged.
///
/// **Restricted tokens are stored under another hash.** A token with an
/// operation list, a kind other than `issued`, or an audience is
/// [restricted](Self::is_restricted) and stored under
/// [`restricted_api_token_hash`], every other token under [`api_token_hash`]
/// ([`Self::stored_hash`]), and a lookup matches a row only under the hash its
/// restrictions call for ([`ApiTokenStore::by_hash`]). The invariant this
/// rests on: no code changes a row's restrictions in place, so a row's hash
/// always matches them; and any later code that mints restricted tokens (an
/// OAuth refresh rotation, say) stores them under the `r1:` hash too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalToken {
    /// Opaque row id. Safe to log, safe to show, safe to put in a revoke URL —
    /// it is not the credential.
    pub id: String,
    /// The human label chosen at mint ("demo keepalive", "laptop CLI"). This is
    /// what makes a token revocable in practice: nobody dares revoke a row they
    /// cannot identify.
    pub name: String,
    /// The [`Principal`] whose authority this token draws on. The token can
    /// never exceed what this subject holds *right now* — so offboarding a
    /// human disarms their tokens without anyone having to remember they
    /// existed.
    pub owner_subject: String,
    /// The single scope this token may act in. Org-scoped inherits down to the
    /// org's projects, exactly as a binding does; project-scoped covers only
    /// that project. There is no unscoped token: an untenanted resource sits in
    /// no scope for a token to cover, and a credential that can reach
    /// *everything* is the thing this design exists to avoid.
    pub scope: Scope,
    /// The **ceiling** the minter set, not the token's effective role. What the
    /// token can actually do is this capped by the owner's live authority — see
    /// [`PrincipalToken::effective_role`].
    pub role: Role,
    /// Unix-ms expiry. **Mandatory.** `values.yaml` already records why, about
    /// the workspace results token: it "carries no verb and never expires", and
    /// that pairing is exactly why it must never be reused for anything else.
    /// This credential carries a verb (`role`) and an expiry, both required, so
    /// that mistake is not made twice.
    pub expires_at: i64,
    /// Who minted it — kept separately from `owner_subject` so the audit
    /// question "who issued this?" survives even once the two can differ (a
    /// machine-owned token, should `Principal` grow that kind).
    pub created_by: String,
    /// Unix-ms mint time.
    pub created_at: i64,
    /// Unix-ms of the last request that presented this token, written back
    /// coarsely rather than on every request. A token whose last use nobody can
    /// see is a token nobody will ever dare revoke.
    pub last_used_at: Option<i64>,
    /// How many requests have presented this token. Approximate: the server
    /// counts calls in memory and adds them to the stored count in batches
    /// ([`ApiTokenStore::touch`]), so it lags by up to a minute and a replica
    /// that stops loses the calls it had not written yet.
    #[serde(default)]
    pub use_count: u64,
    /// Unix-ms revocation. Set means dead, forever — revocation is why this is
    /// an opaque secret in a table rather than a self-describing JWT, which
    /// could not be withdrawn before its own expiry.
    pub revoked_at: Option<i64>,
    /// How it was granted. Every token minted before PrincipalTokens had
    /// kinds is [`PrincipalTokenKind::Issued`].
    #[serde(default)]
    pub kind: PrincipalTokenKind,
    /// The ApiOperation ids it may use (`run.read`, `repo.dispatch`, …).
    /// `None`: no list, so every operation its role and scope allow, as every
    /// token before lists existed. `Some`: a request is refused unless its
    /// route's operation is in the list, and refused when the route names no
    /// operation (fail-closed).
    #[serde(default)]
    pub operations: Option<Vec<String>>,
    /// The one URL it may be used at (RFC 8707). Always `None` for an issued
    /// token; the server refuses to authenticate an issued token that has one.
    #[serde(default)]
    pub audience: Option<String>,
    /// The OAuth client an `oauth` token was granted to. `None` for an issued
    /// token.
    #[serde(default)]
    pub oauth_client: Option<String>,
}

/// The kinds of [`PrincipalToken`] (ADR-0086 §6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalTokenKind {
    /// A `scarab_pat_` token a person minted for themselves: an API token.
    #[default]
    Issued,
    /// A token granted to an app through a consent page. It is accepted only
    /// at its audience, never approves a Gate, and nothing mints one yet.
    Oauth,
    /// A `scarab_pat_` token a person minted for an agent or a service that
    /// acts for them (ADR-0110 §8). It is theirs, with the limits of an app.
    /// A kind of its own rather than a mark beside `issued`: a server that
    /// does not know it refuses the token, where it would ignore a mark.
    Agent,
    /// A `scarab_sat_` token of a service account (ADR-0110 §4).
    Service,
}

impl PrincipalTokenKind {
    /// Does the person who owns the token use it themselves? Every other kind
    /// is in the hands of an app, an agent or a service, which may not
    /// approve a gate, give a secret input, upload a file or ask its owner to
    /// confirm anything. The one place that decides it: a new kind answers
    /// here.
    pub fn used_by_its_owner(self) -> bool {
        match self {
            Self::Issued => true,
            Self::Oauth | Self::Agent | Self::Service => false,
        }
    }

    /// The stored and wire name: `issued`, `oauth`, `agent` or `service`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Issued => "issued",
            Self::Oauth => "oauth",
            Self::Agent => "agent",
            Self::Service => "service",
        }
    }

    /// The kind a stored name reads as; `None` for a name this binary does
    /// not know, which a reader refuses rather than defaults.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "issued" => Some(Self::Issued),
            "oauth" => Some(Self::Oauth),
            "agent" => Some(Self::Agent),
            "service" => Some(Self::Service),
            _ => None,
        }
    }
}

/// The name [`PrincipalToken`] had before it had kinds. The routes, the
/// `scarab_pat_` prefix and the `api_tokens` table keep that name too.
pub type ApiToken = PrincipalToken;

impl PrincipalToken {
    /// Does it carry a restriction a server built before PrincipalTokens had
    /// them would ignore: an operation list, a kind other than `issued`, or an
    /// audience?
    pub fn is_restricted(&self) -> bool {
        self.operations.is_some()
            || self.kind != PrincipalTokenKind::Issued
            || self.audience.is_some()
    }

    /// The hash to store this token under for `plaintext`:
    /// [`restricted_api_token_hash`] when it [is restricted](Self::is_restricted),
    /// [`api_token_hash`] otherwise.
    pub fn stored_hash(&self, plaintext: &str) -> String {
        if self.is_restricted() {
            restricted_api_token_hash(plaintext)
        } else {
            api_token_hash(plaintext)
        }
    }

    /// Is this token still usable at `now_ms`? Revocation beats expiry beats
    /// everything; neither is a judgement call.
    pub fn is_live(&self, now_ms: i64) -> bool {
        self.revoked_at.is_none() && now_ms < self.expires_at
    }

    /// Does this token's scope reach `scope`? Org→Project inheritance only —
    /// the same direction [`Rbac::role_of`] applies, never upward. A token
    /// scoped to one Project cannot read a sibling's runs, which is the
    /// ADR-0049 cross-tenant leak re-asserted on this credential.
    pub fn covers(&self, scope: &Scope) -> bool {
        match &self.scope {
            Scope::Org(org) => scope.org() == org,
            Scope::Project { .. } => self.scope.is(scope),
        }
    }

    /// The role this token actually carries, given `live` — the role its owner
    /// holds in the requested scope *at this moment*.
    ///
    /// The minimum of the two, and `None` if the owner holds nothing. Both
    /// halves matter. The ceiling is what makes least-privilege possible: an
    /// Owner can issue a token that only dispatches one repo's pipeline, which
    /// the easy implementation — copying the minter's principal into the row,
    /// exactly as `sessions` denormalises it — could never express. The live
    /// half is what keeps that grant honest afterwards: demote the owner and
    /// every token they hold demotes with them, in the same instant, with no
    /// list to walk.
    pub fn effective_role(&self, live: Option<Role>) -> Option<Role> {
        live.map(|live| live.min(self.role))
    }

    /// May this token be used for the ApiOperation `operation` (the matched
    /// route's, `None` when the request matched none)? A token with no list
    /// may use any; a token with a list only one it names, and never one
    /// whose operation is unknown.
    pub fn admits_operation(&self, operation: Option<&str>) -> bool {
        match &self.operations {
            // A service account's token always has a list (ADR-0110 §4).
            None => self.kind != PrincipalTokenKind::Service,
            Some(allowed) => operation.is_some_and(|op| allowed.iter().any(|a| a == op)),
        }
    }
}

/// The Idempotency key of a request that mints a token, as the store keeps it:
/// two digests, never the key itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MintKey {
    /// The digest of the key with the person who sent it.
    pub key: String,
    /// The digest of what the request asked for.
    pub request: String,
}

/// What the store holds for a [`MintKey`] that minted a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsedMintKey {
    /// [`MintKey::request`] of the request that minted the token: what a
    /// repeated request is compared with.
    pub request: String,
    /// `None` once the token was deleted
    /// ([`ApiTokenStore::delete_ended_tokens`]). The key stays used until
    /// [`ApiTokenStore::delete_old_mint_keys`] deletes it too.
    pub token: Option<KeyedToken>,
}

/// The token a [`MintKey`] minted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyedToken {
    pub token: PrincipalToken,
    /// The hash of its value now, for [`ApiTokenStore::replace_unused_value`].
    pub stored_hash: String,
}

/// Durable store of issued API tokens (ADR-0049 amendment). Keyed on the
/// [`api_token_hash`] of the plaintext, so the store never holds a usable
/// credential either.
#[async_trait]
pub trait ApiTokenStore: Send + Sync {
    /// Record a freshly minted token. `hash` is [`api_token_hash`] of the
    /// plaintext the caller is about to return once and forget.
    async fn put(&self, token: &PrincipalToken, hash: &str) -> Result<(), IdentityError>;
    /// [`Self::put`], and `key` as the token's Idempotency key, both or neither.
    /// `false`, with nothing written, when the key minted a token before, a
    /// deleted one included.
    async fn put_keyed(
        &self,
        token: &PrincipalToken,
        hash: &str,
        key: &MintKey,
    ) -> Result<bool, IdentityError>;
    /// What the Idempotency key with digest `key` ([`MintKey::key`]) minted,
    /// live or not. `None` for a key that minted nothing.
    async fn by_mint_key(&self, key: &str) -> Result<Option<UsedMintKey>, IdentityError>;
    /// Give token `id` the value `hash` stands for, so that its value until now
    /// authenticates nothing. `false`, with nothing written, when the token was
    /// used or revoked, or its hash is no longer `seen`: another request
    /// replaced the value since the caller read it.
    async fn replace_unused_value(
        &self,
        id: &str,
        seen: &str,
        hash: &str,
    ) -> Result<bool, IdentityError>;
    /// The token a presented plaintext hashes to, live or not — expiry and
    /// revocation are the caller's decision ([`PrincipalToken::is_live`]) so that
    /// "this token is revoked" stays distinguishable from "no such token" in
    /// the code, even though both answer 401 on the wire.
    ///
    /// `plain_hash` is [`api_token_hash`] of the plaintext and
    /// `restricted_hash` its [`restricted_api_token_hash`]. A row matches only
    /// under the hash its restrictions call for: an unrestricted row under
    /// `plain_hash`, a [restricted](PrincipalToken::is_restricted) one under
    /// `restricted_hash`. A restricted row stored under a plain hash is never
    /// found.
    async fn by_hash(
        &self,
        plain_hash: &str,
        restricted_hash: &str,
    ) -> Result<Option<PrincipalToken>, IdentityError>;
    /// The token record with row id `id`, live or not (ADR-0073: a
    /// StepUpConfirmationRequest's replay re-checks its requesting token by
    /// id, never by plaintext).
    async fn by_id(&self, id: &str) -> Result<Option<PrincipalToken>, IdentityError>;
    /// Every token issued within `org` — org- and project-scoped alike —
    /// newest first. Records only; there is no plaintext to return.
    async fn list(&self, org: &str) -> Result<Vec<PrincipalToken>, IdentityError>;
    /// Every token `owner` holds, in every org, newest first — what a person
    /// sees under their own account.
    async fn list_owned(&self, owner: &str) -> Result<Vec<PrincipalToken>, IdentityError>;
    /// Revoke `id` at `now_ms`. `false` if no such token, or it was already
    /// revoked — revocation is idempotent but not silent. `record` is written
    /// with the revocation.
    async fn revoke(
        &self,
        id: &str,
        now_ms: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<bool, IdentityError>;
    /// Record `uses` calls, the last of them at `now_ms`: add `uses` to the
    /// stored count and move `last_used_at` forward (never back). Called
    /// coarsely, and best-effort: a failed write here must never fail the
    /// request it was observing.
    async fn touch(&self, id: &str, now_ms: i64, uses: u64) -> Result<(), IdentityError>;
    /// Delete up to `limit` tokens that expired or were revoked, whichever came
    /// first, `kept_ms` or longer before `now_ms`, and on the store's own clock;
    /// how many. Fewer than `limit` means none are left. The [`MintKey`] of
    /// each stays used.
    async fn delete_ended_tokens(
        &self,
        now_ms: i64,
        kept_ms: i64,
        limit: u32,
    ) -> Result<u64, IdentityError>;
    /// Delete up to `limit` [`MintKey`]s first used `kept_ms` or longer before
    /// `now_ms`, on both clocks as above, whose token was deleted; how many. A
    /// request with such a key mints a token again.
    async fn delete_old_mint_keys(
        &self,
        now_ms: i64,
        kept_ms: i64,
        limit: u32,
    ) -> Result<u64, IdentityError>;
}

// ---------------------------------------------------------------------------
// Identity links (ADR-0069): a Principal is a Scarab record; each provider
// identity it holds is pinned by the provider's IMMUTABLE id, never its login.
// ---------------------------------------------------------------------------

/// One provider's account of who just signed in (ADR-0069 §1).
///
/// `(provider, external_id)` is the key. `handle` is what the person is called
/// there *today* — a forge `login`, a verified email — and is refreshed on
/// every sign-in, so it is only ever used to mint a readable id and to display.
/// Keying on it is exactly the recycled-login takeover this type exists to end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderIdentity {
    /// The configured provider's stable id (`github`, `okta`, `default`).
    pub provider: String,
    /// The provider's immutable user id: OIDC `sub`, else the numeric `id`.
    pub external_id: String,
    pub handle: String,
    pub email: Option<String>,
    pub email_verified: bool,
    pub display_name: Option<String>,
}

/// A Principal's own record (ADR-0069 §1, ADR-0080). Rows are never
/// deleted: a handle, once minted, is never minted again — that is what
/// stops a freed handle from being claimed by whoever produces the same
/// string next.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalRecord {
    /// The random, immutable id ([`is_principal_id`]): the key every binding,
    /// token and approver list stores.
    pub id: String,
    /// The readable, frozen handle (`github:alice`).
    pub handle: String,
    pub display_name: Option<String>,
    pub created_at: i64,
    /// `None` until someone has actually signed in as this Principal.
    pub claimed_at: Option<i64>,
    /// The id of the Principal this one was folded into, once it has been.
    pub merged_into: Option<String>,
    /// A person, or a service account (ADR-0110 §2).
    #[serde(default)]
    pub kind: PrincipalKind,
}

/// A Principal as a search returns it (ADR-0069 §3): enough for an admin to
/// pick the right person in a typeahead — the handle they will type, what
/// the person is called, and whether anyone has signed in as them yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalMatch {
    pub id: String,
    pub handle: String,
    pub display_name: Option<String>,
    /// `false` = created by a forge import; nobody has signed in as it yet.
    pub claimed: bool,
    pub identities: Vec<ProviderIdentity>,
}

/// A Principal's membership of an org as the forge reported it at sign-in
/// (git-bug 205c39b): the person was a member of the forge org (or was the
/// account) that one of the org's connections serves. It lists the person
/// on the org's Members page and grants nothing: roles come only from
/// bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgeOrgMembership {
    /// The Principal's id.
    pub principal: String,
    /// The login provider whose sign-in reported it.
    pub provider: String,
    /// When that sign-in was, in milliseconds.
    pub seen_at: i64,
}

/// How long an org keeps a visit: 90 days after the person last opened it.
pub const ORG_VISIT_RETENTION_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// A person who signed in and opened an org's pages: the first and the
/// latest time the server recorded it, in milliseconds. Opening an org
/// grants nothing; it lists the person for the org's admins to give a role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgVisit {
    /// The Principal's id.
    pub principal: String,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
}

/// The prefix of every Principal id (ADR-0080).
pub const PRINCIPAL_ID_PREFIX: &str = "p_";

/// Is `s` shaped like a Principal id: `p_` and 32 lowercase hex characters
/// (a UUID v4 without its dashes)? A handle never is ([`base_handle`]
/// qualifies a legacy subject of this shape), so the shape alone tells the
/// two forms apart.
pub fn is_principal_id(s: &str) -> bool {
    s.strip_prefix(PRINCIPAL_ID_PREFIX).is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// A Principal id from 16 random bytes (a UUID v4's): `p_` + 32 hex. The
/// randomness comes from the caller — a CSPRNG is I/O and stays out of this
/// crate.
pub fn principal_id_from_bytes(bytes: [u8; 16]) -> String {
    let mut out = String::with_capacity(34);
    out.push_str(PRINCIPAL_ID_PREFIX);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Escape `%`, `_` and `\` so a typed query is matched literally by `LIKE`.
pub fn like_literal(q: &str) -> String {
    q.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// What linking an identity to a signed-in Principal did (ADR-0069 §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum LinkOutcome {
    /// The identity was new to Scarab; it now belongs to the caller.
    Attached,
    /// It already was the caller's.
    AlreadyLinked,
    /// It was the ONLY identity of Principal `from`, and `from` was folded
    /// into the caller: its bindings, approver entries and tokens now name
    /// the caller, its sessions are gone, and its id is kept (`merged_into`)
    /// so it can never be minted again. `removed_passkeys`: the ids of
    /// `from`'s passkeys, deleted by the merge (ADR-0079 §3: a passkey is
    /// registered for one Principal and never moves).
    Merged {
        /// The folded Principal's id.
        from: String,
        /// Its handle, for the message the person reads.
        #[serde(default)]
        from_handle: String,
        removed_passkeys: Vec<String>,
    },
    /// `from` holds passkeys, and the link carried no proof from one of
    /// them ([`FoldedPasskey::Unproven`]): nothing changed. Proving the
    /// sign-in proves control of the identity, not the right to move
    /// `from`'s Scarab authority (ADR-0079 §1, §2).
    NeedsFoldedPasskey {
        from: String,
        #[serde(default)]
        from_handle: String,
    },
}

/// What a link has proven about the Principal it may fold in
/// ([`IdentityStore::link`], ADR-0079 §2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoldedPasskey {
    /// Nothing beyond the OAuth round-trip: a merge of a Principal that
    /// holds any passkey answers [`LinkOutcome::NeedsFoldedPasskey`].
    Unproven,
    /// An assertion from passkey `id` was verified. The merge proceeds only
    /// if that passkey belongs to the Principal being folded in.
    Proven(String),
}

/// Can `s` stand in a minted id as-is? Deliberately narrow: no `:` (it would
/// leave the provider's namespace) and no `~` (the suffix separator — a handle
/// carrying one could pre-mint someone else's `~2`).
fn is_clean_handle(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '+' | '-'))
}

/// The handle a NEW Principal for `identity` is minted under, before any
/// suffix (ADR-0069 §2). `unqualified` is the legacy subject an
/// `unqualified_ids` provider would always have produced (`sub` → `login` →
/// `id`); it is kept bare so pre-upgrade bindings, tokens and approver
/// entries keep resolving — unless it carries a `:` or `~`, which would let
/// it sit in another provider's namespace, squat a suffix or read as a member
/// group's id ([`MemberGroupId`]), or has the shape of a Principal id
/// (ADR-0080), in which case it is qualified like any other.
pub fn base_handle(identity: &ProviderIdentity, unqualified: Option<&str>) -> String {
    if let Some(legacy) =
        unqualified.filter(|l| !l.is_empty() && !l.contains([':', '~']) && !is_principal_id(l))
    {
        return legacy.to_string();
    }
    if is_clean_handle(&identity.handle) {
        format!("{}:{}", identity.provider, identity.handle)
    } else {
        // An opaque id is ugly but unambiguous; `~` is the one character it
        // may not carry.
        format!(
            "{}:{}",
            identity.provider,
            identity.external_id.replace('~', "%7E")
        )
    }
}

/// The `n`th candidate for `base`: the base itself, then `base~2`, `base~3`, …
/// A suffix is taken whenever the base exists **at all** (claimed, unclaimed
/// or merged, in any case) — never only when its holder looks like someone
/// else.
pub fn handle_candidate(base: &str, n: u32) -> String {
    if n <= 1 {
        base.to_string()
    } else {
        format!("{base}~{n}")
    }
}

/// How a sign-in or an import may treat an unclaimed **legacy placeholder**
/// (ADR-0080 §6): a Principal migration 0093 created for a pre-0052 binding
/// subject that named nobody.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placeholder {
    /// Never adopt one: a handle a placeholder holds is taken, as any other.
    Never,
    /// Adopt the placeholder whose handle is exactly the base: only an
    /// `unqualified_ids` provider, which produces the same bare strings the
    /// pre-0052 server stored, passes this.
    AdoptExact,
}

/// Durable store of Principals and their pinned provider identities.
#[async_trait]
pub trait IdentityStore: Send + Sync {
    /// Sign-in. Returns the id of the Principal pinned to `(provider,
    /// external_id)` — refreshing its handle/email and marking it claimed — or,
    /// for an identity never seen, a **freshly minted** Principal (a new
    /// random id) under the first free [`handle_candidate`] of
    /// `base_handle`, compared ignoring case. Under
    /// [`Placeholder::AdoptExact`], an unclaimed legacy placeholder whose
    /// handle is exactly `base_handle` is adopted instead of minting `~2`.
    ///
    /// Never attaches a new identity to an existing Principal: that happens
    /// only through an explicit, proven link. A login whose handle matches
    /// someone else's id therefore gets its own `~N` id and inherits nothing.
    async fn sign_in(
        &self,
        identity: &ProviderIdentity,
        base_handle: &str,
        placeholder: Placeholder,
        now_ms: i64,
    ) -> Result<PrincipalRecord, IdentityError>;
    /// Forge import (ADR-0069 §5): the Principal pinned to `identity`, its
    /// handle refreshed — or, for an account nobody has signed in as yet, a
    /// freshly minted **unclaimed** one (`claimed_at` NULL) holding it. Never
    /// claims: whoever later signs in with this exact identity does, and
    /// nobody else can.
    async fn pin(
        &self,
        identity: &ProviderIdentity,
        base_handle: &str,
        placeholder: Placeholder,
        now_ms: i64,
    ) -> Result<PrincipalRecord, IdentityError>;
    /// The Principal pinned to `(provider, external_id)`, if any. A lookup
    /// only: it never mints, claims or refreshes. Merges are not followed;
    /// pass the id to [`resolve_principal`].
    async fn pinned(
        &self,
        provider: &str,
        external_id: &str,
    ) -> Result<Option<String>, IdentityError>;
    /// The Principal record for `id`, if one was ever minted.
    async fn principal(&self, id: &str) -> Result<Option<PrincipalRecord>, IdentityError>;
    /// The Principals a typed `handle` may name: the one whose handle is
    /// exactly `handle`, else every one whose handle equals it ignoring case
    /// (more than one only for case-only duplicates minted before ADR-0080).
    async fn by_handle(&self, handle: &str) -> Result<Vec<PrincipalRecord>, IdentityError>;
    /// The Principals `refs` name, each by id or exact handle (ADR-0080 §3:
    /// history holds either). A ref that names nobody is left out.
    async fn lookup_many(&self, refs: &[String]) -> Result<Vec<PrincipalRecord>, IdentityError> {
        let mut out = Vec::new();
        for r in refs {
            if let Some(p) = lookup_principal(self, r).await? {
                if !out.iter().any(|o: &PrincipalRecord| o.id == p.id) {
                    out.push(p);
                }
            }
        }
        Ok(out)
    }
    /// Every identity pinned to Principal `id`, ordered by provider.
    async fn identities_of(&self, id: &str) -> Result<Vec<ProviderIdentity>, IdentityError>;
    /// [`identities_of`](Self::identities_of) for each of `ids`: a list of
    /// people asks once, not once per row. An id with no identity (or no
    /// Principal) has no entry. The default reads one id at a time; a store
    /// that can read them in one query overrides it.
    async fn identities_of_many(
        &self,
        ids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<ProviderIdentity>>, IdentityError> {
        let mut out = std::collections::HashMap::new();
        for id in ids {
            let held = self.identities_of(id).await?;
            if !held.is_empty() {
                out.insert(id.clone(), held);
            }
        }
        Ok(out)
    }
    /// Attach `identity` — just proven by an OAuth round-trip the signed-in
    /// `principal` completed — to `principal` (ADR-0069 §6). Held by another
    /// Principal whose only identity it is → merge that one into `principal`,
    /// atomically; held by a Principal with other identities, or `principal`
    /// already holding a different account on this provider → `Conflict`.
    /// A merge of a Principal that holds any passkey (a flagged one too) is
    /// made only under [`FoldedPasskey::Proven`] with one of its passkeys,
    /// decided in the same transaction as the merge (ADR-0079 §2). Never
    /// matches anything by email.
    async fn link(
        &self,
        principal: &str,
        identity: &ProviderIdentity,
        now_ms: i64,
        folded: &FoldedPasskey,
    ) -> Result<LinkOutcome, IdentityError>;
    /// Detach `principal`'s identity on `provider`, and with it the role
    /// bindings imported through that account (`import` rows seeded via
    /// `provider`, in every scope) and the org memberships its sign-ins
    /// reported, all in one transaction (ADR-0069 §6): a forge account the
    /// person no longer holds stops granting roles. Native bindings, and
    /// bindings imported through another provider, stay.
    ///
    /// Refuses (`Conflict`), in that transaction and before anything is
    /// deleted, what [`unlink_refusal`] refuses: the last identity, or the
    /// last one on a provider in `keep_one_of` (the providers people can
    /// sign in with) — either would leave a Principal nobody can sign in as.
    /// A refused unlink keeps the imported bindings. A store that cannot
    /// reach the role bindings refuses every unlink rather than leave the
    /// roles behind.
    async fn unlink(
        &self,
        principal: &str,
        provider: &str,
        keep_one_of: &[&str],
    ) -> Result<(), IdentityError>;
    /// Every Principal folded into `id`, transitively (ADR-0069 §6) — an
    /// owners entry naming one of their handles still means this Principal.
    async fn aliases_of(&self, id: &str) -> Result<Vec<PrincipalRecord>, IdentityError>;
    /// Unmerged Principals among the ids in `among` whose handle or a
    /// provider handle starts with `query`, or whose display name contains
    /// it (case-insensitive), ordered by handle, at most `limit`. `among`
    /// filters before the limit: people outside it never take a place.
    async fn search(
        &self,
        query: &str,
        among: &[String],
        limit: usize,
    ) -> Result<Vec<PrincipalMatch>, IdentityError>;
    /// Replace the orgs `principal` belongs to through `provider` with
    /// `orgs`, each seen at `now_ms` (git-bug 205c39b). A sign-in records
    /// what the forge reported, so an org the person has left drops out at
    /// their next sign-in. A row for an org in `kept` stays as it was: the
    /// forge did not say whether the person is still a member. Other
    /// providers' memberships are kept.
    async fn replace_forge_org_memberships(
        &self,
        principal: &str,
        provider: &str,
        orgs: &[String],
        kept: &[String],
        now_ms: i64,
    ) -> Result<(), IdentityError>;
    /// The forge memberships recorded for `org`, one per Principal and
    /// provider, by Principal id. A Principal merged into another is left
    /// out: the person signs in as the merge target from then on.
    async fn forge_org_memberships(
        &self,
        org: &str,
    ) -> Result<Vec<ForgeOrgMembership>, IdentityError>;
    /// Replace `org`'s memberships through `provider` with the Principals
    /// pinned to `(provider, id)` for each id in `external_ids`, each seen
    /// at `now_ms` or its later stored time (a sign-in during the listing
    /// is not moved back), in one transaction (git-bug 14e1dd0): a background
    /// listing of the org's members. A member nobody has signed in as (no
    /// Principal pinned) records nothing and mints nothing; a row for
    /// someone the listing left out goes. Other orgs and other providers'
    /// rows are kept.
    async fn replace_org_forge_members(
        &self,
        org: &str,
        provider: &str,
        external_ids: &[String],
        now_ms: i64,
    ) -> Result<(), IdentityError>;
    /// Record that `principal` opened `org` at `at_ms`: the first time is
    /// kept, the latest is moved forward and never back. The org's rows last
    /// seen more than [`ORG_VISIT_RETENTION_MS`] before `at_ms` are deleted.
    async fn record_org_visit(
        &self,
        org: &str,
        principal: &str,
        at_ms: i64,
    ) -> Result<(), IdentityError>;
    /// Every person who opened `org` at or after `since_ms`, by Principal id.
    /// A Principal merged into another is left out, as in
    /// [`forge_org_memberships`](Self::forge_org_memberships).
    async fn org_visits(&self, org: &str, since_ms: i64) -> Result<Vec<OrgVisit>, IdentityError>;
    /// Whether `principal` has a membership through `provider` in any of
    /// `orgs` (git-bug 14e1dd0): a sign-in that finds none asks the forge
    /// itself rather than wait for the background listing.
    async fn has_forge_org_membership(
        &self,
        principal: &str,
        provider: &str,
        orgs: &[String],
    ) -> Result<bool, IdentityError>;
}

/// The Principal `reference` names, by id or by exact handle (ADR-0080 §3):
/// the one lookup every read of a stored person reference uses, because
/// history written before ADR-0080 holds handles and history written after
/// it holds ids. Merges are **not** followed — a reference keeps meaning the
/// Principal that acted. `None`: the string names no Principal (a webhook
/// Actor, `plugin:<name>`, `external:<step>`), and is shown as stored.
pub async fn lookup_principal<S: IdentityStore + ?Sized>(
    store: &S,
    reference: &str,
) -> Result<Option<PrincipalRecord>, IdentityError> {
    if is_principal_id(reference) {
        if let Some(p) = store.principal(reference).await? {
            return Ok(Some(p));
        }
    }
    Ok(store
        .by_handle(reference)
        .await?
        .into_iter()
        .find(|p| p.handle == reference))
}

/// What an admin-typed subject means (ADR-0069 §3, ADR-0080 §2): the live
/// Principal it names — by id, else by exact handle, else by the one handle
/// that matches ignoring case — following merges to their target. `None` =
/// no such Principal was ever minted, which is a refusal: a string nobody
/// holds would be claimed by whoever next produced it at sign-in. Two
/// case-only duplicates matching is a `Conflict` naming both.
///
/// A service account is a `Conflict` too (ADR-0110 §2): everything typed
/// through here names a person (an approver, a group's member, a
/// maintainer, whoever gets a role), and a service account gets its roles on
/// its own page.
pub async fn resolve_principal_record(
    store: &dyn IdentityStore,
    subject: &str,
) -> Result<Option<PrincipalRecord>, IdentityError> {
    let typed = subject.trim();
    let first = if is_principal_id(typed) {
        store.principal(typed).await?
    } else {
        None
    };
    let first = match first {
        Some(p) => p,
        None => {
            let mut found = store.by_handle(typed).await?;
            match found.len() {
                0 => return Ok(None),
                1 => found.remove(0),
                _ => {
                    found.sort_by(|a, b| a.handle.cmp(&b.handle));
                    return Err(IdentityError::Conflict(format!(
                        "`{typed}` matches more than one person when case is ignored ({}); \
                         type the handle exactly",
                        found
                            .iter()
                            .map(|p| format!("`{}`", p.handle))
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
        }
    };
    let mut p = first;
    // A merge target can itself be merged later; the chain is short, and a
    // bound keeps a corrupt cycle from spinning.
    for _ in 0..16 {
        match p.merged_into.clone() {
            None if p.kind == PrincipalKind::ServiceAccount => {
                return Err(IdentityError::Conflict(format!(
                    "`{}` is a service account, and only a person can be named here",
                    p.handle
                )))
            }
            None => return Ok(Some(p)),
            Some(next) => match store.principal(&next).await? {
                Some(n) => p = n,
                None => return Ok(None),
            },
        }
    }
    Err(IdentityError::Issuance(format!(
        "principal `{subject}` has a merge chain that does not end"
    )))
}

/// [`resolve_principal_record`]'s id: what a write stores.
pub async fn resolve_principal(
    store: &dyn IdentityStore,
    subject: &str,
) -> Result<Option<String>, IdentityError> {
    Ok(resolve_principal_record(store, subject)
        .await?
        .map(|p| p.id))
}

/// Why a Principal holding identities on `held` providers may not unlink its
/// `provider` one, or `None` when it may: it holds none there; it is their
/// last identity; or what would remain holds none on a provider in
/// `keep_one_of`. The rule every [`IdentityStore::unlink`] enforces, and
/// what a caller checks before it does anything the unlink would undo.
pub fn unlink_refusal(held: &[String], provider: &str, keep_one_of: &[&str]) -> Option<String> {
    if !held.iter().any(|p| p == provider) {
        return Some(format!("no {provider} account is linked"));
    }
    let keeps_one = held
        .iter()
        .any(|p| p != provider && keep_one_of.contains(&p.as_str()));
    if held.len() == 1 || !keeps_one {
        return Some(format!(
            "{provider} is your only way to sign in — link an account you can sign in with first"
        ));
    }
    None
}

/// Errors from identity operations.
#[derive(Debug, thiserror::Error)]
pub enum IdentityError {
    #[error("authentication failed")]
    AuthFailed,
    #[error("token issuance failed: {0}")]
    Issuance(String),
    #[error("access denied")]
    Denied,
    /// The request contradicts who holds what (ADR-0069): an identity already
    /// held by someone the caller cannot prove they are, a second account on
    /// one provider, unlinking the last way in. The message says which.
    #[error("{0}")]
    Conflict(String),
    /// A sign-in through a link-only provider (`login: false`): an account
    /// on it can be linked to someone already signed in, never signed in
    /// with. Carries the provider id.
    #[error("`{0}` is link-only: nobody signs in with it")]
    LinkOnly(String),
}

/// Inbound login via OAuth / OIDC.
#[async_trait]
pub trait Authenticator: Send + Sync {
    /// Exchange an OAuth/OIDC credential (code or token) for a [`Principal`].
    async fn authenticate(&self, credential: &str) -> Result<Principal, IdentityError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unpinned_principal_is_its_own_handle() {
        let p = Principal::unpinned("dev", Some("Dev".into()), vec![Role::Admin]);
        assert_eq!(p.subject, "dev");
        assert_eq!(p.handle(), "dev");
        assert_eq!(p.display_name.as_deref(), Some("Dev"));
        assert_eq!(p.roles, vec![Role::Admin]);
    }

    #[test]
    fn role_capabilities_follow_the_hierarchy() {
        // Everyone reads.
        for r in [Role::Viewer, Role::Member, Role::Admin, Role::Owner] {
            assert!(r.allows(Action::Read));
        }
        // Write is Member and up.
        assert!(!Role::Viewer.allows(Action::Write));
        assert!(Role::Member.allows(Action::Write));
        assert!(Role::Owner.allows(Action::Write));
        // Administer is Admin and up.
        assert!(!Role::Member.allows(Action::Administer));
        assert!(Role::Admin.allows(Action::Administer));
        assert!(Role::Owner.allows(Action::Administer));
    }

    #[test]
    fn role_ordering_is_least_to_most_privileged() {
        assert!(Role::Viewer < Role::Member);
        assert!(Role::Member < Role::Admin);
        assert!(Role::Admin < Role::Owner);
    }

    #[test]
    fn rbac_resolves_highest_role_in_scope_and_decides() {
        let scope = Scope::Project {
            org: "acme".into(),
            name: "app".into(),
        };
        let other = Scope::Org("acme".into());
        let mut rbac = Rbac::default();
        rbac.grant("alice", scope.clone(), Role::Viewer);
        rbac.grant("alice", scope.clone(), Role::Admin); // highest wins
        rbac.grant("bob", scope.clone(), Role::Viewer);

        assert_eq!(rbac.role_of("alice", &scope), Some(Role::Admin));
        assert!(rbac.can("alice", &scope, Action::Write));
        assert!(rbac.can("alice", &scope, Action::Administer));

        // bob is only a Viewer here → may read but not write.
        assert!(rbac.can("bob", &scope, Action::Read));
        assert!(!rbac.can("bob", &scope, Action::Write));

        // A Project binding does NOT bubble up to the Org scope, and unknown
        // subjects are denied.
        assert_eq!(rbac.role_of("alice", &other), None);
        assert!(!rbac.can("carol", &scope, Action::Read));
    }

    #[test]
    fn org_role_inherits_down_to_its_projects_only() {
        let mut rbac = Rbac::default();
        rbac.grant("alice", Scope::Org("acme".into()), Role::Member);

        let app = Scope::Project {
            org: "acme".into(),
            name: "app".into(),
        };
        let foreign = Scope::Project {
            org: "evil".into(),
            name: "app".into(),
        };
        // The org role reaches every project of THAT org…
        assert_eq!(rbac.role_of("alice", &app), Some(Role::Member));
        assert!(rbac.can("alice", &app, Action::Write));
        // …and no project of any other org (cross-tenant denial).
        assert_eq!(rbac.role_of("alice", &foreign), None);
        assert!(!rbac.can("alice", &foreign, Action::Read));

        // A project binding maxes with the inherited org role.
        rbac.grant("alice", app.clone(), Role::Admin);
        assert_eq!(rbac.role_of("alice", &app), Some(Role::Admin));
    }

    #[test]
    fn principal_can_checks_any_held_role() {
        let p = Principal {
            subject: "alice".into(),
            handle: String::new(),
            display_name: None,
            roles: vec![Role::Viewer, Role::Member],
        };
        assert!(p.can(Action::Write)); // via Member
        assert!(!p.can(Action::Administer));
    }

    #[test]
    fn session_validity_tracks_expiry() {
        let s = Session {
            id: "sid".into(),
            principal: Principal {
                subject: "alice".into(),
                handle: String::new(),
                display_name: None,
                roles: vec![Role::Owner],
            },
            expires_at: 1_000,
            csrf_hash: String::new(),
            created_at: 0,
            login_kind: LoginKind::Unrecorded,
        };
        assert!(s.is_valid(999));
        assert!(!s.is_valid(1_000));
        assert!(!s.is_valid(1_001));
    }

    /// git-bug 51d6bcb: a session carries its CSRF token only as a hash,
    /// checks the presented token against it, matches nothing without one,
    /// and never prints its id.
    #[test]
    fn a_session_checks_csrf_by_hash_and_never_prints_its_secrets() {
        let mut s = Session {
            id: "the-session-id".into(),
            principal: Principal {
                subject: "alice".into(),
                handle: String::new(),
                display_name: None,
                roles: vec![],
            },
            expires_at: 1_000,
            csrf_hash: csrf_hash("the-csrf-token"),
            created_at: 0,
            login_kind: LoginKind::Unrecorded,
        };
        assert_eq!(s.csrf_hash.len(), 64);
        assert!(s.csrf_matches(Some("the-csrf-token")));
        assert!(!s.csrf_matches(Some("the-csrf-tokeN")));
        assert!(!s.csrf_matches(Some(&csrf_hash("the-csrf-token"))));
        assert!(!s.csrf_matches(None));
        let shown = format!("{s:?}");
        assert!(!shown.contains("the-session-id"), "{shown}");
        assert!(!shown.contains(&s.csrf_hash), "{shown}");
        s.csrf_hash.clear();
        assert!(!s.csrf_matches(Some("")));
        assert!(!s.csrf_matches(Some(&csrf_hash(""))));
        assert_eq!(session_id_hash("x"), api_token_hash("x"));
    }

    #[test]
    fn only_a_stamped_browser_login_is_ever_fresh() {
        let s = |created_at: i64, kind: LoginKind| Session {
            id: "sid".into(),
            principal: Principal {
                subject: "alice".into(),
                handle: String::new(),
                display_name: None,
                roles: vec![],
            },
            expires_at: i64::MAX,
            csrf_hash: String::new(),
            created_at,
            login_kind: kind,
        };
        assert_eq!(
            s(1_000, LoginKind::Browser).fresh_login_until(),
            Some(1_000 + FRESH_LOGIN_MS)
        );
        assert_eq!(s(1_000, LoginKind::Api).fresh_login_until(), None);
        assert_eq!(
            s(1_000, LoginKind::Unrecorded).fresh_login_until(),
            None,
            "pre-upgrade"
        );
        assert_eq!(s(0, LoginKind::Browser).fresh_login_until(), None);
    }

    #[test]
    fn a_pre_upgrade_session_reads_as_never_fresh() {
        let old: Session = serde_json::from_value(serde_json::json!({
            "id": "sid",
            "principal": {"subject": "alice", "display_name": null, "roles": []},
            "expires_at": 5
        }))
        .unwrap();
        assert_eq!(old.created_at, 0);
        assert_eq!(old.login_kind, LoginKind::Unrecorded);
        assert_eq!(old.fresh_login_until(), None);
    }

    fn ident(provider: &str, external_id: &str, handle: &str) -> ProviderIdentity {
        ProviderIdentity {
            provider: provider.into(),
            external_id: external_id.into(),
            handle: handle.into(),
            email: None,
            email_verified: false,
            display_name: None,
        }
    }

    #[test]
    fn a_minted_id_is_namespaced_and_cannot_be_squatted() {
        // Qualified: the provider prefix is what keeps Forgejo-alice and
        // GitHub-alice apart.
        assert_eq!(
            base_handle(&ident("github", "1", "alice"), None),
            "github:alice"
        );
        assert_eq!(
            base_handle(&ident("forgejo", "1", "alice"), None),
            "forgejo:alice"
        );
        // A handle that could leave its namespace or forge a suffix falls back
        // to the provider's opaque id.
        assert_eq!(
            base_handle(&ident("okta", "00u8", "ada~2"), None),
            "okta:00u8"
        );
        assert_eq!(
            base_handle(&ident("okta", "00u8", "x:y"), None),
            "okta:00u8"
        );
        assert_eq!(base_handle(&ident("okta", "a~b", ""), None), "okta:a%7Eb");
        // Unqualified (the legacy provider): the bare pre-upgrade subject, so
        // existing bindings keep resolving...
        assert_eq!(
            base_handle(&ident("default", "1", "alice"), Some("alice")),
            "alice"
        );
        // ...unless it would sit in a qualified namespace.
        assert_eq!(
            base_handle(&ident("default", "1", "alice"), Some("github:alice")),
            "default:alice"
        );
        // ...or would look like a Principal id (ADR-0080).
        let id_shaped = "p_0123456789abcdef0123456789abcdef";
        assert!(is_principal_id(id_shaped));
        assert_eq!(
            base_handle(&ident("default", "7", "alice"), Some(id_shaped)),
            "default:alice"
        );
        assert_eq!(handle_candidate("github:alice", 1), "github:alice");
        assert_eq!(handle_candidate("github:alice", 2), "github:alice~2");
    }

    #[test]
    fn a_principal_id_has_one_shape() {
        let id = principal_id_from_bytes([0xab; 16]);
        assert_eq!(id, format!("p_{}", "ab".repeat(16)));
        assert!(is_principal_id(&id));
        for not in [
            "github:alice",
            "p_",
            "p_ABABABABABABABABABABABABABABABAB",
            "p_abababababababababababababababa",
            "q_abababababababababababababababab",
        ] {
            assert!(!is_principal_id(not), "{not}");
        }
    }

    #[test]
    fn a_token_hash_is_stable_and_never_the_plaintext() {
        let secret = "scarab_pat_0123456789abcdef";
        let hash = api_token_hash(secret);
        assert_eq!(hash, api_token_hash(secret), "hashing is deterministic");
        assert_eq!(hash.len(), 64, "sha-256 as hex");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(
            !hash.contains("scarab_pat"),
            "the plaintext must not survive"
        );
        assert_ne!(hash, api_token_hash("scarab_pat_0123456789abcdee"));
    }

    fn token(scope: Scope, role: Role) -> PrincipalToken {
        PrincipalToken {
            id: "t1".into(),
            name: "ci".into(),
            owner_subject: "amy".into(),
            scope,
            role,
            expires_at: 2_000,
            created_by: "amy".into(),
            created_at: 1_000,
            last_used_at: None,
            use_count: 0,
            revoked_at: None,
            kind: PrincipalTokenKind::Issued,
            operations: None,
            audience: None,
            oauth_client: None,
        }
    }

    #[test]
    fn a_token_scope_inherits_down_but_never_up_or_sideways() {
        let org = token(Scope::Org("acme".into()), Role::Member);
        assert!(org.covers(&Scope::Org("acme".into())));
        assert!(org.covers(&Scope::Project {
            org: "acme".into(),
            name: "web".into()
        }));
        assert!(!org.covers(&Scope::Org("other".into())));

        let project = token(
            Scope::Project {
                org: "acme".into(),
                name: "web".into(),
            },
            Role::Member,
        );
        assert!(project.covers(&Scope::Project {
            org: "acme".into(),
            name: "web".into()
        }));
        // The ADR-0049 cross-tenant leak, re-asserted on this credential.
        assert!(!project.covers(&Scope::Project {
            org: "acme".into(),
            name: "api".into()
        }));
        // ...and no climbing to the enclosing org, which would hand a
        // repo-scoped token the org's secrets and forge connections.
        assert!(!project.covers(&Scope::Org("acme".into())));
    }

    #[test]
    fn a_token_is_capped_by_its_owners_live_role_in_both_directions() {
        let t = token(Scope::Org("acme".into()), Role::Member);
        // The ceiling binds: an Owner's token still only writes.
        assert_eq!(t.effective_role(Some(Role::Owner)), Some(Role::Member));
        // ...and so does the live role: demote the owner and the token demotes.
        assert_eq!(t.effective_role(Some(Role::Viewer)), Some(Role::Viewer));
        // Offboard the owner entirely and the token holds nothing at all.
        assert_eq!(t.effective_role(None), None);
    }

    /// J1: a restricted token's stored hash is the `r1:` hash, never the
    /// plain one; an unrestricted token's is the plain hash.
    #[test]
    fn a_restricted_token_is_stored_under_its_own_hash() {
        let secret = "scarab_pat_0123456789abcdef";
        let plain = token(Scope::Org("acme".into()), Role::Member);
        assert!(!plain.is_restricted());
        assert_eq!(plain.stored_hash(secret), api_token_hash(secret));
        for restricted in [
            PrincipalToken {
                operations: Some(vec!["run.read".into()]),
                ..plain.clone()
            },
            PrincipalToken {
                kind: PrincipalTokenKind::Oauth,
                ..plain.clone()
            },
            PrincipalToken {
                audience: Some("https://ci.example.com/mcp".into()),
                ..plain.clone()
            },
        ] {
            assert!(restricted.is_restricted());
            let hash = restricted.stored_hash(secret);
            assert!(hash.starts_with(RESTRICTED_API_TOKEN_HASH_PREFIX), "{hash}");
            assert_ne!(hash, api_token_hash(secret));
            assert_eq!(hash, restricted_api_token_hash(secret));
        }
    }

    #[test]
    fn expiry_and_revocation_each_kill_a_token_on_their_own() {
        let t = token(Scope::Org("acme".into()), Role::Member);
        assert!(t.is_live(1_999));
        assert!(!t.is_live(2_000), "expiry is exclusive at the instant");
        assert!(!t.is_live(2_001));

        let revoked = PrincipalToken {
            revoked_at: Some(1_500),
            ..t
        };
        assert!(
            !revoked.is_live(1_400),
            "revocation kills it even before the stamp — the row is dead, not scheduled"
        );
    }
}
