//! The `LibraryStore` port (ADR-0076 §4, §6): the libraries an org has
//! installed, the versions it has fetched, the versions it has yanked, and
//! the library sources it trusts with forge credentials.
//!
//! Every library is installed the same way, whoever wrote it: Scarab's own
//! libraries carry no mark and no trust of their own.
//!
//! Everything is per org. There is no orgs table: an org is the `org` of a
//! repo binding.
//!
//! - A **LibraryVersion** is one library file as fetched, keyed by
//!   `(org, content_hash)`; the hash is SHA-256 of the content, lowercase hex,
//!   the same hash the compiler records in a Step's `origin`.
//! - A **LibraryInstallation** names the version the org uses under one
//!   library name ([`library_name_error`]). Installing and upgrading take the hash the caller
//!   expects to replace, so an upgrade confirmed against one diff cannot
//!   replace a version someone else installed in between.
//! - A **yank** refuses a version in one org (§6). [`yank_refusals`] is the
//!   check, a PolicyInvariant: no Policy is consulted and none can let a
//!   yanked version run.
//!
//! The caller supplies times, as every store port here does.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use scarab_identity::ChangeRecord;
use scarab_pipeline::{InstalledLibrary, OriginEntry, OriginKind};

pub use scarab_pipeline::{library_name_error, LIBRARY_NAME_RULE};

/// One library file as fetched into an org.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryVersion {
    pub org: String,
    /// SHA-256 of `content`, lowercase hex.
    pub content_hash: String,
    pub content: String,
    /// The git source it was fetched from, pinned to a commit:
    /// `github.com/acme/scarab-libs//deploy-helm.yaml@<commit>`.
    pub source: String,
    /// The library name it was fetched for, as `invoke: lib:` names it.
    pub name: String,
    pub fetched_by: String,
    pub fetched_at: i64,
    /// The branch, tag or commit the most recent fetch of this content from
    /// this version's file asked for; `None` when that fetch named the
    /// commit in `source` itself (`…@<commit>`). An install copies it, so
    /// the installation says what the admin reviewed.
    #[serde(default)]
    pub requested_ref: Option<String>,
    /// The full commit that fetch read the file at. The same file can be at
    /// more than one commit, so it may differ from the commit in `source`,
    /// which is the first fetch's. Empty in a record from before it was
    /// kept; [`LibraryVersion::commit`] then reads the one in `source`.
    #[serde(default)]
    pub resolved_commit: String,
    /// The forge's id of the repository it was fetched from. The source names
    /// a repository; another repository under the same name has another id,
    /// and none of the first one's grants. `None` for a version fetched
    /// before ids were kept, and for one whose forge gave no id.
    #[serde(default)]
    pub repository_id: Option<u64>,
}

impl LibraryVersion {
    /// [`resolved_commit`](Self::resolved_commit), or the commit in
    /// `source` when none was recorded.
    pub fn commit(&self) -> String {
        if self.resolved_commit.is_empty() {
            pinned_commit(&self.source).to_string()
        } else {
            self.resolved_commit.clone()
        }
    }

    /// The version's file pinned to [`commit`](Self::commit): what its most
    /// recent fetch from that file read, and what an install of it records.
    pub fn pinned_source(&self) -> String {
        pinned_at(&self.source, &self.commit())
    }
}

/// The version an org uses under one library name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryInstallation {
    /// Store-minted when the library is first installed: 10 random
    /// lowercase hex, unique across orgs. An upgrade keeps it; a removal and
    /// a new install get a new one. What the settings page's URL carries.
    #[serde(default)]
    pub id: String,
    pub org: String,
    /// The library name, as `invoke: lib:` names it.
    pub name: String,
    pub content_hash: String,
    /// The installed version's file, pinned to
    /// [`resolved_commit`](Self::resolved_commit) ([`pinned_at`]): moving the
    /// installation to another commit of a file that did not change moves
    /// this too.
    pub source: String,
    pub installed_by: String,
    pub installed_at: i64,
    /// The StepUpConfirmation that approved the install, when one was needed.
    pub step_up_ref: Option<String>,
    /// The branch, tag or commit the fetch of the installed version asked
    /// for, copied at install: a later fetch of the same content under
    /// another ref does not change it. `None` when that fetch named the
    /// commit in the source, and for an install from before it was kept.
    #[serde(default)]
    pub requested_ref: Option<String>,
    /// The full commit that fetch read the file at, copied at install. For
    /// an install from before it was kept, the commit in `source`.
    #[serde(default)]
    pub resolved_commit: String,
}

/// An install or upgrade.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewInstallation {
    pub org: String,
    pub name: String,
    /// A version already stored in the org.
    pub content_hash: String,
    pub installed_by: String,
    pub installed_at: i64,
    pub step_up_ref: Option<String>,
    /// The version's [`requested_ref`](LibraryVersion::requested_ref), as the
    /// caller read it: what the installation records.
    pub requested_ref: Option<String>,
    /// The version's [`commit`](LibraryVersion::commit), as the caller read
    /// it.
    pub resolved_commit: String,
}

/// What the caller expects to replace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Replaces {
    /// Nothing: a first install.
    Nothing,
    /// The installation at this hash: an upgrade (or a downgrade).
    Version(String),
}

/// A yanked version (ADR-0076 §6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryYank {
    pub org: String,
    pub content_hash: String,
    /// What the admin wrote; every refusal quotes it.
    pub reason: String,
    pub yanked_by: String,
    pub yanked_at: i64,
}

/// What an org's trust in a library source grants. Each is trusted on its
/// own: trusting a source with forge credentials does not trust it with the
/// build sandbox, and the reverse (ADR-0018, amendment of 2026-11-12). The
/// variants are in the order of their names, so a store lists a source's
/// grants in the same order whether it sorts the enum or the name.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TrustGrant {
    /// A Step from the source may run in a `security.sandbox`.
    BuildSandbox,
    /// A Step from the source may receive a long-lived forge credential
    /// (ADR-0076 §9), and, with [`RegistryCredential`](Self::RegistryCredential)
    /// too, the forge-derived registry credential.
    #[default]
    ForgeCredentials,
    /// A Step from the source with `registry_auth` may receive the Run's
    /// registry credential: the `REGISTRY_AUTH` secret, or the forge-derived
    /// one when the source is trusted with forge credentials too.
    RegistryCredential,
}

impl TrustGrant {
    /// The name the store and the API use.
    pub fn as_str(self) -> &'static str {
        match self {
            TrustGrant::ForgeCredentials => "forge_credentials",
            TrustGrant::BuildSandbox => "build_sandbox",
            TrustGrant::RegistryCredential => "registry_credential",
        }
    }

    /// The grant named `s` ([`as_str`](Self::as_str)), if any.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "forge_credentials" => Some(TrustGrant::ForgeCredentials),
            "build_sandbox" => Some(TrustGrant::BuildSandbox),
            "registry_credential" => Some(TrustGrant::RegistryCredential),
            _ => None,
        }
    }

    /// How a message names what the grant trusts the source with.
    pub fn describe(self) -> &'static str {
        match self {
            TrustGrant::ForgeCredentials => "forge credentials",
            TrustGrant::BuildSandbox => "the build sandbox",
            TrustGrant::RegistryCredential => "the registry credential",
        }
    }
}

/// A library source an org trusts with one [`TrustGrant`] (ADR-0076 §9,
/// ADR-0018 amendment of 2026-11-12). Keyed by the org, the source without
/// its commit ([`trust_key`]) and the grant, so trust carries across
/// upgrades from the same source. It holds for the versions fetched from the
/// repository with its [`repository_id`](Self::repository_id) only
/// ([`VersionHolds`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedSource {
    pub org: String,
    /// `<host>/<owner>/<repo>//<path>`, no `@<commit>`.
    pub source: String,
    /// What the trust grants. A record stored before grants existed is
    /// trust with forge credentials.
    #[serde(default)]
    pub grant: TrustGrant,
    pub trusted_by: String,
    pub trusted_at: i64,
    /// The StepUpConfirmation that approved it, when one was needed.
    pub step_up_ref: Option<String>,
    /// The forge's id of the repository it was given to. `None` until a fetch
    /// records one.
    #[serde(default)]
    pub repository_id: Option<u64>,
}

/// The cloud identity an org chose for one entry of a library's
/// `permissions.cloud_identities` (ADR 0099 §4). Kept like the grants, per
/// source without its commit ([`trust_key`]), and per entry name: every
/// installation of the file uses it, and a renamed entry or a file from
/// another source has none.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryIdentityChoice {
    pub org: String,
    /// `<host>/<owner>/<repo>//<path>`, no `@<commit>`.
    pub source: String,
    /// The entry's name in the library file.
    pub request: String,
    /// The name of a cloud identity, looked up per Project and Environment
    /// when a Run is created.
    pub identity: String,
    pub chosen_by: String,
    pub chosen_at: i64,
    /// The StepUpConfirmation that approved it, when one was needed.
    pub step_up_ref: Option<String>,
    /// The forge's id of the repository it was chosen for, as in
    /// [`TrustedSource::repository_id`].
    #[serde(default)]
    pub repository_id: Option<u64>,
}

/// What an org gives the library in one stored version: the grants and the
/// cloud identity choices kept for its source ([`trust_match_key`]) and its
/// repository id. A record with another id was given to another repository
/// that had the name, and one with no id matches only a version with none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VersionHolds {
    /// The version's source, as stored.
    pub source: String,
    pub repository_id: Option<u64>,
    pub grants: BTreeSet<TrustGrant>,
    /// Entry name to the name of the identity chosen for it.
    pub cloud_identities: BTreeMap<String, String>,
}

impl VersionHolds {
    /// Whether the version is the library at `source` in the repository with
    /// `repository_id`: the same file by [`trust_match_key`] and the same id.
    /// A version with no id is no named repository's.
    pub fn is_from(&self, source: &str, repository_id: u64) -> bool {
        self.repository_id == Some(repository_id)
            && trust_match_key(&self.source) == trust_match_key(source)
    }
}

/// A repository as the forge describes it when a file is fetched from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepositoryRead {
    pub id: u64,
    /// When it was created (unix ms). `None` when the forge did not say.
    pub created_at: Option<i64>,
}

/// How much later than a record a repository may say it was created and still
/// be the one the record is about: the forge's clock and the server's differ.
pub const CREATED_AFTER_SLACK_MS: i64 = 10 * 60 * 1000;

impl RepositoryRead {
    /// `created_at` as the forge writes it (RFC 3339); one that does not
    /// parse is as if the forge did not say.
    pub fn new(id: u64, created_at: Option<&str>) -> Self {
        Self {
            id,
            created_at: created_at
                .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.timestamp_millis()),
        }
    }

    /// Whether a record written at `written_at` (unix ms) can be about this
    /// repository: not when it was created later, and not when the forge did
    /// not say when.
    pub fn existed_at(&self, written_at: i64) -> bool {
        self.created_at
            .is_some_and(|created| created <= written_at.saturating_add(CREATED_AFTER_SLACK_MS))
    }
}

/// The repository one of an org's records about a source name is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredRepository {
    pub repository_id: Option<u64>,
    /// The org relies on it: a grant, a choice, or a version of any file of
    /// the repository that is installed now. `false` for a version that was
    /// only fetched.
    pub held: bool,
    /// `Some` for a version of the asked file itself: whether it is installed
    /// now, and when it was fetched. `None` for a grant, a choice, and a
    /// version of another file of the repository.
    pub version: Option<StoredVersion>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredVersion {
    pub installed: bool,
    pub fetched_at: i64,
}

/// Whether what an org stored for a repository's name must not be mixed with
/// a version of unknown origin: the org relies on some of it, or knows an id.
pub fn needs_repository_id(stored: &[StoredRepository]) -> bool {
    stored.iter().any(|r| r.held || r.repository_id.is_some())
}

/// The ids recorded for a repository's name.
pub fn known_repository_ids(stored: &[StoredRepository]) -> BTreeSet<u64> {
    stored.iter().filter_map(|r| r.repository_id).collect()
}

/// The repository a grant or a choice for a source is given to when no
/// version is named: the one its installed versions are from, else the newest
/// fetched version's, else the only one recorded for the name. An `Err` lists
/// the ones it could be.
fn repository_of_source(stored: &[StoredRepository]) -> Result<Option<u64>, BTreeSet<Option<u64>>> {
    let versions = || {
        stored
            .iter()
            .filter_map(|r| r.version.map(|v| (v, r.repository_id)))
    };
    let installed: BTreeSet<Option<u64>> = versions()
        .filter(|(v, _)| v.installed)
        .map(|(_, id)| id)
        .collect();
    if installed.len() > 1 {
        return Err(installed);
    }
    if let Some(id) = installed.first() {
        return Ok(*id);
    }
    if let Some((_, id)) = versions().max_by_key(|(v, id)| (v.fetched_at, *id)) {
        return Ok(id);
    }
    let known = known_repository_ids(stored);
    match known.len() {
        0 => Ok(None),
        1 => Ok(known.first().copied()),
        _ => Err(known.into_iter().map(Some).collect()),
    }
}

/// The repository a grant or a choice for `source` is given to: `asked`, when
/// a version of the file was fetched from it; else the one its installed
/// versions are from, the newest fetched one's when none is installed, or the
/// only one recorded for the name. `stored` is what the org has for the
/// source ([`LibraryStore::stored_repositories`]).
pub fn repository_given_to(
    source: &str,
    stored: &[StoredRepository],
    asked: Option<u64>,
) -> Result<Option<u64>, LibraryStoreError> {
    match asked {
        Some(id) => {
            let fetched = stored
                .iter()
                .any(|r| r.version.is_some() && r.repository_id == asked);
            if fetched {
                Ok(asked)
            } else {
                Err(LibraryStoreError::RepositoryNotFetched {
                    library: trust_key(source).to_string(),
                    id,
                })
            }
        }
        None => repository_of_source(stored).map_err(|ids| LibraryStoreError::RepositoryUnclear {
            library: trust_key(source).to_string(),
            ids,
        }),
    }
}

/// What an install gives a library's source, written with the installation
/// or not at all (ADR 0099 §3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstallGives {
    /// The grants added to the ones the source holds.
    pub allow: BTreeSet<TrustGrant>,
    /// For each entry of `permissions.cloud_identities`, the identity name
    /// it gets, or `None` for none: a choice made before is then removed.
    pub cloud_identities: BTreeMap<String, Option<String>>,
    /// The choices the admin was shown: each entry the source had an identity
    /// for, and its name. An install is refused when one of
    /// `cloud_identities` has another choice now
    /// ([`LibraryStoreError::IdentityChoiceMoved`]).
    pub shown_cloud_identities: BTreeMap<String, String>,
}

impl InstallGives {
    /// Refused when an entry this install names has another choice in
    /// `chosen` than the admin was shown.
    pub fn check_shown(&self, chosen: &BTreeMap<String, String>) -> Result<(), LibraryStoreError> {
        for request in self.cloud_identities.keys() {
            let now = chosen.get(request);
            if now != self.shown_cloud_identities.get(request) {
                return Err(LibraryStoreError::IdentityChoiceMoved {
                    request: request.clone(),
                    now: now.cloned(),
                });
            }
        }
        Ok(())
    }
}

/// What an org's trust in a library source is keyed by: the source without
/// its `@<commit>` (ADR-0076 §9), so an upgrade from the same source keeps
/// it.
pub fn trust_key(source: &str) -> &str {
    match source.rsplit_once('@') {
        Some((path, commit)) if !commit.contains('/') => path,
        _ => source,
    }
}

/// What two trust keys are compared by: [`trust_key`] with its host, owner
/// and repository folded to ASCII lower case, as GitHub and Forgejo name a
/// repository; the file path keeps its case (flow audit 0.14.0 L40). Every
/// check that a source is trusted compares these, and the store holds one
/// trust per key and grant.
pub fn trust_match_key(source: &str) -> String {
    source_repo_folded(trust_key(source))
}

/// The repository a source names, as records are compared by it: the
/// `<host>/<owner>/<repo>/` of its [`trust_match_key`], whatever the file.
/// The whole key for a source that names no file.
pub fn repository_match_key(source: &str) -> String {
    let key = trust_match_key(source);
    match key.match_indices('/').nth(2) {
        Some((end, _)) => key[..=end].to_string(),
        None => key,
    }
}

/// `s` with its first three `/`-separated segments (a source's host, owner
/// and repository) folded to ASCII lower case, and the rest as it is.
pub fn source_repo_folded(s: &str) -> String {
    let mut slashes = 0;
    s.chars()
        .map(|c| {
            let c = if slashes < 3 {
                c.to_ascii_lowercase()
            } else {
                c
            };
            if c == '/' {
                slashes += 1;
            }
            c
        })
        .collect()
}

/// The commit a pinned source names: what follows its last `@`, or `""`
/// when it has none.
pub fn pinned_commit(source: &str) -> &str {
    match source.rsplit_once('@') {
        Some((_, commit)) if !commit.contains('/') => commit,
        _ => "",
    }
}

/// `source` pinned to `commit` in place of the commit it names: the same
/// file at another commit. `source` itself when `commit` is empty.
pub fn pinned_at(source: &str, commit: &str) -> String {
    if commit.is_empty() {
        source.to_string()
    } else {
        format!("{}@{commit}", trust_key(source))
    }
}

/// How a person reads a fetch: `main → 1a2b3c4`, the ref and the first 7
/// characters of the commit it resolved to; the commit alone when no ref was
/// asked for, or the ref was that commit or a prefix of it of 7 or more hex
/// characters.
pub fn fetched_as(requested_ref: Option<&str>, commit: &str) -> String {
    let short: String = commit.chars().take(7).collect();
    match requested_ref {
        Some(r) if !r.is_empty() && !names_commit(r, commit) => format!("{r} → {short}"),
        _ => short,
    }
}

/// Whether `git_ref` is `commit`, or a prefix of it of 7 or more lowercase
/// hex characters.
fn names_commit(git_ref: &str, commit: &str) -> bool {
    git_ref.len() >= 7
        && git_ref
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && commit.starts_with(git_ref)
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LibraryStoreError {
    /// No such version in the org (for an install or a yank).
    #[error("no version {0} has been fetched in this org")]
    UnknownVersion(String),
    /// The installation is not the one the caller expected to replace.
    #[error("the installation changed since it was read")]
    Conflict,
    #[error("invalid: {0}")]
    Invalid(String),
    /// The org trusts the version's source with other grants than the
    /// install names in `carry_grants`; these are the grants it holds now.
    #[error("the org trusts the source with other grants than the install names")]
    CarriedGrants(BTreeSet<TrustGrant>),
    /// The source has another cloud identity chosen for `request` than the
    /// admin who installs was shown; `now` is the one it has, if any.
    #[error("the cloud identity chosen for `{request}` changed since it was read")]
    IdentityChoiceMoved {
        request: String,
        now: Option<String>,
    },
    /// A grant or a choice names a repository no version of the file was
    /// fetched from.
    #[error("no version of `{library}` was fetched from repository id {id}")]
    RepositoryNotFetched { library: String, id: u64 },
    /// A grant or a choice names no repository, and the file is installed from
    /// more than one; these are their ids.
    #[error("`{library}` is installed from more than one repository")]
    RepositoryUnclear {
        library: String,
        ids: BTreeSet<Option<u64>>,
    },
    #[error("library store: {0}")]
    Store(String),
}

#[async_trait]
pub trait LibraryStore: Send + Sync {
    /// Stores a version, or returns the one already stored at
    /// `(org, content_hash)`: the content is the same, and the first fetch's
    /// record is kept, except that a fetch from the same file
    /// ([`trust_key`] of `source`) in the same repository (`repository_id`)
    /// replaces `requested_ref` and `resolved_commit` with its own. An
    /// installation keeps the ones it copied.
    ///
    /// A stored version with no `repository_id` that is not installed takes
    /// the fetch's id too: the same file, read from that repository. It then
    /// has only what that repository was given. While it is installed its
    /// record stays, so a fetch never takes a grant from an installation.
    async fn put_version(&self, v: &LibraryVersion) -> Result<LibraryVersion, LibraryStoreError>;

    async fn version(
        &self,
        org: &str,
        content_hash: &str,
    ) -> Result<Option<LibraryVersion>, LibraryStoreError>;

    /// Records `repository`'s id on what `org` holds for the repository
    /// `source` names, whatever the file, that has no id yet: versions,
    /// grants and identity choices. A fetch calls it before it stores what
    /// it read, so what an admin gave before ids were kept stays given.
    ///
    /// A record written before the repository was created
    /// ([`RepositoryRead::existed_at`]) was about another one, and keeps no
    /// id, as does every record when the forge did not say when that was.
    /// When a record names another id already, nothing is recorded: the ones
    /// with none cannot be told apart. How many got the id.
    async fn adopt_repository(
        &self,
        org: &str,
        source: &str,
        repository: &RepositoryRead,
    ) -> Result<u64, LibraryStoreError>;

    /// The repositories `org`'s versions, grants and identity choices name
    /// for the repository of `source`, one per record.
    async fn stored_repositories(
        &self,
        org: &str,
        source: &str,
    ) -> Result<Vec<StoredRepository>, LibraryStoreError>;

    /// What `org` gives each of the versions `content_hashes`, by hash, read
    /// at one moment; a version the org has not stored is absent. Every check
    /// that a Step's library may have something asks here.
    async fn held_by_versions(
        &self,
        org: &str,
        content_hashes: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, VersionHolds>, LibraryStoreError>;

    /// [`held_by_versions`](Self::held_by_versions) of one version; nothing
    /// when it is not stored.
    async fn held_by_version(
        &self,
        org: &str,
        content_hash: &str,
    ) -> Result<VersionHolds, LibraryStoreError> {
        let hash = content_hash.to_string();
        Ok(self
            .held_by_versions(org, &BTreeSet::from([hash.clone()]))
            .await?
            .remove(&hash)
            .unwrap_or_default())
    }

    /// Installs a stored version under `new.name`, if the current
    /// installation is what `replaces` says.
    async fn install(
        &self,
        new: &NewInstallation,
        replaces: &Replaces,
    ) -> Result<LibraryInstallation, LibraryStoreError>;

    /// [`install`](Self::install), refused with
    /// [`LibraryStoreError::CarriedGrants`] unless the org trusts the
    /// version's source ([`trust_key`]) with exactly `carry_grants`: trust is
    /// kept per source, so the new version gets those grants. A store reads
    /// the grants in the install's own transaction, and a trust or untrust
    /// of the source waits for it to commit, so a grant made at the same time
    /// never reaches the new version unacknowledged. This default reads and
    /// then installs, not atomically; the stores override it.
    ///
    /// `gives` is written in the same transaction: the grants it adds and the
    /// cloud identities it chooses, each recorded with the installation's
    /// `installed_by`, `installed_at` and `step_up_ref`. It is refused with
    /// [`LibraryStoreError::IdentityChoiceMoved`] when a choice it replaces
    /// is not the one shown, read in the same transaction. This default gives
    /// nothing, and refuses to when asked.
    async fn install_giving(
        &self,
        new: &NewInstallation,
        replaces: &Replaces,
        carry_grants: &BTreeSet<TrustGrant>,
        gives: &InstallGives,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        if gives != &InstallGives::default() {
            return Err(LibraryStoreError::Store(
                "this library store cannot give permissions with an install".into(),
            ));
        }
        let held = self
            .held_by_version(&new.org, &new.content_hash)
            .await?
            .grants;
        if &held != carry_grants {
            return Err(LibraryStoreError::CarriedGrants(held));
        }
        self.install(new, replaces).await
    }

    /// [`install_giving`](Self::install_giving) that adds nothing to what
    /// the source holds.
    async fn install_carrying(
        &self,
        new: &NewInstallation,
        replaces: &Replaces,
        carry_grants: &BTreeSet<TrustGrant>,
    ) -> Result<LibraryInstallation, LibraryStoreError> {
        self.install_giving(new, replaces, carry_grants, &InstallGives::default())
            .await
    }

    /// The identities `org` chose for the entries of the library at `source`
    /// ([`trust_match_key`]), by entry name, whichever repository each was
    /// chosen for: what a Step gets is [`held_by_versions`](Self::held_by_versions).
    /// A store that keeps none has none.
    async fn identity_choices(
        &self,
        _org: &str,
        _source: &str,
    ) -> Result<BTreeMap<String, LibraryIdentityChoice>, LibraryStoreError> {
        Ok(BTreeMap::new())
    }

    /// Chooses an identity for one entry, replacing the choice before it.
    /// Choosing the same identity again for the same repository keeps the
    /// first record and returns it. The repository is
    /// [`repository_given_to`]'s for the choice's `repository_id`, found under
    /// the lock [`adopt_repository`](Self::adopt_repository) takes, so the
    /// choice has the id its library's versions have.
    async fn choose_identity(
        &self,
        _choice: &LibraryIdentityChoice,
    ) -> Result<LibraryIdentityChoice, LibraryStoreError> {
        Err(LibraryStoreError::Store(
            "this library store does not keep cloud identity choices".into(),
        ))
    }

    /// Removes the choice for one entry; the removed one, or `None`.
    async fn clear_identity(
        &self,
        _org: &str,
        _source: &str,
        _request: &str,
    ) -> Result<Option<LibraryIdentityChoice>, LibraryStoreError> {
        Ok(None)
    }

    async fn installation(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError>;

    /// The installation in `org` with this id, or `None`: an id of another
    /// org's installation is not found here.
    async fn installation_by_id(
        &self,
        org: &str,
        id: &str,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError> {
        Ok(self
            .installations(org)
            .await?
            .into_iter()
            .find(|i| i.id == id))
    }

    /// The org's installations by name (bytewise).
    async fn installations(&self, org: &str)
        -> Result<Vec<LibraryInstallation>, LibraryStoreError>;

    /// What the compiler resolves `lib:` against in `org`: each library
    /// name with its installed content, its source and the cloud identities
    /// the org chose for its entries.
    async fn installed_for_compile(
        &self,
        org: &str,
    ) -> Result<BTreeMap<String, InstalledLibrary>, LibraryStoreError>;

    /// Removes the installation with this id; the removed one, or `None`.
    /// By id, so a remove never takes an installation made under the same
    /// name after the caller looked. Its version stays stored, so Runs that
    /// used it still show what they ran. `record` is written with the
    /// removal, naming the library.
    async fn remove(
        &self,
        org: &str,
        id: &str,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<LibraryInstallation>, LibraryStoreError>;

    /// Yanks a stored version. Yanking a yanked version keeps the first
    /// yank, returns it and writes no `record`; a first yank writes it in
    /// the same transaction.
    async fn yank(
        &self,
        yank: &LibraryYank,
        record: Option<&ChangeRecord>,
    ) -> Result<LibraryYank, LibraryStoreError>;

    /// Lifts a yank; the lifted one, or `None`.
    async fn unyank(
        &self,
        org: &str,
        content_hash: &str,
    ) -> Result<Option<LibraryYank>, LibraryStoreError>;

    /// The org's yanks, newest first.
    async fn yanks(&self, org: &str) -> Result<Vec<LibraryYank>, LibraryStoreError>;

    /// The yanks in `org` among `content_hashes`.
    async fn yanked(
        &self,
        org: &str,
        content_hashes: &[String],
    ) -> Result<Vec<LibraryYank>, LibraryStoreError>;

    /// Deletes the org's fetched versions that were never installed, except
    /// the `keep` most recently fetched and `except` (the one a fetch just
    /// stored). A version that was installed once, or is yanked, stays: a
    /// Run may have used it. Returns how many were deleted.
    async fn prune_never_installed(
        &self,
        org: &str,
        keep: usize,
        except: &str,
    ) -> Result<u64, LibraryStoreError>;

    /// The sources the org trusts, each with what it grants (ADR-0076 §9,
    /// ADR-0018 amendment of 2026-11-12), by source then grant. A store that
    /// keeps none trusts none, which only ever refuses more.
    async fn trusted_sources(&self, _org: &str) -> Result<Vec<TrustedSource>, LibraryStoreError> {
        Ok(Vec::new())
    }

    /// Trusts a source ([`trust_key`] form) with `t.grant`. Trusting a
    /// source already trusted with that grant for the same repository keeps
    /// the first record and returns it; for another one the grant moves to it:
    /// a source name holds each grant once. The repository is found from
    /// `t.repository_id` as [`choose_identity`](Self::choose_identity) does.
    async fn trust_source(&self, _t: &TrustedSource) -> Result<TrustedSource, LibraryStoreError> {
        Err(LibraryStoreError::Store(
            "this library store does not keep trusted sources".into(),
        ))
    }

    /// Stops trusting a source with each of `grants`, all in one
    /// transaction; the trusts removed, none when it held none of them. Its
    /// other grants stay. `record` is written once, naming the grants
    /// removed, when there are any.
    async fn untrust_source(
        &self,
        _org: &str,
        _source: &str,
        _grants: &[TrustGrant],
        _record: Option<&ChangeRecord>,
    ) -> Result<Vec<TrustedSource>, LibraryStoreError> {
        Ok(Vec::new())
    }
}

/// An untrust's event as its store writes it: `record` with the grants it
/// removed.
pub fn untrust_record(record: &ChangeRecord, removed: &[TrustedSource]) -> ChangeRecord {
    let grants: Vec<&str> = removed.iter().map(|t| t.grant.as_str()).collect();
    record.noting("grants_removed", grants.into())
}

/// The `lib:` content hashes in an `origin` chain.
pub fn library_hashes(origin: &[OriginEntry]) -> impl Iterator<Item = &str> {
    origin
        .iter()
        .filter(|o| o.kind == OriginKind::Library)
        .map(|o| o.content_hash.as_str())
}

/// The refusal for each yanked version an `origin` chain uses (ADR-0076 §6),
/// naming the library, the version and the admin's reason. Empty when none
/// is yanked. `what` names the refused thing ("step `deploy/helm`").
pub fn yank_refusals(what: &str, origin: &[OriginEntry], yanks: &[LibraryYank]) -> Vec<String> {
    let mut out = Vec::new();
    for link in origin.iter().filter(|o| o.kind == OriginKind::Library) {
        if let Some(y) = yanks.iter().find(|y| y.content_hash == link.content_hash) {
            let msg = yank_message(what, &link.name, &y.content_hash, &y.reason);
            if !out.contains(&msg) {
                out.push(msg);
            }
        }
    }
    out
}

/// One yank refusal.
pub fn yank_message(what: &str, library: &str, content_hash: &str, reason: &str) -> String {
    let short = content_hash.get(..12).unwrap_or(content_hash);
    format!("{what} uses `lib:{library}` version {short}, which an org admin yanked: {reason}")
}

/// SHA-256 of `content`, lowercase hex: a LibraryVersion's key, and what the
/// compiler records in `origin`.
pub fn content_hash(content: &str) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(content.as_bytes()) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(kind: OriginKind, name: &str, hash: &str) -> OriginEntry {
        OriginEntry {
            kind,
            name: name.into(),
            source: None,
            content_hash: hash.into(),
        }
    }

    fn yank(hash: &str, reason: &str) -> LibraryYank {
        LibraryYank {
            org: "acme".into(),
            content_hash: hash.into(),
            reason: reason.into(),
            yanked_by: "user:amy".into(),
            yanked_at: 1,
        }
    }

    #[test]
    fn a_fetch_reads_as_its_ref_and_short_commit() {
        let c = "1a2b3c4d5e6f".repeat(3) + "7a8b";
        assert_eq!(fetched_as(Some("main"), &c), "main → 1a2b3c4");
        assert_eq!(fetched_as(None, &c), "1a2b3c4");
        assert_eq!(fetched_as(Some(&c), &c), "1a2b3c4", "a commit as the ref");
        assert_eq!(
            fetched_as(Some("1a2b3c4d"), &c),
            "1a2b3c4",
            "a short commit"
        );
        assert_eq!(fetched_as(Some("1a2b3c"), &c), "1a2b3c → 1a2b3c4");
        assert_eq!(
            pinned_commit(&format!("github.com/acme/libs//deploy.yaml@{c}")),
            c
        );
        assert_eq!(pinned_commit("github.com/acme/libs//deploy.yaml"), "");
        assert_eq!(
            pinned_at(&format!("github.com/acme/libs//deploy.yaml@{c}"), "9f8e7d6"),
            "github.com/acme/libs//deploy.yaml@9f8e7d6"
        );
        assert_eq!(
            pinned_at("github.com/acme/libs//deploy.yaml@9f8e7d6", ""),
            "github.com/acme/libs//deploy.yaml@9f8e7d6"
        );
    }

    #[test]
    fn a_yanked_library_anywhere_in_the_chain_is_refused_with_the_reason() {
        let origin = [
            link(OriginKind::Library, "acme/outer", &"a".repeat(64)),
            link(OriginKind::Library, "acme/inner", &"b".repeat(64)),
        ];
        let refusals = yank_refusals(
            "step `ship/helm`",
            &origin,
            &[yank(&"b".repeat(64), "pins a vulnerable image")],
        );
        assert_eq!(
            refusals,
            vec![
                "step `ship/helm` uses `lib:acme/inner` version bbbbbbbbbbbb, which an org admin \
                 yanked: pins a vulnerable image"
                    .to_string()
            ]
        );
    }

    #[test]
    fn a_file_link_with_a_yanked_hash_is_not_a_library() {
        // A yank names an installed version; a `file:` link with the same
        // bytes is the repository's own copy (ADR-0076 §3).
        let origin = [link(
            OriginKind::File,
            ".scarab/lib/x.yaml",
            &"a".repeat(64),
        )];
        assert!(yank_refusals("step `x`", &origin, &[yank(&"a".repeat(64), "r")]).is_empty());
    }

    /// Kills: a grant given by hand to a source two repositories have files
    /// installed from, bound to either without a word; and one bound to the
    /// newest fetch while another repository's version is installed.
    #[test]
    fn a_grant_goes_to_the_installed_versions_repository() {
        let version = |id, installed, fetched_at| StoredRepository {
            repository_id: id,
            held: installed,
            version: Some(StoredVersion {
                installed,
                fetched_at,
            }),
        };
        let record = |id| StoredRepository {
            repository_id: id,
            held: true,
            version: None,
        };
        assert_eq!(repository_of_source(&[]), Ok(None));
        assert_eq!(repository_of_source(&[record(Some(7))]), Ok(Some(7)));
        assert_eq!(
            repository_of_source(&[version(Some(7), true, 1), version(Some(9), false, 2)]),
            Ok(Some(7))
        );
        assert_eq!(
            repository_of_source(&[version(Some(7), false, 1), version(Some(9), false, 2)]),
            Ok(Some(9))
        );
        assert_eq!(
            repository_of_source(&[version(None, true, 1), version(Some(9), true, 2)]),
            Err(BTreeSet::from([None, Some(9)]))
        );
    }

    #[test]
    fn records_are_kept_per_repository_whatever_the_file() {
        for source in [
            "github.com/Acme/Libs//ci/git.yaml@0123abcd",
            "github.com/acme/libs//other.yaml",
        ] {
            assert_eq!(repository_match_key(source), "github.com/acme/libs/");
        }
        assert_ne!(
            repository_match_key("github.com/acme/libs2//git.yaml"),
            "github.com/acme/libs/"
        );
    }

    #[test]
    fn trust_is_keyed_by_the_source_without_its_commit() {
        assert_eq!(
            trust_key("github.com/acme/libs//ci/git.yaml@0123abcd"),
            "github.com/acme/libs//ci/git.yaml"
        );
        assert_eq!(
            trust_key("github.com/acme/libs//git.yaml"),
            "github.com/acme/libs//git.yaml"
        );
    }
}
