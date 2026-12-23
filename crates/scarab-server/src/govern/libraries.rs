//! Org-installed libraries (ADR-0076 §4, §6, §9): reading a library's
//! source (anonymously, or through a forge connection of the installing
//! org), whether it compiles as a library, which Runs a yank reaches, and
//! the yank refusals admission, launch and gate release apply. The API is
//! `api::libraries`.

use std::collections::{BTreeMap, BTreeSet};

use scarab_engine::DbError;
use scarab_policy::library::{LibraryStore, LibraryStoreError, TrustGrant, VersionHolds};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::base::error::ApiError;
use crate::base::forge::connections_config::connection_adapter;
use crate::base::forge::logged_words;
use crate::base::library_fetch::{
    anonymous_commit_url, anonymous_repository_url, anonymous_url, commit_from_list,
    is_full_commit, ref_error, AnonymousFetcher, KnownForges, LibrarySource,
};

// ---------------------------------------------------------------------------
// DTOs
// ---------------------------------------------------------------------------

/// A Run in progress that uses a library version.
#[derive(Debug, Serialize, ToSchema)]
pub struct YankImpactRunDto {
    pub id: String,
    pub project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_number: Option<i64>,
    pub status: String,
    /// The Run's Steps inlined from the version.
    pub steps: Vec<String>,
    /// Of those, the ones running now.
    pub running_steps: Vec<String>,
}

/// What a yank of one version would stop in its org: the Runs in progress
/// that use it.
#[derive(Debug, Serialize, ToSchema)]
pub struct YankImpactDto {
    pub content_hash: String,
    pub runs: Vec<YankImpactRunDto>,
    /// How many of the Runs' Steps from the version are running now.
    pub running_steps: usize,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A [`LibraryStoreError`] as the API answers it.
impl From<LibraryStoreError> for ApiError {
    fn from(e: LibraryStoreError) -> Self {
        match e {
            LibraryStoreError::UnknownVersion(h) => ApiError::BadRequest(format!(
                "version {h} has not been fetched into this org; fetch it first"
            )),
            LibraryStoreError::Conflict => ApiError::Conflict(
                "the installation changed since you read it; fetch again to see the current diff"
                    .into(),
            ),
            LibraryStoreError::Invalid(m) => ApiError::BadRequest(m),
            e @ LibraryStoreError::CarriedGrants(_) => ApiError::BadRequest(e.to_string()),
            LibraryStoreError::IdentityChoiceMoved { request, now } => {
                let now = match now {
                    Some(identity) => format!("`{identity}` is chosen now"),
                    None => "none is chosen now".to_string(),
                };
                ApiError::Conflict(format!(
                    "the cloud identity for `{request}` is not the one named in \
                     `shown_cloud_identities`: {now}; fetch again and review it"
                ))
            }
            LibraryStoreError::RepositoryNotFetched { library, id } => ApiError::Conflict(format!(
                "no version of `{library}` was fetched from repository id {id}; fetch the \
                 library again"
            )),
            LibraryStoreError::RepositoryUnclear { library, ids } => {
                let ids: Vec<String> = ids
                    .into_iter()
                    .map(|id| id.map_or("no recorded id".to_string(), |id| id.to_string()))
                    .collect();
                ApiError::Conflict(format!(
                    "`{library}` is installed from more than one repository ({}); name the one \
                     you mean with `repository_id`",
                    ids.join(", ")
                ))
            }
            LibraryStoreError::Store(m) => ApiError::Db(DbError::Other(m)),
        }
    }
}

/// What an org gives the libraries a Run's Steps come from, read once: by the
/// content hash of the version that wrote each Step.
#[derive(Default)]
pub(crate) struct LibrariesHeld(BTreeMap<String, VersionHolds>);

impl LibrariesHeld {
    /// Read for `steps`: one query, none when no Step is from an installed
    /// library. With no library store, nothing is given.
    pub(crate) async fn of_steps<'a>(
        libraries: Option<&dyn LibraryStore>,
        org: &str,
        steps: impl Iterator<Item = &'a scarab_pipeline::StepSpec>,
    ) -> Result<Self, String> {
        let hashes: BTreeSet<String> = steps
            .filter_map(written_by)
            .map(|link| link.content_hash.clone())
            .collect();
        match libraries {
            Some(l) if !hashes.is_empty() => l
                .held_by_versions(org, &hashes)
                .await
                .map(Self)
                .map_err(|e| format!("library store: {e}")),
            _ => Ok(Self::default()),
        }
    }

    /// What the version that wrote `step` holds; `None` for a Step no
    /// installed library wrote, and for a version the org has not stored.
    pub(crate) fn step(&self, step: &scarab_pipeline::StepSpec) -> Option<&VersionHolds> {
        self.0.get(&written_by(step)?.content_hash)
    }

    /// The content hash of the version that wrote `step`, when it holds
    /// `grant`.
    pub(crate) fn trusted(
        &self,
        step: &scarab_pipeline::StepSpec,
        grant: TrustGrant,
    ) -> Option<String> {
        self.step(step)
            .filter(|held| held.grants.contains(&grant))
            .and_then(|_| written_by(step))
            .map(|link| link.content_hash.clone())
    }
}

/// The installed library `step` was written in: the last link of its
/// `origin`. A library that invokes another passes on nothing of its own.
/// `None` for a Step of the Pipeline file or of a `file:` library, which is
/// the repository's own code.
fn written_by(step: &scarab_pipeline::StepSpec) -> Option<&scarab_pipeline::OriginEntry> {
    step.origin
        .last()
        .filter(|link| link.kind == scarab_pipeline::OriginKind::Library)
}

/// Where a library's source is read from: through a forge connection of
/// the installing org, or anonymously from a public forge.
#[derive(Clone, Copy)]
pub(crate) struct LibrarySources<'a> {
    connections: Option<&'a dyn scarab_forge::ForgeConnectionStore>,
    forge: Option<&'a std::sync::Arc<dyn scarab_forge::ForgePort>>,
    forge_adapters: Option<&'a dyn scarab_forge::ForgeAdapters>,
    fetcher: Option<&'a dyn AnonymousFetcher>,
}

impl<'a> LibrarySources<'a> {
    /// The forge connections, the forge ports (`forge` is the fallback when
    /// no `forge_adapters` factory is wired) and the anonymous fetcher.
    pub(crate) fn new(
        connections: Option<&'a dyn scarab_forge::ForgeConnectionStore>,
        forge: Option<&'a std::sync::Arc<dyn scarab_forge::ForgePort>>,
        forge_adapters: Option<&'a dyn scarab_forge::ForgeAdapters>,
        fetcher: Option<&'a dyn AnonymousFetcher>,
    ) -> Self {
        Self {
            connections,
            forge,
            forge_adapters,
            fetcher,
        }
    }
}

/// The forges an anonymous fetch may reach: github.com and every Forgejo
/// connection's https base URL.
async fn known_forges(sources: &LibrarySources<'_>) -> Result<KnownForges, ApiError> {
    let mut known = KnownForges::default();
    if let Some(connections) = sources.connections {
        for c in connections
            .list_connections()
            .await
            .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?
        {
            if c.kind == scarab_forge::ForgeKind::Forgejo {
                known.forgejo_bases.push(c.base_url);
            }
        }
    }
    Ok(known)
}

/// The web host a connection serves: `api.github.com` serves `github.com`;
/// otherwise the base URL's host.
fn connection_web_host(conn: &scarab_forge::ForgeConnection) -> Option<String> {
    let host = reqwest::Url::parse(&conn.base_url)
        .ok()?
        .host_str()?
        .to_ascii_lowercase();
    Some(if host == "api.github.com" {
        "github.com".to_string()
    } else {
        host
    })
}

/// Why an anonymous read did not work: refused (a host Scarab does not
/// read from, an address that is not public) or failed.
struct AnonError {
    kind: AnonKind,
    message: String,
}

/// What an [`AnonError`] answers when nothing else is tried: a refusal
/// (403), a failed read (400), no anonymous fetcher here (409), or the
/// connection list not read (500).
enum AnonKind {
    Denied,
    Failed,
    Unconfigured,
    Store,
}

impl AnonError {
    fn new(kind: AnonKind, message: impl Into<String>) -> Self {
        AnonError {
            kind,
            message: message.into(),
        }
    }

    fn into_api(self) -> ApiError {
        match self.kind {
            AnonKind::Denied => ApiError::Denied(self.message),
            AnonKind::Failed => ApiError::BadRequest(self.message),
            AnonKind::Unconfigured => ApiError::Conflict(self.message),
            AnonKind::Store => ApiError::Db(DbError::Other(self.message)),
        }
    }
}

/// The forges an anonymous fetch may reach, as an [`AnonError`] on failure.
async fn anonymous_forges(sources: &LibrarySources<'_>) -> Result<KnownForges, AnonError> {
    known_forges(sources)
        .await
        .map_err(|_| AnonError::new(AnonKind::Store, "the forge connections could not be listed"))
}

/// What to do when api.github.com refused to say which commit a ref names.
const INSTEAD_OF_A_REF: &str = "give a full commit id as the ref, or, for one of the org's own \
                                repositories, pick a connection of the org";
/// What to do when it refused to say which repository a name is.
const INSTEAD_OF_AN_ID: &str = "try again when the limit resets, within an hour, or, for one of \
                                the org's own repositories, pick a connection of the org";

/// `message` with what to do, `instead`, when api.github.com refused an
/// anonymous request: it allows 60 an hour from one address.
fn github_limit_hint(url: &str, message: String, instead: &str) -> String {
    if url.starts_with("https://api.github.com/")
        && (message.contains(" 403") || message.contains(" 429"))
    {
        format!(
            "{message} (api.github.com allows 60 requests an hour without credentials: {instead})"
        )
    } else {
        message
    }
}

/// Reads `url` with the anonymous fetcher. `instead` is what to do when
/// api.github.com's limit is reached.
async fn anonymous_get(
    sources: &LibrarySources<'_>,
    url: &str,
    instead: &str,
) -> Result<Vec<u8>, AnonError> {
    let fetcher = sources.fetcher.ok_or_else(|| {
        AnonError::new(
            AnonKind::Unconfigured,
            "anonymous library fetches are not configured on this Scarab; pick a connection",
        )
    })?;
    fetcher.get(url).await.map_err(|e| match e {
        crate::base::library_fetch::FetchError::Refused(message) => {
            AnonError::new(AnonKind::Denied, message)
        }
        crate::base::library_fetch::FetchError::Failed(message) => {
            AnonError::new(AnonKind::Failed, github_limit_hint(url, message, instead))
        }
    })
}

/// Reads `src` without credentials.
async fn read_anonymously(
    sources: &LibrarySources<'_>,
    src: &LibrarySource,
) -> Result<Vec<u8>, AnonError> {
    let known = anonymous_forges(sources).await?;
    let url =
        anonymous_url(src, &known).map_err(|message| AnonError::new(AnonKind::Denied, message))?;
    anonymous_get(sources, &url, INSTEAD_OF_A_REF).await
}

/// The commit `git_ref` points to in `src`'s repository, asked without
/// credentials.
async fn resolve_anonymously(
    sources: &LibrarySources<'_>,
    src: &LibrarySource,
    git_ref: &str,
) -> Result<String, AnonError> {
    let known = anonymous_forges(sources).await?;
    let url = anonymous_commit_url(src, git_ref, &known)
        .map_err(|message| AnonError::new(AnonKind::Denied, message))?;
    let body = anonymous_get(sources, &url, INSTEAD_OF_A_REF).await?;
    commit_from_list(&body, git_ref).map_err(|message| AnonError::new(AnonKind::Failed, message))
}

/// The connection `id` as a forge adapter, once the org rule (git-bug
/// 19b0a45) allows it to read `src` for `org`: a private source is read
/// only through a connection of the installing org, and only from that
/// org's own repositories. A connection that does not exist and one of
/// another org answer the same, so the ids of other orgs' connections
/// cannot be probed from here.
async fn org_connection_forge(
    sources: &LibrarySources<'_>,
    org: &str,
    src: &LibrarySource,
    id: &str,
) -> Result<std::sync::Arc<dyn scarab_forge::ForgePort>, ApiError> {
    let not_ours = || {
        ApiError::Denied(format!(
            "connection `{id}` does not belong to org `{org}`, so `{}/{}` cannot be \
             read through it for `{org}`; install it from a public source, or through \
             a connection of `{org}`",
            src.owner, src.repo
        ))
    };
    let connections = sources.connections.ok_or_else(not_ours)?;
    let conn = connections
        .get_connection(id)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?
        .filter(|c| c.org.as_deref() == Some(org))
        .ok_or_else(not_ours)?;
    if connection_web_host(&conn).as_deref() != Some(src.host.as_str()) {
        return Err(ApiError::BadRequest(format!(
            "connection `{id}` serves {}, not {}",
            connection_web_host(&conn).unwrap_or_default(),
            src.host
        )));
    }
    // A connection of the org reaches what its credential reaches; it
    // reads for the org only the org's own repositories.
    if src.owner != org {
        return Err(ApiError::Denied(format!(
            "`{}/{}` is not owned by org `{org}`; a connection of `{org}` reads only \
             `{org}`'s repositories, so install it from a public source",
            src.owner, src.repo
        )));
    }
    connection_adapter(sources.forge, sources.forge_adapters, &conn).await
}

/// What connection `id` could not do (`what`, `why`), then the same
/// without credentials: its answer when that worked, or both reasons. A
/// connection that cannot reach a public repository (a GitHub App not
/// installed on it) still installs from it, as it would with no connection.
fn or_anonymous<T>(
    id: &str,
    what: &str,
    why: String,
    anonymous: Result<T, AnonError>,
) -> Result<T, ApiError> {
    anonymous.map_err(|a| {
        ApiError::BadRequest(format!(
            "connection `{id}` could not read {what} ({why}), and it could not be read without \
             credentials either ({}); check the path and ref, and if the repository is private, \
             give connection `{id}` access to it",
            a.message
        ))
    })
}

impl LibrarySources<'_> {
    /// The commit `git_ref` points to now in `src`'s repository: through
    /// `connection` under the org rule, or anonymously.
    pub(crate) async fn resolve_ref(
        &self,
        org: &str,
        src: &LibrarySource,
        git_ref: &str,
        connection: Option<&str>,
    ) -> Result<String, ApiError> {
        if let Some(problem) = ref_error(git_ref) {
            return Err(ApiError::BadRequest(problem));
        }
        if is_full_commit(git_ref) {
            return Ok(git_ref.to_string());
        }
        let Some(id) = connection else {
            return resolve_anonymously(self, src, git_ref)
                .await
                .map_err(AnonError::into_api);
        };
        let forge = org_connection_forge(self, org, src, id).await?;
        let why = match forge.latest_commit(&src.repo_ref(), git_ref).await {
            Ok(c) if is_full_commit(&c.sha) => return Ok(c.sha),
            Ok(c) => format!("the forge named `{}`, not a full commit id", c.sha),
            Err(e) => logged_words(&e),
        };
        or_anonymous(
            id,
            &format!("ref `{git_ref}` of {}/{}/{}", src.host, src.owner, src.repo),
            why,
            resolve_anonymously(self, src, git_ref).await,
        )
    }

    /// Reads `src`: anonymously, or through `connection` under the org rule,
    /// and anonymously when the connection cannot read it.
    pub(crate) async fn read_source(
        &self,
        org: &str,
        src: &LibrarySource,
        connection: Option<&str>,
    ) -> Result<String, ApiError> {
        let bytes = match connection {
            None => read_anonymously(self, src)
                .await
                .map_err(AnonError::into_api)?,
            Some(id) => {
                let forge = org_connection_forge(self, org, src, id).await?;
                match forge
                    .read_file_at_ref(&src.repo_ref(), &src.commit, &src.path)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err(e) => or_anonymous(
                        id,
                        &src.to_string(),
                        logged_words(&e),
                        read_anonymously(self, src).await,
                    )?,
                }
            }
        };
        if bytes.len() > scarab_pipeline::MAX_SOURCE_BYTES {
            return Err(ApiError::Denied(format!(
                "{src} is larger than {} bytes, the limit for a fetched file",
                scarab_pipeline::MAX_SOURCE_BYTES
            )));
        }
        String::from_utf8(bytes).map_err(|_| ApiError::BadRequest(format!("{src} is not UTF-8")))
    }

    /// The repository `src` names on its forge now: asked through `connection`
    /// under the org rule, and without credentials when there is none or it
    /// cannot say. `Err` is why the forge gave no id. A renamed repository has
    /// none under its old name: the forge answers with the new one, or with a
    /// redirect to it.
    ///
    /// Ask after the file is read. When the name passes to another repository
    /// between the two, the first one's file is then stored under the second
    /// one's id, which only gives it less.
    pub(crate) async fn read_repository(
        &self,
        org: &str,
        src: &LibrarySource,
        connection: Option<&str>,
    ) -> Result<scarab_forge::RepoIdentityRead, String> {
        let mut why = String::new();
        if let Some(id) = connection {
            let read = match org_connection_forge(self, org, src, id).await {
                Ok(forge) => forge
                    .repository_identity(&src.repo_ref())
                    .await
                    .map_err(|e| logged_words(&e)),
                Err(_) => Err("it may not read this repository for the org".to_string()),
            };
            match read {
                Ok(repository) => return Ok(repository),
                Err(e) => why = format!("connection `{id}`: {e}; without credentials: "),
            }
        }
        let anonymous = async {
            let known = anonymous_forges(self).await.map_err(|e| e.message)?;
            let url = anonymous_repository_url(src, &known)?;
            let body = anonymous_get(self, &url, INSTEAD_OF_AN_ID)
                .await
                .map_err(|e| e.message)?;
            let answer: serde_json::Value = serde_json::from_slice(&body)
                .map_err(|_| "the forge's answer is not JSON".to_string())?;
            scarab_forge::repository_identity_from(&src.repo_ref(), &answer)
                .map_err(|e| logged_words(&e))
        };
        anonymous.await.map_err(|e| format!("{why}{e}"))
    }
}

/// The Runs in progress in `org` whose Steps use version `hash`: read from
/// each active Run's stored `origin`.
pub(crate) async fn yank_impact(
    db: &dyn scarab_engine::Db,
    org: &str,
    hash: &str,
) -> Result<YankImpactDto, ApiError> {
    let active = db.active_runs().await?;
    let tenants = if active.is_empty() {
        Default::default()
    } else {
        db.run_tenants(&active).await?
    };
    let mut runs = Vec::new();
    let mut running = 0;
    for run in active {
        let Some((run_org, project)) = tenants.get(&run) else {
            continue;
        };
        if run_org != org {
            continue;
        }
        let Some(ir) = db.run_ir(&run).await? else {
            continue;
        };
        let Ok(ir) = serde_json::from_value::<StoredIr>(ir) else {
            continue;
        };
        let using: Vec<String> = ir
            .steps
            .into_iter()
            .filter(|s| {
                s.origin.iter().any(|o| {
                    o.kind == scarab_pipeline::OriginKind::Library && o.content_hash == hash
                })
            })
            .map(|s| s.id)
            .collect();
        if using.is_empty() {
            continue;
        }
        let Some(status) = db.run_status(&run).await? else {
            continue;
        };
        let running_steps: Vec<String> = db
            .steps_of_run(&run)
            .await?
            .into_iter()
            .filter(|s| s.status == scarab_engine::StepStatus::Running && using.contains(&s.step.0))
            .map(|s| s.step.0)
            .collect();
        running += running_steps.len();
        runs.push(YankImpactRunDto {
            run_number: db.run_number(&run).await?,
            id: run.0,
            project: project.clone(),
            status: crate::base::run_facts::run_status_name(status).to_string(),
            steps: using,
            running_steps,
        });
    }
    runs.sort_by(|a, b| (&a.project, a.run_number).cmp(&(&b.project, b.run_number)));
    Ok(YankImpactDto {
        content_hash: hash.to_string(),
        runs,
        running_steps: running,
    })
}

// ---------------------------------------------------------------------------
// Yank: a PolicyInvariant (ADR-0076 §6, ADR-0075 §7)
// ---------------------------------------------------------------------------

/// The refusals for every yanked version that `items` (each a thing's
/// description and its `origin`) use in `org`. Asks the store only when an
/// origin has a `lib:` link. Empty when nothing is yanked.
pub async fn yank_refusals_for(
    store: &dyn LibraryStore,
    org: &str,
    items: &[(String, &[scarab_pipeline::OriginEntry])],
) -> Result<Vec<String>, LibraryStoreError> {
    let hashes: BTreeSet<String> = items
        .iter()
        .flat_map(|(_, o)| scarab_policy::library::library_hashes(o).map(str::to_string))
        .collect();
    if hashes.is_empty() {
        return Ok(Vec::new());
    }
    let hashes: Vec<String> = hashes.into_iter().collect();
    let yanks = store.yanked(org, &hashes).await?;
    if yanks.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (what, origin) in items {
        for m in scarab_policy::library::yank_refusals(what, origin, &yanks) {
            if !out.contains(&m) {
                out.push(m);
            }
        }
    }
    Ok(out)
}

/// Just the part of a stored IR the yank check reads.
#[derive(Deserialize)]
struct StoredIr {
    #[serde(default)]
    steps: Vec<StoredStep>,
}

#[derive(Deserialize)]
struct StoredStep {
    id: String,
    #[serde(default)]
    origin: Vec<StoredOrigin>,
}

/// One link of a stored `origin`, read so that a field this release does not
/// know is ignored: a Run created by a newer server still answers the yank
/// check here. The compiler's [`OriginEntry`](scarab_pipeline::OriginEntry)
/// stays strict, and an authored `origin` is refused at compile either way.
#[derive(Deserialize)]
struct StoredOrigin {
    kind: scarab_pipeline::OriginKind,
    name: String,
    #[serde(default)]
    source: Option<String>,
    content_hash: String,
}

impl From<StoredOrigin> for scarab_pipeline::OriginEntry {
    fn from(o: StoredOrigin) -> Self {
        Self {
            kind: o.kind,
            name: o.name,
            source: o.source,
            content_hash: o.content_hash,
        }
    }
}

/// The `origin` of `step` in `run`'s stored Pipeline; `None` when the Run has
/// no stored Pipeline or no such Step in it.
async fn stored_step_origin(
    db: &dyn scarab_engine::Db,
    run: &scarab_engine::RunId,
    step: &str,
) -> Result<Option<Vec<scarab_pipeline::OriginEntry>>, String> {
    let Some(ir) = db.run_ir(run).await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let ir: StoredIr = serde_json::from_value(ir)
        .map_err(|e| format!("run {}: the stored IR has no readable origin: {e}", run.0))?;
    Ok(ir
        .steps
        .into_iter()
        .find(|s| s.id == step)
        .map(|s| s.origin.into_iter().map(Into::into).collect()))
}

/// The content hash of the installed library version that wrote `step` of
/// `run`, from the stored Pipeline: the last link of its `origin`. `None` for
/// a Step no installed library wrote, and one that is not stored.
pub(crate) async fn stored_step_version(
    db: &dyn scarab_engine::Db,
    run: &scarab_engine::RunId,
    step: &str,
) -> Result<Option<String>, String> {
    let origin = stored_step_origin(db, run, step).await?;
    Ok(origin
        .and_then(|mut links| links.pop())
        .filter(|link| link.kind == scarab_pipeline::OriginKind::Library)
        .map(|link| link.content_hash))
}

/// The refusal for launching or releasing `step` of `run`, when its stored
/// `origin` uses a version yanked in the Run's org (ADR-0076 §6). Checked at
/// every launch and gate release, so a Rerun or Retry of a Run created
/// before the yank is refused too: a Rerun does not recompile, and the
/// stored IR keeps the version it ran. `Ok(None)`: not yanked, or no store
/// is wired, or the Run has no org.
///
/// This is where `step.admit` and `gate.resolve` (ADR-0075 §3) will be
/// consulted; the yank check moves inside them as a PolicyInvariant.
pub async fn stored_step_yank_refusal(
    db: &dyn scarab_engine::Db,
    store: Option<&dyn LibraryStore>,
    run: &scarab_engine::RunId,
    step: &str,
) -> Result<Option<String>, String> {
    let Some(store) = store else {
        return Ok(None);
    };
    let Some((org, _)) = db.run_tenant(run).await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    // Most orgs have no yank: answer without reading the Run's IR.
    if store
        .yanks(&org)
        .await
        .map_err(|e| format!("library store: {e}"))?
        .is_empty()
    {
        return Ok(None);
    }
    let Some(origin) = stored_step_origin(db, run, step).await? else {
        return Ok(None);
    };
    let refusals = yank_refusals_for(store, &org, &[(format!("`{step}`"), &origin)])
        .await
        .map_err(|e| format!("library store: {e}"))?;
    Ok((!refusals.is_empty()).then(|| refusals.join("; ")))
}
