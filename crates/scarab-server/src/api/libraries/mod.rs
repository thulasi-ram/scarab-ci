//! Org-installed libraries (ADR-0076 §4, §6, §9): the API.
//!
//! **Install is two calls.** `POST …/libraries/fetch` reads the source,
//! checks it compiles as a closed library, stores it as a LibraryVersion and
//! returns it with the diff from the version installed under the same name.
//! `POST …/library-installations` installs a stored version by hash under a
//! name, naming the hash it replaces, so what is installed is what the admin
//! read.
//! The install needs a step-up (it loosens); the fetch installs nothing.
//!
//! **Private sources.** A fetch through a ForgeConnection is allowed only
//! when the source repository's owner is the org, or the repository is bound
//! to the org: a connection's credential may reach repositories of other
//! orgs, and connections are not yet per org.
//!
//! **Every library is installed the same way.** Scarab's own libraries (the
//! clone library among them) are fetched from their source and reviewed like
//! any other: a new org has none installed, and none is trusted with forge
//! credentials until an org admin trusts its source.

/// What a library asks an org for, and the check of what an install gives.
pub mod permissions;

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_engine::DbError;
use scarab_identity::{Action, ChangeRecord};
use scarab_policy::library::{
    content_hash, fetched_as, library_name_error, needs_repository_id, repository_given_to,
    trust_match_key, LibraryIdentityChoice, LibraryInstallation, LibraryStore, LibraryStoreError,
    LibraryVersion, LibraryYank, NewInstallation, Replaces, RepositoryRead, TrustGrant,
    TrustedSource,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::libraries::permissions::{
    check_identity_name, check_install, describe, is_requested, ComparedWith, InstallNames,
    LibraryPermissionsDto,
};
use crate::auth::{authorize_scoped, authorize_scoped_caller, Caller};
use crate::base::error::{ApiError, StrictJson};
use crate::base::library_fetch::LibrarySource;
use crate::base::orgs::rbac_scope;
use crate::govern::libraries::{yank_impact, YankImpactDto};
use crate::govern::state::GovernState;
use crate::step_up::{change_event, ops, GuardCtx};

/// The longest yank reason kept.
const MAX_REASON_BYTES: usize = 2_000;

#[derive(Debug, Serialize, ToSchema)]
pub struct LibraryYankDto {
    pub content_hash: String,
    /// The library name the yanked version was fetched for.
    pub name: String,
    /// The git source the version was fetched from, pinned to its commit.
    pub source: String,
    pub reason: String,
    pub yanked_by: String,
    pub yanked_at: i64,
    /// The Runs a yank with `cancel_runs` cancelled. Omitted otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cancelled_runs: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LibraryInstallationDto {
    /// 10 lowercase hex, minted at the first install and kept by upgrades.
    /// What the settings page's URL carries.
    pub id: String,
    /// The library name, as `invoke: lib:<name>` writes it.
    pub name: String,
    pub content_hash: String,
    /// The file the installed version was read from, pinned to
    /// `resolved_commit`.
    pub source: String,
    /// The branch, tag or commit the admin fetched the installed version
    /// at, as typed. `null` when the fetch named the commit in the source
    /// (`…@<commit>`), and for an install from before Scarab kept it.
    pub requested_ref: Option<String>,
    /// The full commit the fetch read the file at. An install of the same
    /// content fetched at another commit moves the installation to that
    /// commit.
    pub resolved_commit: String,
    /// The forge's id of the repository the installed version was fetched
    /// from. `null` until a fetch records one.
    pub repository_id: Option<u64>,
    pub installed_by: String,
    pub installed_at: i64,
    /// The installed version is yanked in this org.
    pub yanked: Option<LibraryYankDto>,
    /// What the installed version asks the org for, and what its source
    /// holds. Only in the answer for one installation: the list of an org's
    /// libraries leaves it out. Also left out when this server cannot read
    /// the installed file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<LibraryPermissionsDto>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct OrgLibrariesDto {
    pub installations: Vec<LibraryInstallationDto>,
    pub yanks: Vec<LibraryYankDto>,
    /// The library sources this org trusts, one entry per source and grant.
    /// No library is trusted without one.
    pub trusted_sources: Vec<TrustedSourceDto>,
}

/// What an org's trust in a library source grants. Each is trusted on its
/// own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TrustGrantDto {
    /// A Step from the source may receive a long-lived forge credential,
    /// and, with `registry_credential` too, the forge-derived registry
    /// credential.
    #[default]
    ForgeCredentials,
    /// A Step from the source may run in a `security.sandbox`.
    BuildSandbox,
    /// A Step from the source with `registry_auth` may receive the Run's
    /// registry credential.
    RegistryCredential,
}

impl From<TrustGrantDto> for TrustGrant {
    fn from(g: TrustGrantDto) -> Self {
        match g {
            TrustGrantDto::ForgeCredentials => TrustGrant::ForgeCredentials,
            TrustGrantDto::BuildSandbox => TrustGrant::BuildSandbox,
            TrustGrantDto::RegistryCredential => TrustGrant::RegistryCredential,
        }
    }
}

impl From<TrustGrant> for TrustGrantDto {
    fn from(g: TrustGrant) -> Self {
        match g {
            TrustGrant::ForgeCredentials => TrustGrantDto::ForgeCredentials,
            TrustGrant::BuildSandbox => TrustGrantDto::BuildSandbox,
            TrustGrant::RegistryCredential => TrustGrantDto::RegistryCredential,
        }
    }
}

/// A library source the org trusts with one grant. Trust holds across upgrades from the same
/// source; an install that would carry a grant to a new version names it in
/// `carry_grants`.
#[derive(Debug, Serialize, ToSchema)]
pub struct TrustedSourceDto {
    /// `<host>/<owner>/<repo>//<path>`, without a commit.
    pub source: String,
    /// What the trust grants.
    pub grant: TrustGrantDto,
    /// The forge's id of the repository the grant was given to: only versions
    /// fetched from it have the grant. `null` until a fetch records one, and
    /// then only versions with none have it.
    pub repository_id: Option<u64>,
    pub trusted_by: String,
    pub trusted_at: i64,
}

impl crate::base::people::ShowsPeople for LibraryYankDto {
    fn refs(&self) -> Vec<&str> {
        vec![&self.yanked_by]
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_one(&mut self.yanked_by);
    }
}

impl crate::base::people::ShowsPeople for LibraryInstallationDto {
    fn refs(&self) -> Vec<&str> {
        let mut refs = vec![self.installed_by.as_str()];
        refs.extend(self.yanked.refs());
        refs
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_one(&mut self.installed_by);
        self.yanked.show(people);
    }
}

impl crate::base::people::ShowsPeople for TrustedSourceDto {
    fn refs(&self) -> Vec<&str> {
        vec![&self.trusted_by]
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_one(&mut self.trusted_by);
    }
}

impl crate::base::people::ShowsPeople for OrgLibrariesDto {
    fn refs(&self) -> Vec<&str> {
        let mut refs = self.installations.refs();
        refs.extend(self.yanks.refs());
        refs.extend(self.trusted_sources.refs());
        refs
    }
    fn show(&mut self, people: &crate::base::people::People) {
        self.installations.show(people);
        self.yanks.show(people);
        self.trusted_sources.show(people);
    }
}

/// `DELETE …/library-trust?source=…&grant=…`. Another parameter is 400,
/// naming it (flow audit 0.14.0 L41): a misspelt `grant` would read as no
/// grant, which removes every grant of the source.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct UntrustSourceQuery {
    /// The trusted source, `<host>/<owner>/<repo>//<path>`.
    #[serde(default)]
    pub source: Option<String>,
    /// The grant to remove; every grant of the source when omitted (a
    /// client from before grants existed means the source's whole trust).
    /// Named, the source's other grants stay.
    #[serde(default)]
    pub grant: Option<TrustGrantDto>,
}

/// A key it does not read is a 400: a misspelt `grant` must not fall back
/// to `forge_credentials`, a trust other than the one asked for.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TrustSourceRequest {
    /// `<host>/<owner>/<repo>//<path>`; an `@<commit>` is dropped, since
    /// trust is for every version from the source.
    pub source: String,
    /// What the trust grants; `forge_credentials` when omitted.
    #[serde(default)]
    pub grant: TrustGrantDto,
    /// The forge's id of the repository, one that a version fetched from the
    /// source has. Omitted: the installed version's, or the last fetched
    /// one's when none is installed. Refused with 409 when versions from more
    /// than one repository are installed.
    #[serde(default)]
    pub repository_id: Option<u64>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct FetchLibraryRequest {
    /// `<host>/<owner>/<repo>//<path>@<commit>`, or `<host>/<owner>/<repo>//<path>`
    /// with `ref`.
    pub source: String,
    /// A branch, tag or commit, for a `source` with no `@<commit>`. Scarab
    /// reads the file at the commit it points to now; the stored version and
    /// the answer's `source` name that commit.
    #[serde(default, rename = "ref")]
    pub git_ref: Option<String>,
    /// A ForgeConnection id, for a private repository. Omitted: fetched
    /// anonymously over https.
    #[serde(default)]
    pub connection: Option<String>,
    /// The library name, as `invoke: lib:<name>` will write it: parts of
    /// letters, digits, `.`, `_` and `-`, joined by `::` or `/`, each part
    /// starting with a letter, digit or `_`. Defaults to
    /// `<owner>::<repo>::<file name without its extension>`.
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct InstalledVersionDto {
    pub content_hash: String,
    /// Pinned to `resolved_commit`.
    pub source: String,
    /// The branch, tag or commit the installed version was fetched at;
    /// `null` when its fetch named the commit in the source.
    pub requested_ref: Option<String>,
    /// The full commit the installed version was read at.
    pub resolved_commit: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FetchedLibraryDto {
    pub name: String,
    pub content_hash: String,
    /// The file, pinned to `resolved_commit`. When this content was stored
    /// already from another file, that file.
    pub source: String,
    /// The `ref` of the request, trimmed; `null` when the source named the
    /// commit. When this content was stored already from another file, the
    /// stored version's, as `source` is.
    pub requested_ref: Option<String>,
    /// The full commit the file was read at: what `ref` points to now, or
    /// the commit in the source. What an install of this version records.
    pub resolved_commit: String,
    pub content: String,
    /// What is installed under this name now, if anything: pass its hash as
    /// `replaces` to upgrade.
    pub current: Option<InstalledVersionDto>,
    /// The change from `current`, one line per entry, each starting with
    /// `+`, `-` or a space. Empty when nothing is installed.
    pub diff: String,
    /// `current` has this content: the file is the same at this commit.
    /// Installing it, with `replaces` naming the same hash, moves the
    /// installation to this fetch's `requested_ref`, `resolved_commit` and
    /// `source`; when those are the installation's already, the install is
    /// refused with 409. `false` when nothing is installed under the name.
    pub content_unchanged: bool,
    /// The grants (`forge_credentials`, `registry_credential`,
    /// `build_sandbox`) the org trusts this version's source with. Trust is
    /// kept per source and repository, not per commit, so installing this
    /// version gives it these grants: the install must name them, exactly, in
    /// `carry_grants`. Empty when the source holds none.
    pub carried_grants: Vec<TrustGrantDto>,
    /// What this version asks the org for, compared with `current`: the
    /// install names in `accept` every entry with a `change`.
    pub permissions: LibraryPermissionsDto,
    /// The forge's id of the repository the stored version is from: what an
    /// install gives is given to that repository. It differs from
    /// `repository.id` when this content was stored already from another
    /// repository, whose version it stays. `null` when the forge gave no id.
    pub repository_id: Option<u64>,
    /// The repository the source names now, as its forge describes it.
    /// `null` when the forge gave no id; `repository_unread` says why.
    pub repository: Option<LibraryRepositoryDto>,
    pub repository_unread: Option<String>,
    /// This fetch recorded the repository's id on versions, grants or cloud
    /// identity choices the org kept for the source from before ids were
    /// kept.
    pub repository_recorded: bool,
    /// What the org installed, or gave the source, is another repository's
    /// that had this name. This version has none of what that one was given,
    /// and an upgrade accepts every entry of `permissions`.
    pub repository_changed: bool,
}

/// A repository, as its forge describes it.
#[derive(Debug, Serialize, ToSchema)]
pub struct LibraryRepositoryDto {
    /// The forge's id of it, which a rename or a transfer does not change.
    pub id: u64,
    /// The account that owns it.
    pub owner: Option<String>,
    /// When it was created, as the forge writes it (RFC 3339).
    pub created_at: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallLibraryRequest {
    /// The library name to install under, as `invoke: lib:<name>` writes it.
    pub name: String,
    /// A version fetched into this org.
    pub content_hash: String,
    /// The hash installed now (an upgrade), or omitted for a first install.
    /// The same hash as `content_hash` moves the installation to the
    /// version's ref and commit: the file is the same there.
    #[serde(default)]
    pub replaces: Option<String>,
    /// The grants the version's source holds, which the version
    /// gets once installed: exactly the fetch's `carried_grants`, in any
    /// order. Required when the source holds any; a list that differs from
    /// what the source holds now is refused with the grants named. Empty or
    /// omitted when the source holds none.
    #[serde(default)]
    pub carry_grants: Vec<TrustGrantDto>,
    /// Grants the version's `permissions:` list asks for and the source does
    /// not hold, which this install gives it. A required one left out is
    /// refused; an optional one may be left out.
    #[serde(default)]
    pub allow: Vec<TrustGrantDto>,
    /// For every entry of the version's `permissions.cloud_identities`, by
    /// its name in the library: the name of the cloud identity it gets, or
    /// `null` for none. An entry left out is refused. A Run that needs an
    /// entry with none is refused, unless the entry is optional.
    #[serde(default)]
    pub cloud_identities: BTreeMap<String, Option<String>>,
    /// The choices the fetch showed: for each entry of its `permissions`
    /// with an `identity`, that name by the entry's name. An install is
    /// refused with 409 when the choice for an entry in `cloud_identities`
    /// is another one now, or one was made since. Omitted: none was shown.
    #[serde(default)]
    pub shown_cloud_identities: BTreeMap<String, String>,
    /// The `key` of every entry of the fetch's `permissions` that has a
    /// `change`: what the version asks for that is new or changed since the
    /// installed one, and on a first install everything on its list. Refused
    /// when one is missing. A first install of a library with no
    /// `permissions:` list needs none.
    #[serde(default)]
    pub accept: Vec<String>,
    /// The fetch answer's `requested_ref`, as reviewed: `null` or omitted
    /// when the fetch named the commit. Sent only with `resolved_commit`.
    #[serde(default)]
    pub requested_ref: Option<String>,
    /// The fetch answer's `resolved_commit`, as reviewed. When given, an
    /// install of a version fetched again since, under another ref or at
    /// another commit, is refused with 409 naming both, and the
    /// installation records exactly these. Omitted: it records the ref and
    /// commit of the version's most recent fetch.
    #[serde(default)]
    pub resolved_commit: Option<String>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct YankLibraryRequest {
    pub content_hash: String,
    /// Shown in every refusal.
    pub reason: String,
    /// Also cancel the Runs in progress that use the version, as
    /// `POST /v1/runs/{id}/cancel` does: their running Steps stop. Default
    /// `false`: a Step that is running finishes.
    #[serde(default)]
    pub cancel_runs: bool,
}

fn store(st: &GovernState) -> Result<&dyn LibraryStore, ApiError> {
    st.libraries.as_deref().ok_or(ApiError::NotFound)
}

async fn org_caller(
    st: &GovernState,
    headers: &HeaderMap,
    org: &str,
    action: Action,
) -> Result<String, ApiError> {
    let scope = rbac_scope(org, None);
    Ok(authorize_scoped(st, headers, action, Some(&scope))
        .await?
        .subject)
}

/// The caller, who holds Administer on `org`, for a handler that hands the
/// store the change's record.
async fn org_admin_caller(
    st: &GovernState,
    headers: &HeaderMap,
    org: &str,
) -> Result<Caller, ApiError> {
    let scope = rbac_scope(org, None);
    authorize_scoped_caller(st, headers, Action::Administer, Some(&scope)).await
}

fn check_hash(h: &str) -> Result<(), ApiError> {
    if h.len() == 64
        && h.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(ApiError::BadRequest(
            "a content hash is 64 lowercase hex characters".into(),
        ))
    }
}

/// A line diff of `old` to `new`: common lines start with a space, removed
/// ones with `-`, added ones with `+`. Exact for files up to a few thousand
/// changed lines; past that the changed middle is shown as removed, then
/// added.
fn line_diff(old: &str, new: &str) -> String {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (am, bm) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let mut out = String::new();
    let mut line = |sign: char, text: &str| {
        out.push(sign);
        out.push_str(text);
        out.push('\n');
    };
    for l in &a[..prefix] {
        line(' ', l);
    }
    if am.len().saturating_mul(bm.len()) <= 4_000_000 {
        // Longest common subsequence over the changed middle.
        let (n, m) = (am.len(), bm.len());
        let mut t = vec![0u32; (n + 1) * (m + 1)];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                t[i * (m + 1) + j] = if am[i] == bm[j] {
                    t[(i + 1) * (m + 1) + j + 1] + 1
                } else {
                    t[(i + 1) * (m + 1) + j].max(t[i * (m + 1) + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if am[i] == bm[j] {
                line(' ', am[i]);
                i += 1;
                j += 1;
            } else if t[(i + 1) * (m + 1) + j] >= t[i * (m + 1) + j + 1] {
                line('-', am[i]);
                i += 1;
            } else {
                line('+', bm[j]);
                j += 1;
            }
        }
        for l in &am[i..] {
            line('-', l);
        }
        for l in &bm[j..] {
            line('+', l);
        }
    } else {
        for l in am {
            line('-', l);
        }
        for l in bm {
            line('+', l);
        }
    }
    for l in &a[a.len() - suffix..] {
        line(' ', l);
    }
    out
}

fn check_name(name: &str) -> Result<(), ApiError> {
    match library_name_error(name) {
        None => Ok(()),
        Some(why) => Err(ApiError::BadRequest(format!(
            "`{}` is not a library name: {why}",
            name.escape_debug()
        ))),
    }
}

/// `name`, `source`: of the yanked version.
fn yank_dto(y: &LibraryYank, name: &str, source: &str) -> LibraryYankDto {
    LibraryYankDto {
        content_hash: y.content_hash.clone(),
        name: name.to_string(),
        source: source.to_string(),
        reason: y.reason.clone(),
        yanked_by: y.yanked_by.clone(),
        yanked_at: y.yanked_at,
        cancelled_runs: Vec::new(),
    }
}

fn installation_dto(
    i: &LibraryInstallation,
    repository_id: Option<u64>,
    yanks: &[LibraryYank],
) -> LibraryInstallationDto {
    LibraryInstallationDto {
        id: i.id.clone(),
        name: i.name.clone(),
        content_hash: i.content_hash.clone(),
        source: i.source.clone(),
        requested_ref: i.requested_ref.clone(),
        resolved_commit: i.resolved_commit.clone(),
        repository_id,
        installed_by: i.installed_by.clone(),
        installed_at: i.installed_at,
        yanked: yanks
            .iter()
            .find(|y| y.content_hash == i.content_hash)
            .map(|y| yank_dto(y, &i.name, &i.source)),
        permissions: None,
    }
}

/// A yank with the library and source of its version, read from the
/// version row. Every yank has one: `library_yanks` references
/// `library_versions`.
async fn described_yank(
    store: &dyn LibraryStore,
    y: &LibraryYank,
) -> Result<LibraryYankDto, ApiError> {
    let v = store
        .version(&y.org, &y.content_hash)
        .await?
        .ok_or_else(|| {
            ApiError::Db(DbError::Other(format!(
                "yank of {} in org {} has no stored version",
                y.content_hash, y.org
            )))
        })?;
    Ok(yank_dto(y, &v.name, &v.source))
}

/// The org's libraries: installations with their yanks, the yanks, and the
/// sources the org trusts with forge credentials. Read on the org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/libraries",
    params(("org" = String, Path, description = "org")),
    summary = "An org's installed libraries",
    responses(
        (status = 200, body = OrgLibrariesDto),
        (status = 403, description = "no read access to the org"),
        (status = 404, description = "libraries not configured")
    )
)]
pub(crate) async fn list_libraries(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<OrgLibrariesDto>, ApiError> {
    org_caller(&st, &headers, &org, Action::Read).await?;
    let store = store(&st)?;
    let installations = store.installations(&org).await?;
    let yanks = store.yanks(&org).await?;
    let trusted = store.trusted_sources(&org).await?;
    let hashes = installations
        .iter()
        .map(|i| i.content_hash.clone())
        .collect();
    let versions = store.held_by_versions(&org, &hashes).await?;
    let mut described = Vec::with_capacity(yanks.len());
    for y in &yanks {
        described.push(described_yank(store, y).await?);
    }
    let dto = OrgLibrariesDto {
        installations: installations
            .iter()
            .map(|i| {
                let repository_id = versions.get(&i.content_hash).and_then(|v| v.repository_id);
                installation_dto(i, repository_id, &yanks)
            })
            .collect(),
        yanks: described,
        trusted_sources: trusted.iter().map(trusted_dto).collect(),
    };
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// One installation of the org, by its id, with its yank. Read on the org.
/// An id of another org's installation is not found.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/library-installations/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "installation id")
    ),
    summary = "One installed library, by id",
    responses(
        (status = 200, body = LibraryInstallationDto),
        (status = 403, description = "no read access to the org"),
        (status = 404, description = "no installation with this id in the org, or libraries not configured")
    )
)]
pub(crate) async fn get_library_installation(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<LibraryInstallationDto>, ApiError> {
    org_caller(&st, &headers, &org, Action::Read).await?;
    let store = store(&st)?;
    let installation = store
        .installation_by_id(&org, &id)
        .await?
        .ok_or(ApiError::NotFound)?;
    let yanks = store.yanks(&org).await?;
    let version = store.version(&org, &installation.content_hash).await?;
    let repository_id = version.as_ref().and_then(|v| v.repository_id);
    let mut dto = installation_dto(&installation, repository_id, &yanks);
    if let Some(version) = version {
        let permissions = describe(
            store,
            &org,
            &installation.name,
            version,
            ComparedWith::Nothing,
        )
        .await;
        dto.permissions = match permissions {
            Ok(p) => Some(p),
            Err(ApiError::BadRequest(why)) => {
                tracing::warn!(org = %org, library = %installation.name, %why,
                    "an installed library cannot be read, so its permissions are not shown");
                None
            }
            Err(e) => return Err(e),
        };
    }
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

fn trusted_dto(t: &TrustedSource) -> TrustedSourceDto {
    TrustedSourceDto {
        source: t.source.clone(),
        grant: t.grant.into(),
        repository_id: t.repository_id,
        trusted_by: t.trusted_by.clone(),
        trusted_at: t.trusted_at,
    }
}

fn grant_names(grants: &BTreeSet<TrustGrant>) -> String {
    grants
        .iter()
        .map(|g| g.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Why `acked` (an install's `carry_grants`) is not `carried`, the grants
/// `source` holds; `None` when they are the same set.
fn carry_refusal(
    source: &str,
    carried: &BTreeSet<TrustGrant>,
    acked: &BTreeSet<TrustGrant>,
) -> Option<String> {
    if carried == acked {
        return None;
    }
    let key = scarab_policy::library::trust_key(source);
    let json_list = carried
        .iter()
        .map(|g| format!("\"{}\"", g.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    Some(if carried.is_empty() {
        format!(
            "`carry_grants` names {}, but the org trusts `{key}` with no grant; \
             leave `carry_grants` out",
            grant_names(acked)
        )
    } else if acked.is_empty() {
        format!(
            "the org trusts `{key}` with {}; trust is kept per source, so this version gets \
             them too. Confirm it with `\"carry_grants\": [{json_list}]`",
            grant_names(carried)
        )
    } else {
        format!(
            "`carry_grants` names {}, but the org trusts `{key}` with {}; fetch again to see \
             what it holds now and send `\"carry_grants\": [{json_list}]`",
            grant_names(acked),
            grant_names(carried)
        )
    })
}

/// `source` in its trust form ([`trust_key`](scarab_policy::library::trust_key)),
/// checked by parsing it as a source pinned to a commit, and written as the
/// parse reads it: `https://github.com/...` is `github.com/...`, the form
/// an installed library's source has, so the trust applies to it (flow
/// audit 0.14.0 L39).
pub(crate) fn trust_source_key(source: &str) -> Result<String, ApiError> {
    let key = scarab_policy::library::trust_key(source.trim());
    let parsed = LibrarySource::parse(&format!("{key}@{}", "0".repeat(40))).map_err(|e| {
        ApiError::BadRequest(format!(
            "`{key}` is not a library source: write `<host>/<owner>/<repo>//<path>` ({e})"
        ))
    })?;
    Ok(scarab_policy::library::trust_key(&parsed.to_string()).to_string())
}

/// Trust a library source with one grant. With `forge_credentials` (the
/// default; ADR-0076 §9), a Step from a library installed from it may
/// receive a Forgejo or GitHub PAT connection's token. With `build_sandbox`
/// (ADR-0018, amendment of 2026-11-12), such a Step may run in a
/// `security.sandbox`; with `registry_credential`, a `registry_auth` Step
/// may receive the Run's registry credential (the forge-derived one only
/// with `forge_credentials` too). One grant does not give another. Trust
/// holds across upgrades from the same source.
/// Needs a step-up: it loosens. Administer on the org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/library-trust",
    params(("org" = String, Path, description = "org")),
    request_body = TrustSourceRequest,
    summary = "Trust a library source with forge credentials, the build sandbox or the registry credential",
    responses(
        (status = 200, body = TrustedSourceDto),
        (status = 400, description = "not a library source"),
        (status = 403, description = "not an org admin, or no step-up"),
        (status = 404, description = "libraries not configured"),
        (status = 409, description = "no version was fetched from `repository_id`, or it is left out and versions from more than one repository are installed")
    )
)]
pub(crate) async fn trust_library_source(
    State(st): State<GovernState>,
    guard: Option<Extension<GuardCtx>>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<TrustSourceRequest>,
) -> Result<Json<TrustedSourceDto>, ApiError> {
    let by = org_caller(&st, &headers, &org, Action::Administer).await?;
    crate::base::orgs::refuse_reserved_org(&org, "trust a library source")?;
    let source = trust_source_key(&body.source)?;
    let store = store(&st)?;
    crate::base::orgs::note_org(st.connections.as_deref(), &org).await?;
    let now = st.clock.now().await.0;
    let t = store
        .trust_source(&TrustedSource {
            org,
            source,
            repository_id: body.repository_id,
            grant: body.grant.into(),
            trusted_by: by.clone(),
            trusted_at: now,
            step_up_ref: guard.and_then(|Extension(g)| g.confirmation_id()),
        })
        .await?;
    tracing::warn!(
        org = %t.org,
        source = %t.source,
        repository_id = ?t.repository_id,
        grant = t.grant.as_str(),
        by = %by,
        "library source trusted with {}",
        t.grant.describe()
    );
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), trusted_dto(&t)).await,
    ))
}

/// Stop trusting a library source with one grant, or with every grant when
/// `grant` is omitted; a named grant leaves the others. It tightens: no
/// step-up.
/// Runs created after it refuse a Step from that source that needs the
/// grant, and each launch of an existing Run checks it again. Administer
/// on the org.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/library-trust",
    params(("org" = String, Path, description = "org"), UntrustSourceQuery),
    summary = "Stop trusting a library source with one grant or all of them",
    responses(
        (status = 204, description = "no longer trusted"),
        (status = 400, description = "no `source`, or not a library source"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "not trusted with that grant (with any, when none is named), or libraries not configured")
    )
)]
pub(crate) async fn untrust_library_source(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    axum::extract::Query(q): axum::extract::Query<UntrustSourceQuery>,
) -> Result<StatusCode, ApiError> {
    let caller = org_admin_caller(&st, &headers, &org).await?;
    let source = q
        .source
        .as_deref()
        .ok_or_else(|| ApiError::BadRequest("name the trusted `source`".into()))?;
    let source = trust_source_key(source)?;
    let store = store(&st)?;
    let grants: Vec<TrustGrant> = match q.grant {
        Some(grant) => vec![grant.into()],
        None => vec![
            TrustGrant::ForgeCredentials,
            TrustGrant::BuildSandbox,
            TrustGrant::RegistryCredential,
        ],
    };
    let record = ChangeRecord::best_effort(change_event(
        &caller,
        &ops::LIBRARY_UNTRUST,
        Some(org.clone()),
        &[&org, &source],
        None,
        st.clock.now().await.0,
    ));
    let removed = store
        .untrust_source(&org, &source, &grants, Some(&record))
        .await?;
    if removed.is_empty() {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

/// The cloud identity an org chose for one entry of a library's
/// `permissions.cloud_identities`.
#[derive(Debug, Serialize, ToSchema)]
pub struct LibraryCloudIdentityDto {
    /// `<host>/<owner>/<repo>//<path>`, without a commit. Every installation
    /// of the file uses the choice.
    pub source: String,
    /// The entry's name in the library.
    pub request: String,
    /// The cloud identity's name, looked up for the Run's Environment, then
    /// its Project, then the org.
    pub identity: String,
    /// The forge's id of the repository it was chosen for: only versions
    /// fetched from it get the identity.
    pub repository_id: Option<u64>,
    pub chosen_by: String,
    pub chosen_at: i64,
}

impl crate::base::people::ShowsPeople for LibraryCloudIdentityDto {
    fn refs(&self) -> Vec<&str> {
        vec![&self.chosen_by]
    }
    fn show(&mut self, people: &crate::base::people::People) {
        people.show_one(&mut self.chosen_by);
    }
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChooseLibraryIdentityRequest {
    /// `<host>/<owner>/<repo>//<path>`; an `@<commit>` is dropped.
    pub source: String,
    /// The entry's name in the library's `permissions.cloud_identities`.
    pub request: String,
    /// The name of the cloud identity it gets.
    pub identity: String,
    /// The forge's id of the repository, one that a version fetched from the
    /// source has. Omitted: the installed version's, or the last fetched
    /// one's when none is installed. Refused with 409 when versions from more
    /// than one repository are installed.
    #[serde(default)]
    pub repository_id: Option<u64>,
}

/// `DELETE …/library-cloud-identities?source=…&request=…`.
#[derive(Debug, Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct ClearLibraryIdentityQuery {
    /// The library's source, `<host>/<owner>/<repo>//<path>`.
    pub source: String,
    /// The entry's name in the library.
    pub request: String,
}

/// Choose the cloud identity that an entry of an installed library's
/// `permissions.cloud_identities` gets, in place of the one chosen before.
/// It holds for every installation of the file, across upgrades, and for
/// Runs created from now on: a Run created with another choice refuses its
/// Step, or runs it without the identity when the entry is optional.
/// Needs a step-up: it loosens. Administer on the org.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/library-cloud-identities",
    params(("org" = String, Path, description = "org")),
    request_body = ChooseLibraryIdentityRequest,
    summary = "Choose the cloud identity a library gets",
    responses(
        (status = 200, body = LibraryCloudIdentityDto),
        (status = 400, description = "not a library source, not a cloud identity name, or no installed library from the source asks for the entry"),
        (status = 403, description = "not an org admin, or no step-up"),
        (status = 404, description = "libraries not configured"),
        (status = 409, description = "no version was fetched from `repository_id`, or it is left out and versions from more than one repository are installed")
    )
)]
pub(crate) async fn choose_library_identity(
    State(st): State<GovernState>,
    guard: Option<Extension<GuardCtx>>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<ChooseLibraryIdentityRequest>,
) -> Result<Json<LibraryCloudIdentityDto>, ApiError> {
    let by = org_caller(&st, &headers, &org, Action::Administer).await?;
    crate::base::orgs::refuse_reserved_org(&org, "choose a library's cloud identity")?;
    let source = trust_source_key(&body.source)?;
    check_identity_name(&body.identity)?;
    let store = store(&st)?;
    let stored = store.stored_repositories(&org, &source).await?;
    let repository_id = repository_given_to(&source, &stored, body.repository_id)?;
    if !is_requested(store, &org, &source, repository_id, &body.request).await? {
        return Err(ApiError::BadRequest(format!(
            "no library installed from `{source}` asks for a cloud identity `{}`",
            body.request.escape_debug()
        )));
    }
    let now = st.clock.now().await.0;
    let choice = store
        .choose_identity(&LibraryIdentityChoice {
            org,
            source,
            repository_id: body.repository_id,
            request: body.request,
            identity: body.identity,
            chosen_by: by.clone(),
            chosen_at: now,
            step_up_ref: guard.and_then(|Extension(g)| g.confirmation_id()),
        })
        .await?;
    tracing::warn!(
        org = %choice.org,
        source = %choice.source,
        request = %choice.request,
        identity = %choice.identity,
        by = %by,
        "cloud identity chosen for a library"
    );
    let dto = LibraryCloudIdentityDto {
        source: choice.source,
        request: choice.request,
        identity: choice.identity,
        repository_id: choice.repository_id,
        chosen_by: choice.chosen_by,
        chosen_at: choice.chosen_at,
    };
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// Take back the cloud identity chosen for an entry of a library. It
/// tightens: no step-up. A Run created from now on is refused when the entry
/// is required, and so is each launch of a Run created before; an optional
/// entry's Step runs without the identity. Administer on the org.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/library-cloud-identities",
    params(("org" = String, Path, description = "org"), ClearLibraryIdentityQuery),
    summary = "Take back the cloud identity a library gets",
    responses(
        (status = 204, description = "no identity is chosen for the entry now"),
        (status = 400, description = "not a library source"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "none was chosen, or libraries not configured")
    )
)]
pub(crate) async fn clear_library_identity(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    axum::extract::Query(q): axum::extract::Query<ClearLibraryIdentityQuery>,
) -> Result<StatusCode, ApiError> {
    org_caller(&st, &headers, &org, Action::Administer).await?;
    let source = trust_source_key(&q.source)?;
    store(&st)?
        .clear_identity(&org, &source, &q.request)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(StatusCode::NO_CONTENT)
}

/// How many fetched versions that were never installed an org keeps, besides
/// the one just fetched. A fetch past this deletes the oldest of them.
pub const MAX_NEVER_INSTALLED_VERSIONS: usize = 50;

/// Fetch a library from a git source pinned to a commit, check it compiles
/// as a closed library, store it, and return it with the diff from the
/// version installed under the same name. Installs nothing. The version keeps
/// the forge's id of its repository. When the forge gives none, the fetch is
/// refused if the org has an installation, a grant or a cloud identity choice
/// from the repository's name, or has recorded an id for it. The org keeps
/// the [`MAX_NEVER_INSTALLED_VERSIONS`] most recent fetches that were never
/// installed; an older one has to be fetched again. Administer on the org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/libraries/fetch",
    params(("org" = String, Path, description = "org")),
    request_body = FetchLibraryRequest,
    summary = "Fetch a library version to review before installing",
    responses(
        (status = 200, body = FetchedLibraryDto),
        (status = 400, description = "a bad source or name, a fetch that failed, a repository whose id could not be read while the org has an installation, a grant or an id for its name, or a file that does not compile as a closed library"),
        (status = 403, description = "not an org admin, a host Scarab does not fetch from, or a private repository outside the org"),
        (status = 404, description = "libraries not configured")
    )
)]
pub(crate) async fn fetch_library(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<FetchLibraryRequest>,
) -> Result<Json<FetchedLibraryDto>, ApiError> {
    let by = org_caller(&st, &headers, &org, Action::Administer).await?;
    crate::base::orgs::refuse_reserved_org(&org, "install a library")?;
    let store = store(&st)?;
    let requested_ref = body.git_ref.as_deref().map(str::trim);
    let src = match requested_ref {
        None => LibrarySource::parse(&body.source).map_err(ApiError::BadRequest)?,
        Some(git_ref) => {
            let unpinned =
                LibrarySource::parse_unpinned(&body.source).map_err(ApiError::BadRequest)?;
            let commit = st
                .library_sources()
                .resolve_ref(&org, &unpinned, git_ref, body.connection.as_deref())
                .await?;
            unpinned.at(&commit).map_err(ApiError::BadRequest)?
        }
    };
    let name = match body.name.as_deref() {
        Some(name) => {
            check_name(name)?;
            name.to_string()
        }
        None => {
            let name = src.default_name();
            if let Some(why) = library_name_error(&name) {
                return Err(ApiError::BadRequest(format!(
                    "the default name `{name}` (`<owner>::<repo>::<file name>`) is not a \
                     library name ({why}); name the library with `name`"
                )));
            }
            name
        }
    };
    let content = st
        .library_sources()
        .read_source(&org, &src, body.connection.as_deref())
        .await?;
    crate::base::orgs::note_org(st.connections.as_deref(), &org).await?;
    let hash = content_hash(&content);
    check_compiles(store, &org, &name, &content).await?;
    let repository = fetched_repository(&st, store, &org, &src, body.connection.as_deref()).await?;
    let repository_id = repository.dto.as_ref().ok().map(|r| r.id);
    let now = st.clock.now().await.0;
    let before = store.version(&org, &hash).await?;
    let stored = store
        .put_version(&LibraryVersion {
            org: org.clone(),
            content_hash: hash.clone(),
            content: content.clone(),
            source: src.to_string(),
            name: name.clone(),
            fetched_by: by,
            fetched_at: now,
            requested_ref: requested_ref.map(str::to_string),
            resolved_commit: src.commit.clone(),
            repository_id,
        })
        .await?;
    // The guard's record names what was fetched, as the catalog cannot read
    // it from this body.
    guard.name_target(&src.to_string());
    if before.as_ref() == Some(&stored) {
        guard.unchanged("the version is stored already");
    }
    // Bound what fetches store: an org keeps its most recent fetched
    // versions that were never installed, and the older ones go. A failed
    // prune does not fail the fetch; the next fetch prunes again.
    if let Err(e) = store
        .prune_never_installed(&org, MAX_NEVER_INSTALLED_VERSIONS, &stored.content_hash)
        .await
    {
        tracing::warn!(org = %org, error = %e, "pruning fetched library versions failed");
    }
    let current = store.installation(&org, &name).await?;
    let (diff, compared) = match &current {
        Some(c) => {
            let old = store
                .version(&org, &c.content_hash)
                .await?
                .ok_or(LibraryStoreError::Conflict)?;
            (
                line_diff(&old.content, &content),
                ComparedWith::installed(old, stored.repository_id),
            )
        }
        None => (String::new(), ComparedWith::FirstInstall),
    };
    let carried = store
        .held_by_version(&org, &stored.content_hash)
        .await?
        .grants;
    let from_another = matches!(compared, ComparedWith::AnotherRepository(_));
    let permissions = describe(store, &org, &name, stored.clone(), compared).await?;
    let repository_changed = from_another
        || !permissions.installed_from_another_repository.is_empty()
        || (current.is_none() && given_to_another(store, &stored).await?);
    if repository_changed {
        tracing::warn!(org = %org, source = %stored.source, repository_id = ?stored.repository_id,
            "a library was fetched from another repository than the org's grants name");
    }
    let content_unchanged = current
        .as_ref()
        .is_some_and(|c| c.content_hash == stored.content_hash);
    Ok(Json(FetchedLibraryDto {
        name,
        source: stored.pinned_source(),
        content_hash: stored.content_hash,
        requested_ref: stored.requested_ref,
        resolved_commit: stored.resolved_commit,
        content,
        current: current.map(|c| InstalledVersionDto {
            content_hash: c.content_hash,
            source: c.source,
            requested_ref: c.requested_ref,
            resolved_commit: c.resolved_commit,
        }),
        diff,
        content_unchanged,
        carried_grants: carried.into_iter().map(Into::into).collect(),
        permissions,
        repository_id: stored.repository_id,
        repository_unread: repository.dto.as_ref().err().cloned(),
        repository: repository.dto.ok(),
        repository_recorded: repository.recorded,
        repository_changed,
    }))
}

/// The repository a fetch reads from.
struct FetchedRepository {
    /// `Err` is why the forge gave no id.
    dto: Result<LibraryRepositoryDto, String>,
    recorded: bool,
}

/// Checks `content` compiles as `lib:<name>` in `org`, in place of whatever
/// is installed under that name.
async fn check_compiles(
    store: &dyn LibraryStore,
    org: &str,
    name: &str,
    content: &str,
) -> Result<(), ApiError> {
    let mut installed = store.installed_for_compile(org).await?;
    installed.remove(name);
    let content = content.to_string();
    let owned_name = name.to_string();
    let checked = tokio::task::spawn_blocking(move || {
        scarab_pipeline::check_installed_library(&owned_name, &content, &installed)
    })
    .await
    .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    checked.map_err(|d| {
        ApiError::BadRequest(format!(
            "the file cannot be installed as `lib:{name}`:\n  - {}",
            d.join("\n  - ")
        ))
    })
}

/// Which repository `src` names now, its id recorded on what the org kept for
/// the name before ids were ([`LibraryStore::adopt_repository`]). With no id
/// from the forge, a version could not be told from another repository's:
/// refused when the org relies on anything from the name
/// ([`needs_repository_id`]), with an id or without.
async fn fetched_repository(
    st: &GovernState,
    store: &dyn LibraryStore,
    org: &str,
    src: &LibrarySource,
    connection: Option<&str>,
) -> Result<FetchedRepository, ApiError> {
    let read = st
        .library_sources()
        .read_repository(org, src, connection)
        .await;
    let source = src.to_string();
    let read = match read {
        Ok(read) => read,
        Err(why) => {
            let stored = store.stored_repositories(org, &source).await?;
            if !needs_repository_id(&stored) {
                return Ok(FetchedRepository {
                    dto: Err(why),
                    recorded: false,
                });
            }
            return Err(ApiError::BadRequest(format!(
                "Scarab could not read the repository id of {}/{}/{}, so it cannot tell whether \
                 this is the repository the org's libraries and grants are from: {why}. If the \
                 repository was renamed, use its new name; otherwise fetch again later",
                src.host, src.owner, src.repo
            )));
        }
    };
    let repository = RepositoryRead::new(read.id, read.created_at.as_deref());
    let recorded = store.adopt_repository(org, &source, &repository).await? > 0;
    if recorded {
        tracing::info!(org = %org, source = %source, repository_id = read.id,
            "repository id recorded on a library's versions and grants");
    }
    Ok(FetchedRepository {
        dto: Ok(LibraryRepositoryDto {
            id: read.id,
            owner: read.owner_login,
            created_at: read.created_at,
        }),
        recorded,
    })
}

/// Whether the org has a grant or a cloud identity choice for `version`'s
/// source that was given to another repository.
async fn given_to_another(
    store: &dyn LibraryStore,
    version: &LibraryVersion,
) -> Result<bool, ApiError> {
    let key = trust_match_key(&version.source);
    let trusted = store.trusted_sources(&version.org).await?;
    let chosen = store
        .identity_choices(&version.org, &version.source)
        .await?;
    Ok(trusted
        .iter()
        .filter(|t| trust_match_key(&t.source) == key)
        .map(|t| t.repository_id)
        .chain(chosen.values().map(|c| c.repository_id))
        .any(|id| id != version.repository_id))
}

/// Install or upgrade `lib:<name>` to a fetched version. Needs a step-up:
/// installing and upgrading loosen (ADR-0076 §4). `replaces` must be the
/// hash installed now, or omitted when nothing is. The hash installed now,
/// fetched again at another ref or commit, moves the installation to that
/// ref and commit, as an upgrade does; at the ref and commit installed, it
/// is refused with 409. When the org trusts the
/// version's source with any grant, `carry_grants` must name exactly
/// those grants: trust is kept per source, so the new version gets them, and
/// the admin says so. A version that asks for more than the installed one is
/// refused unless `accept` names each new or changed entry of its
/// permissions; `allow` and `cloud_identities` give what its list asks for,
/// written with the installation or not at all. The `op.completed` event
/// names the grants carried and given, the cloud identities chosen, the
/// version installed and the one it replaced.
/// Administer on the org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/library-installations",
    params(("org" = String, Path, description = "org")),
    request_body = InstallLibraryRequest,
    summary = "Install or upgrade a library",
    responses(
        (status = 200, body = LibraryInstallationDto),
        (status = 400, description = "a bad name or hash, a version not fetched into this org, one that no longer compiles here, `carry_grants` that are not the grants the source holds, or a permission the version asks for that the install does not name"),
        (status = 403, description = "not an org admin, or no step-up"),
        (status = 404, description = "libraries not configured"),
        (status = 409, description = "`replaces` is not what is installed now, the version is installed already at the same ref and commit, a grant in `allow` was given since, a cloud identity was chosen, changed or cleared since, or the version was fetched again at another ref or commit than `requested_ref` and `resolved_commit` name")
    )
)]
pub(crate) async fn install_library(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<InstallLibraryRequest>,
) -> Result<Json<LibraryInstallationDto>, ApiError> {
    let by = org_caller(&st, &headers, &org, Action::Administer).await?;
    crate::base::orgs::refuse_reserved_org(&org, "install a library")?;
    let name = body.name;
    check_name(&name)?;
    check_hash(&body.content_hash)?;
    let store = store(&st)?;
    let version = store
        .version(&org, &body.content_hash)
        .await?
        .ok_or_else(|| {
            ApiError::from(LibraryStoreError::UnknownVersion(body.content_hash.clone()))
        })?;
    // Checked again: the org's other libraries may have changed since the
    // fetch, and a version fetched under another name is installed here.
    check_compiles(store, &org, &name, &version.content).await?;
    // Checked before the step-up, so a request that names the wrong grants
    // is refused without asking for a confirmation (git-bug 9c54b46). The
    // store checks again in the install's own transaction.
    let held = store.held_by_version(&org, &version.content_hash).await?;
    let carried = held.grants;
    let acked: BTreeSet<TrustGrant> = body.carry_grants.iter().map(|&g| g.into()).collect();
    if let Some(why) = carry_refusal(&version.source, &carried, &acked) {
        return Err(ApiError::BadRequest(why));
    }
    // What it asks for and what the install gives, checked before the
    // step-up too. `replaces` decides what it is compared with, and the store
    // refuses the install unless that version is still installed.
    let compared = match &body.replaces {
        None => ComparedWith::FirstInstall,
        Some(h) => match store.version(&org, h).await? {
            Some(old) => ComparedWith::installed(old, version.repository_id),
            None => return Err(LibraryStoreError::Conflict.into()),
        },
    };
    let gives = check_install(
        &version.content,
        &compared,
        &carried,
        InstallNames {
            allow: body.allow.iter().map(|&g| g.into()).collect(),
            cloud_identities: body.cloud_identities,
            shown_cloud_identities: body.shown_cloud_identities,
            accept: body.accept.into_iter().collect(),
        },
    )?;
    gives.check_shown(&held.cloud_identities)?;
    // What the admin fetched, and what it replaces: the step-up names them,
    // and the installation records the ones confirmed here, whatever a
    // fetch after this read changes on the version. A client that names
    // the fetch it reviewed is refused when the version was fetched again
    // since, at another ref or commit.
    let version_commit = version.commit();
    let reviewed_ref = body
        .requested_ref
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty());
    match body.resolved_commit.as_deref() {
        Some(reviewed_commit) => {
            if reviewed_ref != version.requested_ref.as_deref() || reviewed_commit != version_commit
            {
                return Err(ApiError::Conflict(format!(
                    "this version was fetched again since you reviewed it: you reviewed {}, and \
                     it now reads {}; fetch again and review it",
                    fetched_as(reviewed_ref, reviewed_commit),
                    fetched_as(version.requested_ref.as_deref(), &version_commit)
                )));
            }
        }
        None if reviewed_ref.is_some() => {
            return Err(ApiError::BadRequest(
                "`requested_ref` names the reviewed fetch only with its `resolved_commit`".into(),
            ));
        }
        None => {}
    }
    let fetched = fetched_as(version.requested_ref.as_deref(), &version_commit);
    let current = store.installation(&org, &name).await?;
    // The same content at another ref or commit moves the installation
    // there; the same content at the same ref and commit changes nothing.
    if let Some(c) = &current {
        if c.content_hash == version.content_hash
            && c.resolved_commit == version_commit
            && c.requested_ref == version.requested_ref
        {
            return Err(ApiError::Conflict(format!(
                "`lib:{name}` is installed at this version already, fetched at {fetched}; nothing would change"
            )));
        }
    }
    let replaced = match &body.replaces {
        Some(h) => current.filter(|i| &i.content_hash == h),
        None => None,
    };
    let replaced_as = replaced
        .as_ref()
        .map(|i| fetched_as(i.requested_ref.as_deref(), &i.resolved_commit));
    let fetch_line = match &replaced_as {
        Some(old) => format!("fetched at = {old} to {fetched}"),
        None => format!("fetched at = {fetched}"),
    };
    // Installing and upgrading always loosen: a step-up, once the request
    // is known to be one that can run.
    guard.require_noting(vec![fetch_line]).await?;
    crate::base::orgs::note_org(st.connections.as_deref(), &org).await?;
    let replaces = match body.replaces {
        Some(h) => Replaces::Version(h),
        None => Replaces::Nothing,
    };
    let now = st.clock.now().await.0;
    let installed = store
        .install_giving(
            &NewInstallation {
                org: org.clone(),
                name,
                content_hash: version.content_hash,
                installed_by: by,
                installed_at: now,
                step_up_ref: guard.confirmation_id(),
                requested_ref: version.requested_ref.clone(),
                resolved_commit: version_commit.clone(),
            },
            &replaces,
            &acked,
            &gives,
        )
        .await
        .map_err(|e| match e {
            // A trust grant made or removed since the check above.
            LibraryStoreError::CarriedGrants(held) => {
                match carry_refusal(&version.source, &held, &acked) {
                    Some(why) => ApiError::BadRequest(why),
                    None => ApiError::from(LibraryStoreError::CarriedGrants(held)),
                }
            }
            e => ApiError::from(e),
        })?;
    // The install committed with exactly the acknowledged grants.
    let carried = acked;
    let carried_names: Vec<&str> = carried.iter().map(|g| g.as_str()).collect();
    guard.note_completed("carried_grants", serde_json::json!(carried_names));
    let given_names: Vec<&str> = gives.allow.iter().map(|g| g.as_str()).collect();
    guard.note_completed("given_grants", serde_json::json!(given_names));
    guard.note_completed(
        "cloud_identities",
        serde_json::json!(gives.cloud_identities),
    );
    guard.note_completed(
        "version",
        serde_json::json!({
            "fetched_as": fetched,
            "requested_ref": installed.requested_ref,
            "resolved_commit": installed.resolved_commit,
        }),
    );
    if let (Some(old), Some(old_as)) = (&replaced, &replaced_as) {
        guard.note_completed(
            "replaced",
            serde_json::json!({
                "fetched_as": old_as,
                "content_hash": old.content_hash,
                "requested_ref": old.requested_ref,
                "resolved_commit": old.resolved_commit,
            }),
        );
    }
    tracing::info!(
        org = %org,
        library = %installed.name,
        content_hash = %installed.content_hash,
        fetched_as = %fetched,
        replaced = replaced_as.as_deref().unwrap_or("nothing"),
        "library installed"
    );
    if !carried.is_empty() {
        tracing::warn!(
            org = %org,
            library = %installed.name,
            source = %version.source,
            grants = %carried_names.join(","),
            "library version installed with the grants its source holds"
        );
    }
    if !given_names.is_empty() || gives.cloud_identities.values().any(Option::is_some) {
        tracing::warn!(
            org = %org,
            library = %installed.name,
            source = %version.source,
            grants = %given_names.join(","),
            cloud_identities = ?gives.cloud_identities,
            "library installed with new permissions"
        );
    }
    let yanks = store.yanks(&org).await?;
    Ok(Json(
        crate::base::people::shown(
            st.identities.as_deref(),
            installation_dto(&installed, version.repository_id, &yanks),
        )
        .await,
    ))
}

/// Remove an installation, by its id. Pipelines that invoke it then fail to
/// compile, never in the middle of a Run. Removing tightens: no step-up.
/// Administer on the org. An id of another org's installation is not found.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/library-installations/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "installation id")
    ),
    summary = "Remove an installed library",
    responses(
        (status = 204, description = "removed"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no installation with this id in the org, or libraries not configured")
    )
)]
pub(crate) async fn remove_library(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let caller = org_admin_caller(&st, &headers, &org).await?;
    let store = store(&st)?;
    let record = ChangeRecord::best_effort(change_event(
        &caller,
        &ops::LIBRARY_REMOVE,
        Some(org.clone()),
        &[&org, &id],
        None,
        st.clock.now().await.0,
    ));
    store
        .remove(&org, &id, Some(&record))
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(StatusCode::NO_CONTENT)
}

/// Yank a version in this org: new Runs that use it are refused, and so are
/// launches of its Steps and releases of its gates in Runs that already
/// use it, Reruns and Retries included (ADR-0076 §6). Yanking tightens: no
/// step-up. Administer on the org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/library-yanks",
    params(("org" = String, Path, description = "org")),
    request_body = YankLibraryRequest,
    summary = "Yank a library version",
    responses(
        (status = 200, body = LibraryYankDto),
        (status = 400, description = "a bad hash, an empty or long reason, or a version this org never fetched"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "libraries not configured")
    )
)]
pub(crate) async fn yank_library(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<YankLibraryRequest>,
) -> Result<Json<LibraryYankDto>, ApiError> {
    let caller = org_admin_caller(&st, &headers, &org).await?;
    // The Runs the yank cancels record how the request arrived (ADR-0086 §6).
    let via = caller.delegation_trail();
    let by = caller.principal.subject.clone();
    check_hash(&body.content_hash)?;
    let reason = body.reason.trim();
    if reason.is_empty() || reason.len() > MAX_REASON_BYTES {
        return Err(ApiError::BadRequest(format!(
            "a yank needs a reason of 1 to {MAX_REASON_BYTES} bytes; every refusal shows it"
        )));
    }
    let now = st.clock.now().await.0;
    let store = store(&st)?;
    let mut event = change_event(
        &caller,
        &ops::LIBRARY_YANK,
        Some(org.clone()),
        &[&org, &body.content_hash],
        None,
        now,
    );
    event.detail = serde_json::json!({ "reason": reason });
    let yank = LibraryYank {
        org,
        content_hash: body.content_hash,
        reason: reason.to_string(),
        yanked_by: by.clone(),
        yanked_at: now,
    };
    let y = store
        .yank(&yank, Some(&ChangeRecord::best_effort(event)))
        .await?;
    tracing::warn!(org = %y.org, version = %y.content_hash, by = %by, "library version yanked");
    let mut dto = described_yank(store, &y).await?;
    // After the yank is stored, so no Step from the version launches while
    // the Runs are being cancelled. Each cancel is the operator cancel a
    // Run's Cancel button makes, journalled with the caller as `by`.
    if body.cancel_runs {
        for r in yank_impact(st.db.as_ref(), &y.org, &y.content_hash)
            .await?
            .runs
        {
            let run = scarab_engine::RunId(r.id.clone());
            match scarab_engine::cancel_run_request(
                &*st.db,
                &*st.clock,
                &run,
                Some(by.clone()),
                via.clone(),
            )
            .await
            {
                Ok(true) => dto.cancelled_runs.push(r.id),
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(run = %r.id, error = %e, "cancelling a Run on yank failed")
                }
            }
        }
    }
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// The Runs in progress in this org that use a library version: what a yank
/// of it would stop. Administer on the org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/library-yanks/{hash}/impact",
    params(
        ("org" = String, Path, description = "org"),
        ("hash" = String, Path, description = "content hash")
    ),
    summary = "The Runs in progress that use a library version",
    responses(
        (status = 200, body = YankImpactDto),
        (status = 400, description = "not a content hash"),
        (status = 403, description = "not an org admin")
    )
)]
pub(crate) async fn get_yank_impact(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, hash)): Path<(String, String)>,
) -> Result<Json<YankImpactDto>, ApiError> {
    org_caller(&st, &headers, &org, Action::Administer).await?;
    check_hash(&hash)?;
    Ok(Json(yank_impact(st.db.as_ref(), &org, &hash).await?))
}

/// Lift a yank. Needs a step-up: it loosens (ADR-0076 §6). Administer on
/// the org.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/library-yanks/{hash}",
    params(
        ("org" = String, Path, description = "org"),
        ("hash" = String, Path, description = "content hash")
    ),
    summary = "Lift a library yank",
    responses(
        (status = 200, body = LibraryYankDto),
        (status = 403, description = "not an org admin, or no step-up"),
        (status = 404, description = "not yanked, or libraries not configured")
    )
)]
pub(crate) async fn unyank_library(
    State(st): State<GovernState>,
    headers: HeaderMap,
    Path((org, hash)): Path<(String, String)>,
) -> Result<Json<LibraryYankDto>, ApiError> {
    org_caller(&st, &headers, &org, Action::Administer).await?;
    let store = store(&st)?;
    let y = store.unyank(&org, &hash).await?.ok_or(ApiError::NotFound)?;
    let dto = described_yank(store, &y).await?;
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_diff_marks_changed_lines_only() {
        let old = "kind: library\nsteps:\n  - id: a\n    image: x@sha256:1\n";
        let new = "kind: library\nsteps:\n  - id: a\n    image: x@sha256:2\n";
        assert_eq!(
            line_diff(old, new),
            " kind: library\n steps:\n   - id: a\n-    image: x@sha256:1\n+    image: x@sha256:2\n"
        );
        assert_eq!(line_diff("", "a\n"), "+a\n");
        assert_eq!(line_diff("a\nb\nc\n", "a\nc\n"), " a\n-b\n c\n");
    }
}
