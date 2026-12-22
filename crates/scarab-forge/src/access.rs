//! Who has access on a forge: a principal's permissions on a repo, the teams
//! of an org account, and the credentials a forge mints.

use serde::{Deserialize, Serialize};

/// The effective permissions of a principal on a repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
    pub admin: bool,
}

/// One account with access to a repo, as the forge reports it (ADR-0069 §5).
///
/// `external_id` is the forge's **immutable** user id — the numeric id its
/// `/user` endpoint also returns at sign-in — so an import can pin the role to
/// the person, not to a login that may be released and re-claimed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collaborator {
    pub external_id: String,
    pub login: String,
    /// Effective access, team- and org-derived access included.
    pub permissions: Permissions,
}

/// A short-lived, repo-scoped **checkout credential** (ADR-0045 S4, ADR-0046):
/// whatever the vendor can mint — GitHub: an installation token scoped
/// `contents:read` to one repo; Forgejo: a repo-scoped access token. Presented
/// as HTTPS basic auth on clone/fetch. The port asks for the *capability*;
/// how it is minted is adapter-internal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutCredential {
    /// The username half of the basic-auth pair (vendor convention, e.g.
    /// `x-access-token` on GitHub).
    pub username: String,
    /// The opaque secret half. Never persisted; delivered to the clone step
    /// via tmpfs/askpass (ADR-0045), redacted from logs.
    pub token: String,
    /// Unix-ms expiry — short TTL by contract.
    pub expires_at: i64,
    /// Whether the credential is read-only. A fork-PR checkout MUST be
    /// read-only (ADR-0045); an adapter must honor `read_only: true`.
    pub read_only: bool,
    /// The forge minted this token for this request, scoped to one
    /// repository, and it ends on its own (a GitHub App installation token).
    /// `false`: the connection's one long-lived token (a Forgejo token, a
    /// GitHub token connection). A launch decides from this, the credential
    /// it holds, which Steps may receive it (ADR-0076 §9); absent reads as
    /// long-lived.
    #[serde(default)]
    pub minted: bool,
}

/// A derived **registry credential** for the forge's own container registry
/// (ADR-0018 amendment): the zero-config "push to my forge" case — GHCR via
/// the GitHub installation token, the Forgejo package registry via its token.
/// Used only when no scoped `REGISTRY_AUTH` secret resolves; delivered to the
/// build Pod as a mounted dockerconfigjson, never env.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryCredential {
    /// The registry host this credential authenticates to (e.g. `ghcr.io`).
    pub registry: String,
    pub username: String,
    pub token: String,
}

/// A team as its forge names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeTeam {
    /// The forge's immutable id of the team.
    pub id: u64,
    /// `org/team`, as the forge names both now. Shown only: either can be
    /// renamed.
    pub path: String,
}

/// One account in a team.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamMember {
    /// The forge's immutable user id, as
    /// [`Collaborator::external_id`](crate::Collaborator::external_id).
    pub external_id: String,
    pub login: String,
}
