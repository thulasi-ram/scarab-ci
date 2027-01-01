//! Org names and scopes: which org names are reserved or malformed, the RBAC
//! scope of an org or a repo, a typed subject resolved to a Principal, a
//! typed Project name resolved to the Project, and a secret-store error as
//! an API error.
//!
//! Org names Scarab keeps for itself ([`is_reserved_org`]): every
//! `_`-prefixed name. Its own credential scopes live there —
//! [`FORGE_CREDENTIALS_ORG`] and
//! [`crate::plugin::store::PLUGIN_CONNECTION_CREDENTIALS_ORG`] — so no
//! Project is homed in one (it would inherit those secrets; the registry's
//! `bind_repo` refuses it on every path), no plugin is installed into one,
//! and `/v1/secrets` reaches only `_forge` among them (git-bug 97223c7).

use scarab_engine::DbError;

use scarab_forge::is_reserved_org;

use crate::base::error::ApiError;

/// The API base every GitHub App installation connection talks to.
pub(crate) const GITHUB_API_BASE: &str = "https://api.github.com";

/// An admin-typed subject → the Principal id it names (ADR-0069 §3,
/// ADR-0080 §2): a handle or an id, a handle matched exactly or, when exactly
/// one does, ignoring case; a merged Principal follows to its target; a
/// string no Principal holds is refused. Granting to one would hand the role
/// to whoever next produced that string at sign-in — the recycled-login
/// takeover, re-opened for every pre-assigned surface.
pub(crate) async fn resolve_typed_subject(
    identities: Option<&dyn scarab_identity::IdentityStore>,
    subject: &str,
) -> Result<String, ApiError> {
    let person = typed_person(identities, subject).await?;
    person.refuse_removed()?;
    Ok(person.id)
}

/// Who a typed subject names.
pub(crate) struct TypedPerson {
    pub id: String,
    pub handle: String,
    /// An install-wide Owner removed their access.
    pub removed: bool,
}

impl TypedPerson {
    /// 409 for a person whose access was removed: nothing new names them.
    pub(crate) fn refuse_removed(&self) -> Result<(), ApiError> {
        if self.removed {
            return Err(ApiError::Conflict(format!(
                "access to this Scarab was removed for `{}`; an owner can restore it under \
                 Organization settings › Members › Removed people",
                self.handle
            )));
        }
        Ok(())
    }
}

/// [`resolve_typed_subject`] for a write that may name a removed person: one
/// that takes something from them, or keeps an entry that is there.
pub(crate) async fn typed_person(
    identities: Option<&dyn scarab_identity::IdentityStore>,
    subject: &str,
) -> Result<TypedPerson, ApiError> {
    let Some(store) = identities else {
        return Ok(TypedPerson {
            id: subject.to_string(),
            handle: subject.to_string(),
            removed: false,
        });
    };
    let found = scarab_identity::resolve_principal_record(store, subject)
        .await?
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "`{subject}` is not a Scarab user. They must sign in once, or be imported \
                 from the forge (POST /v1/repos/{{org}}/{{repo}}/bindings/import), before \
                 a role or an approval can name them (ADR-0069)"
            ))
        })?;
    Ok(TypedPerson {
        id: found.id,
        handle: found.handle,
        removed: found.removed_at.is_some(),
    })
}

/// Build a [`SecretScope`] from the flat org/repo/environment selector
/// (ADR-0014, 0024): an environment with a repo is that repo's value for
/// the Environment, an environment alone is the org's value for it.
/// The RBAC scope of an (org, optional repo) coordinate (ADR-0049): a repo
/// pins the Project; bare org is Org scope. Environment adds no RBAC scope —
/// deploy authorization is the protection rules (ADR-0037).
pub(crate) fn rbac_scope(org: &str, repo: Option<&str>) -> scarab_identity::Scope {
    match repo {
        Some(name) => scarab_identity::Scope::Project {
            org: org.to_string(),
            name: name.to_string(),
        },
        None => scarab_identity::Scope::Org(org.to_string()),
    }
}

/// The Project of `org` that `typed` names, spelled as the forge registry
/// stores it: matched by [`scarab_forge::project_name_key`], so `web-api`
/// finds `Web-API`. `Ok(None)` when the org has no such Project. A server
/// with no registry wired (some tests) has no Project list to check
/// against, and answers `typed` as given.
pub(crate) async fn stored_project_name(
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    org: &str,
    typed: &str,
) -> Result<Option<String>, ApiError> {
    let Some(connections) = connections else {
        return Ok(Some(typed.to_string()));
    };
    connections
        .project_named(org, typed)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))
}

pub(crate) fn secret_err(e: scarab_secrets::SecretError) -> ApiError {
    use scarab_secrets::SecretError;
    match e {
        SecretError::NotFound => ApiError::NotFound,
        SecretError::Denied => ApiError::Forbidden,
        SecretError::Backend(m) => ApiError::Db(DbError::Other(m)),
    }
}

/// The reserved secret-scope org under which forge-connection credentials live
/// (ADR-0046). A `ForgeConnection` row carries only `credential_ref` — the key
/// within this scope; the material (GitHub App PEM / Forgejo token) is fetched
/// here at use-time and never persisted on the connection.
pub const FORGE_CREDENTIALS_ORG: &str = "_forge";

/// The key, in [`FORGE_CREDENTIALS_ORG`], of the server's GitHub App
/// credential. Every GitHub installation connection points at it: the App
/// key is shared across installations, whichever org each serves.
pub const GITHUB_APP_CREDENTIAL_REF: &str = "github-app";

/// `400` when `org` is reserved ([`is_reserved_org`]); `use_` names what it
/// was refused for.
pub(crate) fn refuse_reserved_org(org: &str, use_: &str) -> Result<(), ApiError> {
    if is_reserved_org(org) {
        return Err(ApiError::BadRequest(format!(
            "`{org}` is a reserved org name (`_`-prefixed names are Scarab's own): \
             it cannot {use_}"
        )));
    }
    Ok(())
}

/// The orgs `/v1/secrets` may address: every real one and, of the reserved
/// ones, only [`FORGE_CREDENTIALS_ORG`] — the forge App key is documented to
/// be written there through this endpoint. Plugin connection credentials
/// have their own API.
pub(crate) fn refuse_reserved_secret_org(org: &str) -> Result<(), ApiError> {
    if org == FORGE_CREDENTIALS_ORG {
        return Ok(());
    }
    refuse_reserved_org(org, "hold secrets written through /v1/secrets")
}

/// First path segments of the web UI that an Org name would shadow:
/// `/<org>/<repo>` is a Project's page, so an Org named like one of these
/// could not reach its Projects (git-bug 19b0a45).
pub const RESERVED_ORG_NAMES: &[&str] = &["settings", "orgs", "account", "security"];

/// Why `org` cannot name an Org a connection serves, or `None` when it can
/// (git-bug 19b0a45). One rule for the API and the `connections:` config.
///
/// Non-empty, at most 100 characters, no `/`, no whitespace and no control
/// characters (it is a path segment of `/orgs/{org}/...` and must be able to
/// match a forge owner), not `.` or `..` (a URL cannot address them), not
/// `_`-prefixed (Scarab's own), and not one of [`RESERVED_ORG_NAMES`].
pub fn org_name_problem(org: &str) -> Option<String> {
    if org.is_empty() {
        return Some("org is required: the org this connection serves".into());
    }
    if org.chars().count() > 100 {
        return Some("an org name is at most 100 characters".into());
    }
    if org.contains('/') || org.chars().any(char::is_whitespace) {
        return Some(format!(
            "`{org}` is not an org name: it may not contain `/` or spaces"
        ));
    }
    if org.chars().any(char::is_control) {
        return Some("an org name may not contain control characters".into());
    }
    if org == "." || org == ".." {
        return Some(format!(
            "`{org}` is not an org name: a URL cannot address it"
        ));
    }
    if is_reserved_org(org) {
        return Some(format!(
            "`{org}` is a reserved org name (`_`-prefixed names are Scarab's own)"
        ));
    }
    if RESERVED_ORG_NAMES.contains(&org) {
        return Some(format!(
            "`{org}` is reserved: it is the first part of a Scarab web address, so its \
             projects' pages could not be reached"
        ));
    }
    None
}

/// Put `org` in the Org list before anything keyed by it is written
/// (git-bug 19b0a45): every org-keyed write calls this first, so an Org
/// exists as soon as anything in it does, and an installation of a
/// same-named account does not join it by name. No registry wired = no Org
/// list to keep.
pub(crate) async fn note_org(
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    org: &str,
) -> Result<(), ApiError> {
    if let Some(connections) = connections {
        connections
            .record_org(org)
            .await
            .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    }
    Ok(())
}

/// The org a typed `org` names among the `known` orgs: itself when it is
/// known as spelled; else the one known org it equals ignoring ASCII case,
/// when exactly one does; else `org` as typed. Org names are case-sensitive
/// keys, so `Acme` and `acme` can both exist, and a URL that spells one of
/// them must never read the other's records.
pub(crate) fn canonical_org(known: &[String], org: &str) -> String {
    if known.iter().any(|o| o == org) {
        return org.to_string();
    }
    let mut folded = known.iter().filter(|o| o.eq_ignore_ascii_case(org));
    match (folded.next(), folded.next()) {
        (Some(one), None) => one.clone(),
        _ => org.to_string(),
    }
}

/// The Org a request's path names, as [`canonical_org_of`] answered it to the
/// step-up guard: a request extension, so the handler acts on the Org the
/// guard recorded and the list is read once.
#[derive(Debug, Clone)]
pub(crate) struct KnownOrg(pub(crate) String);

/// [`canonical_org`] over the server's Org list. No registry wired = no
/// list: `org` as typed.
pub(crate) async fn canonical_org_of(
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    org: &str,
) -> Result<String, ApiError> {
    let Some(connections) = connections else {
        return Ok(org.to_string());
    };
    Ok(canonical_org(&org_list(connections).await?, org))
}

/// Whether `org`, as [`canonical_org_of`] answered it, is in the server's Org
/// list: 404 when it is not. For a read whose empty answer would be taken for
/// an org that has nothing. No registry wired = no list to look in.
pub(crate) async fn require_known_org(
    connections: Option<&dyn scarab_forge::ForgeConnectionStore>,
    org: &str,
) -> Result<(), ApiError> {
    let Some(connections) = connections else {
        return Ok(());
    };
    if org_list(connections).await?.iter().any(|o| o == org) {
        return Ok(());
    }
    Err(ApiError::NotFoundWith(format!(
        "this server has no org `{}`",
        org.escape_debug()
    )))
}

async fn org_list(
    connections: &dyn scarab_forge::ForgeConnectionStore,
) -> Result<Vec<String>, ApiError> {
    connections
        .list_orgs()
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))
}

/// [`org_name_problem`] as a 400.
pub(crate) fn validate_org_name(org: &str) -> Result<(), ApiError> {
    match org_name_problem(org) {
        Some(problem) => Err(ApiError::BadRequest(problem)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod canonical_org_tests {
    use super::canonical_org;

    fn known(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn an_org_known_as_spelled_is_itself_even_beside_a_case_twin() {
        assert_eq!(canonical_org(&known(&["Acme", "acme"]), "acme"), "acme");
        assert_eq!(canonical_org(&known(&["Acme", "acme"]), "Acme"), "Acme");
    }

    #[test]
    fn one_case_insensitive_match_is_the_orgs_own_spelling() {
        assert_eq!(canonical_org(&known(&["Acme", "globex"]), "ACME"), "Acme");
    }

    #[test]
    fn two_case_insensitive_matches_or_none_leave_the_org_as_typed() {
        assert_eq!(canonical_org(&known(&["Acme", "acme"]), "ACME"), "ACME");
        assert_eq!(canonical_org(&known(&["globex"]), "initech"), "initech");
    }
}
