//! Plugins (ADR-0072, MMP slice d1): the org-admin API for
//! PluginInstallations — fetch a manifest to review, install, uninstall, the
//! kill switch.
//!
//! What a plugin itself calls lives on the CredentialBroker's own listener
//! ([`crate::serve::broker`]), never here: this module is the public API.
//!
//! Slice d3 adds **PluginConnections** (ADR-0072 §5): per manifest connection
//! slot, an admin binds the one destination (`base_url`) and credential the
//! broker may use for it. The credential is write-only — written through to
//! the SecretProvider under a server-minted key, never readable back by any
//! endpoint — and every bind replaces destination and credential together,
//! so a destination is never re-aimed with a credential entered for another.
//!
//! **Every plugin installs the same way**, whoever published it: an org
//! admin reads its PluginManifest from a git source pinned to a commit
//! (`POST …/plugin-fetch`, which installs nothing), reviews what it asks for,
//! and installs it by image **digest** with the manifest hash they reviewed
//! (`POST …/plugins`, a step-up). The server reads the source again at
//! install and refuses when it no longer has that hash, so what runs is what
//! the admin approved. No plugin is installed or trusted by default, Scarab's
//! own Argo CD plugin included. Every route needs Administer on the Org.
//!
//! **Upgrades** (ADR-0072 §10, amended 2026-11-10) read a new manifest the same
//! way (`POST …/plugins/{name}/upgrade-fetch`, by default the recorded
//! source's file at a new commit), show what it adds, removes and keeps
//! against the installed one, and apply it (`POST …/plugins/{name}/upgrade`)
//! only if the installed manifest is still the one the admin compared
//! against. A new image digest is new code and needs a step-up, as an install
//! does, and so does a manifest that asks for more; only a same-or-narrower
//! manifest on the installed image is exempt. The server decides.
//! A manifest may name its image repository; an install or upgrade with an
//! image of another repository is refused.
//!
//! **Link slots** (`links` in the manifest, [`links`]): an admin binds each
//! to the base URL a plugin's page on the Run page may link under. An
//! upgrade that drops a slot deletes its binding.

mod dto;
pub(crate) mod links;

pub use links::{PluginLinkBindingDto, PluginLinkDto, PutPluginLinkRequest};

pub use dto::{
    BrokerJournalEntryDto, BrokerJournalPage, BrokerJournalPhaseDto, BrokerJournalQuery,
    ConnectionSlotDto, FetchPluginManifestRequest, FetchPluginUpgradeRequest,
    FetchedPluginManifestDto, FetchedPluginUpgradeDto, GateDefinitionDto, GateFieldDto,
    InstallPluginRequest, InstallationStateDto, InstalledPluginManifestDto, LinkSlotChangeDto,
    LinkSlotDto, ManifestDiffDto, ManifestDiffGroupDto, ManifestItemChangeDto, ManifestItemDto,
    PluginCapabilityDto, PluginConnectionDto, PluginInstallationDto, PluginManifestDto,
    PluginStorageDto, PluginStorageRequest, PluginUiContributionDto, PutPluginConnectionRequest,
    RequestRuleDto, RuntimeStatusDto, UninstalledPluginDto, UpgradePluginRequest,
};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_identity::Action;
use scarab_plugin::{
    validate_installation_name, AdmittedManifest, BrokerJournalFilter, ConnectionSlot, ImageToRun,
    InstallationState, ManifestDiff, PluginConnection, PluginConnectionAuthScheme,
    PluginInstallation, PluginManifest, PluginStorage, PluginStorageState, PluginStoreError,
    PluginUpgrade, RuntimeStatus, UpgradeBase, MAX_CONNECTION_BASE_URL_CHARS,
    MAX_CONNECTION_CA_PEM_BYTES, MAX_CONNECTION_CREDENTIAL_BYTES,
};

use crate::auth::authorize_scoped;
use crate::base::error::{ApiError, StrictJson};
use crate::base::library_fetch::LibrarySource;
use crate::base::orgs::rbac_scope;
use crate::plugin::admin::manifest_sha256;
use crate::plugin::policy::{admit_to_run, check_trusted_service, parse_image};
use crate::plugin::state::PluginState;
use crate::plugin::store::{plugin_connection_secret_scope, plugin_store_api_error};
use crate::step_up::GuardCtx;

use crate::api::plugin::admin::dto::{
    broker_journal_dto, connection_dto, installation_view, BROKER_JOURNAL_DEFAULT_LIMIT,
    BROKER_JOURNAL_MAX_LIMIT,
};

/// Check a manifest's endpoint registrations against this server
/// (ADR-0086 §4): every ApiOperation an endpoint operation `may` use exists
/// and is one a DelegatedCallerHandle can be given ([`ops::delegable`]).
fn check_endpoint_operations(manifest: &PluginManifest) -> Result<(), String> {
    for (name, operation) in manifest.endpoint_operations() {
        for id in &operation.may {
            let Some(op) = crate::step_up::ops::by_id(id) else {
                return Err(format!(
                    "endpoint operation `{name}` may use `{id}`, which is not an operation"
                ));
            };
            if let Err(why) = crate::step_up::ops::delegable(op) {
                return Err(format!(
                    "endpoint operation `{name}` may use `{id}`, which a plugin can never use \
                     for a caller: {why}"
                ));
            }
        }
    }
    Ok(())
}

/// A server-minted installation id: 10 random lowercase hex characters. It
/// names the ServiceAccount, so it is unguessable and never reused.
fn mint_installation_id() -> String {
    let bytes = uuid::Uuid::new_v4().into_bytes();
    bytes[..5].iter().map(|b| format!("{b:02x}")).collect()
}

/// The bound form of an admin's base URL: an absolute `http(s)` URL with a
/// host and no userinfo, query or fragment, without a trailing `/` — the
/// broker appends the matched path to it.
fn normalize_connection_base_url(raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim();
    let bad = |why: &str| {
        Err(ApiError::BadRequest(format!(
            "base_url {why}; it is `https://host[:port][/prefix]`"
        )))
    };
    if raw.chars().count() > MAX_CONNECTION_BASE_URL_CHARS {
        return bad(&format!(
            "is longer than {MAX_CONNECTION_BASE_URL_CHARS} characters"
        ));
    }
    let Ok(url) = reqwest::Url::parse(raw) else {
        return bad("is not an absolute URL");
    };
    if !matches!(url.scheme(), "http" | "https") {
        return bad("must be http or https");
    }
    if url.host_str().is_none_or(str::is_empty) {
        return bad("needs a host");
    }
    // Userinfo would be a second credential beside the bound one; a query or
    // fragment would be glued onto every request in ways nobody reads.
    if !url.username().is_empty() || url.password().is_some() {
        return bad("must not carry a user or password");
    }
    if url.query().is_some() || url.fragment().is_some() {
        return bad("must not carry a query or fragment");
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

/// A passthrough destination (ADR-0090) is `https://host[:port]` with no
/// path (flow audit 0.18.0 L17b). The plugin signs each exchange request
/// with the path its manifest rule names, so a path prefix here would make
/// the cloud see another path than the one signed; and the exchange carries
/// a certificate-signed request and answers with a cloud credential, which
/// never travels over plain http. `base_url` is already normalized.
fn check_passthrough_base_url(base_url: &str) -> Result<(), ApiError> {
    let url = reqwest::Url::parse(base_url)
        .map_err(|_| ApiError::BadRequest("base_url is not an absolute URL".into()))?;
    if url.scheme() != "https" {
        return Err(ApiError::BadRequest(
            "a passthrough connection's base_url must be https: it carries cloud credentials"
                .into(),
        ));
    }
    if url.path() != "/" {
        return Err(ApiError::BadRequest(format!(
            "a passthrough connection's base_url takes no path (`{}`): the plugin signs each \
             request with the path its exchange rule names, so give `{}` alone",
            url.path(),
            url.origin().ascii_serialization()
        )));
    }
    Ok(())
}

/// The credential as the broker will send it: a bearer token, so visible
/// ASCII with no spaces — which also keeps it from ever splitting a header.
fn check_connection_credential(raw: &str) -> Result<String, ApiError> {
    let token = raw.trim();
    if token.is_empty() {
        return Err(ApiError::BadRequest("credential is required".into()));
    }
    if token.len() > MAX_CONNECTION_CREDENTIAL_BYTES {
        return Err(ApiError::BadRequest(format!(
            "credential is longer than {MAX_CONNECTION_CREDENTIAL_BYTES} bytes"
        )));
    }
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ApiError::BadRequest(
            "a bearer credential is visible ASCII with no spaces".into(),
        ));
    }
    Ok(token.to_string())
}

/// A CA bundle an upstream client can actually be built with, for an
/// `https` destination only (a CA means nothing over plain http).
fn check_connection_ca(raw: Option<&str>, base_url: &str) -> Result<Option<String>, ApiError> {
    let Some(pem) = raw.map(str::trim).filter(|p| !p.is_empty()) else {
        return Ok(None);
    };
    if !base_url.starts_with("https://") {
        return Err(ApiError::BadRequest(
            "ca_pem applies to an https base_url only".into(),
        ));
    }
    if pem.len() > MAX_CONNECTION_CA_PEM_BYTES {
        return Err(ApiError::BadRequest(format!(
            "ca_pem is larger than {MAX_CONNECTION_CA_PEM_BYTES} bytes"
        )));
    }
    crate::plugin::broker_proxy::upstream_client(Some(pem))
        .map_err(|e| ApiError::BadRequest(format!("ca_pem: {e}")))?;
    Ok(Some(format!("{pem}\n")))
}

/// A fresh credential key: `pc-<uuid>`. Server-minted, so an admin can never
/// point a connection at another connection's secret.
fn mint_connection_credential_ref() -> String {
    format!("pc-{}", uuid::Uuid::new_v4().simple())
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn org_admin(st: &PluginState, headers: &HeaderMap, org: &str) -> Result<String, ApiError> {
    let scope = rbac_scope(org, None);
    Ok(
        authorize_scoped(st, headers, Action::Administer, Some(&scope))
            .await?
            .subject,
    )
}

fn store(st: &PluginState) -> Result<&dyn scarab_plugin::PluginStore, ApiError> {
    st.plugins.as_deref().ok_or(ApiError::NotFound)
}

/// Reads a manifest from `source` and checks it: it parses as a
/// PluginManifest, every rule of the manifest holds, and it asks only for
/// capabilities this Scarab admits. Returns the source as read, the file and
/// the manifest.
async fn read_manifest(
    st: &PluginState,
    org: &str,
    source: &str,
    connection: Option<&str>,
) -> Result<(LibrarySource, String, AdmittedManifest), ApiError> {
    let src = LibrarySource::parse_manifest(source).map_err(ApiError::BadRequest)?;
    let content =
        crate::govern::libraries::read_source(&st.library_sources(), org, &src, connection).await?;
    let manifest: PluginManifest = if src.path.ends_with(".json") {
        serde_json::from_str(&content).map_err(|e| e.to_string())
    } else {
        serde_yaml::from_str(&content).map_err(|e| e.to_string())
    }
    .map_err(|e| ApiError::BadRequest(format!("{src} is not a plugin manifest: {e}")))?;
    let manifest = AdmittedManifest::admit(manifest)
        .map_err(|e| ApiError::BadRequest(format!("{src} cannot be installed: {e}")))?;
    check_endpoint_operations(&manifest)
        .map_err(|e| ApiError::BadRequest(format!("{src} cannot be installed: {e}")))?;
    Ok((src, content, manifest))
}

/// Read a plugin's manifest from a git source pinned to a commit, check it,
/// and return what it asks for, to review before installing. Stores and
/// installs nothing. Administer on the Org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugin-fetch",
    params(("org" = String, Path, description = "org")),
    request_body = FetchPluginManifestRequest,
    summary = "Fetch a plugin manifest to review before installing",
    responses(
        (status = 200, body = FetchedPluginManifestDto),
        (status = 400, description = "a bad source, a fetch that failed, or a file that is not an admissible plugin manifest"),
        (status = 403, description = "not an org admin, a host Scarab does not fetch from, or a private repository outside the org"),
        (status = 404, description = "plugins not configured")
    )
)]
pub(crate) async fn fetch_plugin_manifest(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<FetchPluginManifestRequest>,
) -> Result<Json<FetchedPluginManifestDto>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    crate::base::orgs::refuse_reserved_org(&org, "have a plugin installed")?;
    let store = store(&st)?;
    let (src, content, manifest) =
        read_manifest(&st, &org, &body.source, body.connection.as_deref()).await?;
    let installed = store
        .installations(&org)
        .await
        .map_err(plugin_store_api_error)?
        .into_iter()
        .filter(|i| i.plugin == manifest.plugin)
        .map(|i| InstalledPluginManifestDto {
            name: i.name,
            image: i.image,
            manifest_sha256: i.manifest_sha256,
        })
        .collect();
    Ok(Json(FetchedPluginManifestDto {
        source: src.to_string(),
        content,
        manifest_sha256: manifest_sha256(&manifest),
        manifest: (&*manifest).into(),
        installed,
    }))
}

/// The org's PluginInstallations, by name. Administer on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/plugins",
    params(("org" = String, Path, description = "org")),
    summary = "List an org's plugin installations",
    responses(
        (status = 200, body = [PluginInstallationDto]),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "plugins not configured")
    )
)]
pub(crate) async fn list_plugins(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path(org): Path<String>,
) -> Result<Json<Vec<PluginInstallationDto>>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let installations = store(&st)?
        .installations(&org)
        .await
        .map_err(plugin_store_api_error)?;
    let mut out = Vec::with_capacity(installations.len());
    for installation in &installations {
        out.push(installation_view(&st, installation).await);
    }
    Ok(Json(out))
}

/// Install a plugin, pinned by image digest, with the manifest an admin
/// reviewed (`POST …/plugin-fetch`). Every plugin installs this way. Needs a
/// step-up. Administer on the Org.
///
/// Refused while `SCARAB_PLUGINS=off` (409), and when the source no longer
/// reads as the reviewed manifest (409).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugins",
    params(("org" = String, Path, description = "org")),
    request_body = InstallPluginRequest,
    summary = "Install a plugin from a reviewed manifest",
    responses(
        (status = 201, body = PluginInstallationDto),
        (status = 400, description = "invalid name, image, source, manifest, config or storage"),
        (status = 403, description = "not an org admin, no step-up, a host Scarab does not fetch from, or a private repository outside the org"),
        (status = 404, description = "plugins not configured"),
        (status = 409, description = "the name is taken or retired, plugins are off, or the manifest is not the one reviewed")
    )
)]
pub(crate) async fn install_plugin(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<InstallPluginRequest>,
) -> Result<(StatusCode, Json<PluginInstallationDto>), ApiError> {
    let approved_by = org_admin(&st, &headers, &org).await?;
    crate::base::orgs::refuse_reserved_org(&org, "have a plugin installed")?;
    let store = store(&st)?;
    if !st.plugin_policy.enabled {
        return Err(ApiError::Conflict(
            "plugins are off on this Scarab (SCARAB_PLUGINS=off); an installation could \
             never run"
                .into(),
        ));
    }
    validate_installation_name(&body.name).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let image = parse_image(&st.plugin_policy, &body.image)?;
    // The admin approves (digest, manifest): read the manifest again and
    // install it only if it is the one they reviewed.
    // Trimmed, and blank read as none, as the upgrade reads it (flow audit
    // 0.14.0 L44): the stored connection is the one the manifest was read
    // through.
    let connection = body
        .connection
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(String::from);
    let (src, _, manifest) = read_manifest(&st, &org, &body.source, connection.as_deref()).await?;
    let sha = manifest_sha256(&manifest);
    if sha != body.manifest_sha256 {
        return Err(ApiError::Conflict(format!(
            "the manifest at {} now has hash {sha}, not the {} you reviewed; fetch it again \
             and review what it asks for",
            body.source.trim(),
            body.manifest_sha256
        )));
    }
    admit_to_run(
        &st.plugin_policy,
        &manifest,
        ImageToRun::Requested(image),
        Some(&body.config),
    )?;
    let manifest = manifest.into_manifest();
    let storage = body
        .storage
        .as_ref()
        .map(PluginStorageRequest::validated)
        .transpose()?;
    crate::base::orgs::note_org(st.connections.as_deref(), &org).await?;
    let now = st.clock.now().await.0;
    let mut installation = PluginInstallation {
        id: mint_installation_id(),
        org,
        name: body.name,
        plugin: manifest.plugin.clone(),
        image: body.image,
        manifest_sha256: sha,
        manifest,
        source: Some(src.to_string()),
        source_connection: connection,
        config: body.config,
        state: InstallationState::Enabled,
        state_version: 0,
        runtime_status: RuntimeStatus::Pending,
        runtime_message: String::new(),
        probe_passed_at: None,
        approved_by,
        approved_at: now,
        killed_by: None,
        killed_at: None,
        storage,
    };
    // A 40-bit id collides about never; when it does, mint again rather
    // than fail an admin's install.
    let mut attempts = 0;
    let stored = loop {
        match store.install(&installation).await {
            Err(PluginStoreError::IdTaken) if attempts < 3 => {
                attempts += 1;
                installation.id = mint_installation_id();
            }
            other => break other.map_err(plugin_store_api_error)?,
        }
    };
    Ok((
        StatusCode::CREATED,
        Json(installation_view(&st, &stored).await),
    ))
}

/// One installation. Administer on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/plugins/{name}",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    summary = "One plugin installation",
    responses(
        (status = 200, body = PluginInstallationDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn get_plugin(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<PluginInstallationDto>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let installation = store(&st)?
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(installation_view(&st, &installation).await))
}

/// One installation, by its server-minted id: what the settings page's URL
/// carries. Administer on the Org. An id of another org's installation is
/// not found here.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/plugin-installations/{id}",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "installation id (10 hex)")
    ),
    summary = "One plugin installation, by id",
    responses(
        (status = 200, body = PluginInstallationDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no installation with this id in the org, or plugins not configured")
    )
)]
pub(crate) async fn get_plugin_by_id(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, id)): Path<(String, String)>,
) -> Result<Json<PluginInstallationDto>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let installation = store(&st)?
        .installation_by_id(&id)
        .await
        .map_err(plugin_store_api_error)?
        .filter(|i| i.org == org)
        .ok_or(ApiError::NotFound)?;
    Ok(Json(installation_view(&st, &installation).await))
}

/// Uninstall. Removes its connections (and their credentials), and retires
/// the name in this org for good. Administer on the Org.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/plugins/{name}",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    summary = "Uninstall a plugin; its name is retired",
    responses(
        (status = 200, body = UninstalledPluginDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn uninstall_plugin(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<UninstalledPluginDto>, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let now = st.clock.now().await.0;
    // Its id, for the delegated caller handles that go with it.
    let installation_id = store(&st)?
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .map(|i| i.id);
    let removed = store(&st)?
        .uninstall(&org, &name, &by, now)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    if let Some(id) = &installation_id {
        delete_delegated_caller_handles(&st, id, "uninstalled").await;
        st.frames.forget_installation(id).await;
        // Every connected app's grant for its endpoints goes with it.
        crate::api::plugin::oauth_server::revoke_installation_grants(&st, id).await;
    }
    // Its connections went with it; their credentials live in another store.
    for credential_ref in &removed.connection_credential_refs {
        delete_connection_credential(&st, credential_ref).await;
    }
    Ok(Json(UninstalledPluginDto { name }))
}

async fn set_state(
    st: &PluginState,
    headers: &HeaderMap,
    org: &str,
    name: &str,
    state: InstallationState,
) -> Result<Json<PluginInstallationDto>, ApiError> {
    let by = org_admin(st, headers, org).await?;
    let now = st.clock.now().await.0;
    let installation = store(st)?
        .set_installation_state(org, name, state, &by, now)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    if state == InstallationState::Killed {
        tracing::info!(
            org,
            installation = name,
            by,
            "plugin installation killed (ADR-0072 §10)"
        );
        delete_delegated_caller_handles(st, &installation.id, "killed").await;
    }
    Ok(Json(installation_view(&st, &installation).await))
}

/// The kill switch (ADR-0072 §10): from the next request on, nothing the
/// installation sends the broker is accepted. Administer on the Org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugins/{name}/kill",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    summary = "Kill a plugin installation at once",
    responses(
        (status = 200, body = PluginInstallationDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn kill_plugin(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<PluginInstallationDto>, ApiError> {
    set_state(&st, &headers, &org, &name, InstallationState::Killed).await
}

/// Undo a kill. Administer on the Org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugins/{name}/enable",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    summary = "Re-enable a killed plugin installation",
    responses(
        (status = 200, body = PluginInstallationDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn enable_plugin(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<PluginInstallationDto>, ApiError> {
    // A `trusted_service` plugin is re-enabled only while its publisher is
    // still listed (ADR-0086 §8).
    org_admin(&st, &headers, &org).await?;
    if let Some(current) = store(&st)?
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
    {
        check_trusted_service(&st.plugin_policy, &current.manifest, &current.image)?;
    }
    set_state(&st, &headers, &org, &name, InstallationState::Enabled).await
}

/// Delete every DelegatedCallerHandle of installation `id` (ADR-0086 §11):
/// it was killed, uninstalled, or upgraded. Best-effort:
/// PluginApi refuses a killed or uninstalled installation's calls anyway,
/// and a handle lives at most ten minutes.
async fn delete_delegated_caller_handles(st: &PluginState, id: &str, why: &str) {
    let Some(store) = st.delegated_calls.as_deref() else {
        return;
    };
    match scarab_plugin::DelegatedCallStore::delete_installation_delegated_caller_handles(store, id)
        .await
    {
        Ok(0) => {}
        Ok(n) => tracing::info!(
            installation = id,
            handles = n,
            why,
            "delegated caller handles deleted"
        ),
        Err(e) => {
            tracing::warn!(installation = id, why, error = %e, "delegated caller handles not deleted")
        }
    }
}

/// The manifest an upgrade-fetch reads: `source` as given, or the recorded
/// source's file at `commit`, with the connection to read it through.
fn upgrade_source(
    current: &PluginInstallation,
    body: &FetchPluginUpgradeRequest,
) -> Result<(String, Option<String>), ApiError> {
    let given = |c: &Option<String>| {
        c.as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(String::from)
    };
    if let Some(source) = given(&body.source) {
        // Another file or commit of the repository the recorded source is
        // in is read through the connection that one was read through, as
        // a bare commit is: a private repository stays readable.
        let connection = given(&body.connection).or_else(|| {
            let same_repository = |a: &LibrarySource, b: &LibrarySource| {
                (&a.host, &a.owner, &a.repo) == (&b.host, &b.owner, &b.repo)
            };
            let new = LibrarySource::parse_manifest(&source).ok()?;
            let recorded = LibrarySource::parse_manifest(current.source.as_deref()?).ok()?;
            same_repository(&new, &recorded)
                .then(|| current.source_connection.clone())
                .flatten()
        });
        return Ok((source, connection));
    }
    let Some(commit) = given(&body.commit) else {
        return Err(ApiError::BadRequest(
            "name the new manifest: a `source`, or a `commit` to read the recorded source at"
                .into(),
        ));
    };
    let Some(recorded) = &current.source else {
        return Err(ApiError::BadRequest(format!(
            "installation `{}` has no recorded source (it was installed before sources were \
             recorded); give the full `source` of the new manifest",
            current.name
        )));
    };
    let src = LibrarySource::parse_manifest(recorded).map_err(ApiError::BadRequest)?;
    let source = format!(
        "{}/{}/{}//{}@{commit}",
        src.host, src.owner, src.repo, src.path
    );
    let connection = given(&body.connection).or_else(|| current.source_connection.clone());
    Ok((source, connection))
}

/// Read the manifest an upgrade would install and compare it with the
/// installed one: what it adds, removes and keeps, and whether the upgrade
/// needs a step-up. Stores nothing. Administer on the Org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugins/{name}/upgrade-fetch",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    request_body = FetchPluginUpgradeRequest,
    summary = "Fetch a plugin manifest to review an upgrade against the installed one",
    responses(
        (status = 200, body = FetchedPluginUpgradeDto),
        (status = 400, description = "no source or commit, a bad source or image, a fetch that failed, a file that is not an admissible plugin manifest, another plugin's manifest, or an image the manifest does not name"),
        (status = 403, description = "not an org admin, a host Scarab does not fetch from, or a private repository outside the org"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn fetch_plugin_upgrade(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
    StrictJson(body): StrictJson<FetchPluginUpgradeRequest>,
) -> Result<Json<FetchedPluginUpgradeDto>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let store = store(&st)?;
    let current = store
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    let image = body
        .image
        .as_deref()
        .map(str::trim)
        .filter(|i| !i.is_empty());
    let image = image
        .map(|image| parse_image(&st.plugin_policy, image))
        .transpose()?;
    let (source, connection) = upgrade_source(&current, &body)?;
    let (src, content, manifest) = read_manifest(&st, &org, &source, connection.as_deref()).await?;
    same_plugin(&current, &manifest)?;
    // The trust check is made here too, so an admin learns before the
    // upgrade that this image cannot run the new manifest as
    // `trusted_service`.
    admit_to_run(
        &st.plugin_policy,
        &manifest,
        match image {
            Some(image) => ImageToRun::Requested(image),
            None => ImageToRun::Installed(&current.image),
        },
        None,
    )?;
    let sha = manifest_sha256(&manifest);
    let (diff, reasons) = upgrade_step_up(
        &current,
        &manifest,
        image.map(|image| image.as_str()),
        &src.to_string(),
        connection.as_deref(),
    );
    Ok(Json(FetchedPluginUpgradeDto {
        source: src.to_string(),
        connection,
        content,
        manifest_sha256: sha,
        manifest: (&*manifest).into(),
        current_manifest_sha256: current.manifest_sha256,
        current_image: current.image,
        diff: (&diff).into(),
        needs_step_up: !reasons.is_empty(),
        step_up_reasons: reasons,
    }))
}

/// An upgrade keeps the installation's plugin: another plugin's manifest is
/// another installation.
fn same_plugin(current: &PluginInstallation, manifest: &PluginManifest) -> Result<(), ApiError> {
    if manifest.plugin != current.plugin {
        return Err(ApiError::BadRequest(format!(
            "the manifest is plugin `{}`, but installation `{}` runs `{}`; install it as a new \
             plugin instead",
            manifest.plugin, current.name, current.plugin
        )));
    }
    Ok(())
}

/// Upgrade an installation to a new image and the manifest an admin reviewed
/// (`…/upgrade-fetch`), keeping its id, name, config, storage, state and
/// connections. A config key, connection slot or link slot the new manifest
/// does not declare is dropped (a dropped connection's credential is
/// deleted). The version replaced is recorded. Administer on the Org.
///
/// A new image digest is new code and is confirmed like an install, whatever
/// the manifest; so is a manifest that asks for more, and so is recording
/// another source or connection than the installed one has, on every path:
/// another repository or file path, or another connection. The commit is
/// not compared, so a same-or-narrower manifest on the installed image,
/// read from the recorded file at another commit through the recorded
/// connection, needs no step-up.
/// The server decides from the installed installation and the manifest it
/// reads here. Refused while `SCARAB_PLUGINS=off` (409), as an install is.
/// 409 when the installed manifest is no longer `expected_current_sha256`,
/// when the source no longer reads as `manifest_sha256`, and when another
/// upgrade landed between the server's check and its write. An upgrade to
/// the image and manifest installed replaces nothing and keeps who approved
/// the installation and its running plugin.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugins/{name}/upgrade",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    request_body = UpgradePluginRequest,
    summary = "Upgrade a plugin installation to a reviewed manifest and image",
    responses(
        (status = 200, body = PluginInstallationDto),
        (status = 400, description = "a bad image or source, another plugin's manifest, a manifest that is not admissible, or an image the manifest does not name"),
        (status = 403, description = "not an org admin, a step-up is required (a new image, a manifest that asks for more, or another repository, file or connection than the recorded one), a host Scarab does not fetch from, or a private repository outside the org"),
        (status = 404, description = "no such installation, or plugins not configured"),
        (status = 409, description = "plugins are off, the installation changed since the review, or the source no longer reads as the reviewed manifest")
    )
)]
pub(crate) async fn upgrade_plugin(
    State(st): State<PluginState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
    StrictJson(body): StrictJson<UpgradePluginRequest>,
) -> Result<Json<PluginInstallationDto>, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let store = store(&st)?;
    if !st.plugin_policy.enabled {
        return Err(ApiError::Conflict(
            "plugins are off on this Scarab (SCARAB_PLUGINS=off); an upgraded installation \
             could never run"
                .into(),
        ));
    }
    let image = parse_image(&st.plugin_policy, &body.image)?;
    let current = store
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    if current.manifest_sha256 != body.expected_current_sha256 {
        return Err(ApiError::Conflict(format!(
            "installation `{name}` now runs manifest {}, not the {} you compared against; \
             review the upgrade again",
            current.manifest_sha256, body.expected_current_sha256
        )));
    }
    let connection = body
        .connection
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty());
    let (src, _, manifest) = read_manifest(&st, &org, &body.source, connection).await?;
    let sha = manifest_sha256(&manifest);
    if sha != body.manifest_sha256 {
        return Err(ApiError::Conflict(format!(
            "the manifest at {} now has hash {sha}, not the {} you reviewed; fetch it again \
             and review what it changes",
            body.source.trim(),
            body.manifest_sha256
        )));
    }
    same_plugin(&current, &manifest)?;
    admit_to_run(
        &st.plugin_policy,
        &manifest,
        ImageToRun::Requested(image),
        None,
    )?;
    let manifest = manifest.into_manifest();
    let source = src.to_string();
    let (_, reasons) = upgrade_step_up(&current, &manifest, Some(&body.image), &source, connection);
    if !reasons.is_empty() {
        guard.require(reasons).await?;
    } else if body.image == current.image && sha == current.manifest_sha256 {
        guard.exempt("the version installed, from its recorded file: nothing is replaced");
    } else {
        guard.exempt("a same-or-narrower manifest on the installed image, from its recorded file");
    }
    let now = st.clock.now().await.0;
    // Written only over the manifest and image judged here: an upgrade that
    // landed since `current` was read is 409, never undone.
    let upgraded = store
        .upgrade_installation(
            &org,
            &name,
            &UpgradeBase::of(&current),
            &PluginUpgrade {
                image: body.image.clone(),
                manifest,
                manifest_sha256: sha,
                source,
                source_connection: connection.map(String::from),
                approved_by: by.clone(),
                approved_at: now,
                step_up_ref: guard.confirmation_id(),
            },
        )
        .await
        .map_err(|e| match e {
            PluginStoreError::Changed(_) => ApiError::Conflict(format!(
                "installation `{name}` was upgraded by someone else after this request read \
                 it; nothing was saved. Review the upgrade again"
            )),
            e => plugin_store_api_error(e),
        })?
        .ok_or(ApiError::NotFound)?;
    if !upgraded.replaced {
        // The version installed: nothing was approved again or restarted.
        return Ok(Json(installation_view(&st, &upgraded.installation).await));
    }
    for credential_ref in &upgraded.connection_credential_refs {
        delete_connection_credential(&st, credential_ref).await;
    }
    // Every upgrade ends the handles the old approval held: a new digest
    // is new code, and a new manifest can drop or narrow the operations a
    // handle was minted for.
    delete_delegated_caller_handles(&st, &current.id, "upgraded").await;
    tracing::info!(
        org,
        installation = name,
        by,
        image = body.image,
        manifest_sha256 = upgraded.installation.manifest_sha256,
        "plugin installation upgraded (ADR-0072 §10)"
    );
    Ok(Json(installation_view(&st, &upgraded.installation).await))
}

/// What upgrading `current` to `manifest` on `image` (the installed one
/// when `None`), read from `source` through `connection`, changes, and why
/// it needs a step-up: what the manifest or image asks for that the
/// installed version did not, or else a source other than the recorded
/// one ([`source_change_lines`]). Its page says where the manifest was read
/// and the next review starts there, so recording another one asks on
/// every upgrade path (flow audit B14): the version installed, and a
/// same-or-narrower manifest on the installed image. When the manifest or
/// image already asks, the source lines follow its reasons, so a token's
/// confirmation page names a moved source too (flow audit 0.14.0 L34).
/// The review and the upgrade judge with this.
fn upgrade_step_up(
    current: &PluginInstallation,
    manifest: &PluginManifest,
    image: Option<&str>,
    source: &str,
    connection: Option<&str>,
) -> (ManifestDiff, Vec<String>) {
    let (diff, mut reasons) = ManifestDiff::upgrade(current, manifest, image);
    if reasons.is_empty() {
        return (diff, source_change_lines(current, source, connection));
    }
    reasons.extend(source_change_lines(current, source, connection));
    (diff, reasons)
}

/// What recording `source`, read through `connection`, changes on
/// `current`: lines for the source and for the connection, each with what
/// it replaces, escaped as a summary's lines are. None when the manifest
/// comes from where the recorded one came from: the same repository (host,
/// owner and name), file path and connection. The commit it pins is not
/// where it comes from: a newer commit of the recorded file is the
/// upgrade an admin reviews, and asks for nothing by itself. No source
/// recorded, or one that does not read as a source, asks.
fn source_change_lines(
    current: &PluginInstallation,
    source: &str,
    connection: Option<&str>,
) -> Vec<String> {
    let recorded =
        |v: Option<&str>| crate::step_up::ops::escape_invisible(v.unwrap_or("(none recorded)"));
    let origin = |s: &str| {
        LibrarySource::parse_manifest(s)
            .ok()
            .map(|src| (src.host, src.owner, src.repo, src.path))
    };
    let same_origin = match (current.source.as_deref().and_then(origin), origin(source)) {
        (Some(was), Some(now)) => was == now,
        _ => false,
    };
    let mut lines = Vec::new();
    if !same_origin {
        lines.push(format!("manifest_source = {}", recorded(Some(source))));
        lines.push(format!(
            "was manifest_source = {}",
            recorded(current.source.as_deref())
        ));
    }
    if current.source_connection.as_deref() != connection {
        lines.push(format!("manifest_connection = {}", recorded(connection)));
        lines.push(format!(
            "was manifest_connection = {}",
            recorded(current.source_connection.as_deref())
        ));
    }
    lines
}

fn describe_storage(s: &PluginStorage) -> String {
    format!("claim `{}` at `{}`", s.claim, s.mount_path)
}

/// Where an installation's storage stands, or 404.
async fn storage_state(
    st: &PluginState,
    org: &str,
    name: &str,
) -> Result<PluginStorageState, ApiError> {
    store(st)?
        .storage_state(org, name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)
}

/// The 409 for a storage write that lost a race, or the store's own error.
fn storage_write_error(name: &str, e: PluginStoreError) -> ApiError {
    match e {
        PluginStoreError::Changed(_) => ApiError::Conflict(format!(
            "the storage of plugin installation `{name}` was set, moved or removed by someone \
             else after this request read it; nothing was saved. Read the installation again \
             before you save"
        )),
        e => plugin_store_api_error(e),
    }
}

/// Set the installation's storage (ADR-0074 §7): the PersistentVolumeClaim,
/// made by an operator in the plugin namespace and annotated for this
/// installation, that the runtime mounts read-write into its Pod. Scarab does
/// not create, back up or read it. Administer on the Org.
///
/// Setting storage on an installation that never had any, or to the claim
/// and mount path it has or had last, needs no step-up. Any other claim or
/// mount path needs one of its own (action), since that re-aims what the
/// plugin reads and writes. A removal keeps the removed storage as the last,
/// so removing and setting again is a change too. Saving the storage an
/// installation has writes nothing. The write lands only over the storage as
/// this request read it, so storage set, moved or removed between the
/// server's check and its write is 409.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/plugins/{name}/storage",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    request_body = PluginStorageRequest,
    summary = "Set a plugin installation's storage claim",
    responses(
        (status = 200, body = PluginInstallationDto),
        (status = 400, description = "invalid claim or mount path"),
        (status = 403, description = "not an org admin, or a step-up is required"),
        (status = 404, description = "no such installation, or plugins not configured"),
        (status = 409, description = "the storage was set, moved or removed between the server's check and its write")
    )
)]
pub(crate) async fn put_plugin_storage(
    State(st): State<PluginState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
    StrictJson(body): StrictJson<PluginStorageRequest>,
) -> Result<Json<PluginInstallationDto>, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let storage = body.validated()?;
    let state = storage_state(&st, &org, &name).await?;
    let was = match &state {
        PluginStorageState::Set(was) if *was == storage => {
            // Nothing changes, so nothing is written.
            guard.exempt("unchanged");
            let current = store(&st)?
                .installation(&org, &name)
                .await
                .map_err(plugin_store_api_error)?
                .ok_or(ApiError::NotFound)?;
            return Ok(Json(installation_view(&st, &current).await));
        }
        PluginStorageState::Removed { last } if *last == storage => {
            guard.exempt("sets removed storage back to the last claim and mount path");
            describe_storage(last)
        }
        PluginStorageState::NeverSet => {
            guard.exempt("adds storage to an installation that never had any");
            "(never set)".to_string()
        }
        PluginStorageState::Set(was) => {
            let was = describe_storage(was);
            guard
                .require(vec![format!(
                    "storage moves from {was} to {}",
                    describe_storage(&storage)
                )])
                .await?;
            was
        }
        PluginStorageState::Removed { last } => {
            let was = format!("{} (removed)", describe_storage(last));
            guard
                .require(vec![format!(
                    "storage moves from {was} to {}",
                    describe_storage(&storage)
                )])
                .await?;
            was
        }
    };
    let updated = store(&st)?
        .set_installation_storage(&org, &name, Some(&storage), &state)
        .await
        .map_err(|e| storage_write_error(&name, e))?
        .ok_or(ApiError::NotFound)?;
    // WARN: the rows keep only the current and the last storage, so this
    // line is the only record of earlier ones.
    tracing::warn!(
        org,
        installation = name,
        by,
        claim = storage.claim,
        mount_path = storage.mount_path,
        was,
        "plugin installation storage set (ADR-0074 §7)"
    );
    Ok(Json(installation_view(&st, &updated).await))
}

/// Remove the installation's storage: the runtime stops mounting the claim.
/// The claim and its data stay in the cluster; Scarab never deletes them.
/// The installation keeps the storage as its last, so setting another later
/// needs a step-up. Administer on the Org; no step-up.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/plugins/{name}/storage",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    summary = "Stop mounting a plugin installation's storage claim",
    responses(
        (status = 200, body = PluginInstallationDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured"),
        (status = 409, description = "the storage was set, moved or removed between the server's check and its write")
    )
)]
pub(crate) async fn delete_plugin_storage(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<PluginInstallationDto>, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let state = storage_state(&st, &org, &name).await?;
    let PluginStorageState::Set(was) = &state else {
        let current = store(&st)?
            .installation(&org, &name)
            .await
            .map_err(plugin_store_api_error)?
            .ok_or(ApiError::NotFound)?;
        return Ok(Json(installation_view(&st, &current).await));
    };
    let updated = store(&st)?
        .set_installation_storage(&org, &name, None, &state)
        .await
        .map_err(|e| storage_write_error(&name, e))?
        .ok_or(ApiError::NotFound)?;
    tracing::warn!(
        org,
        installation = name,
        by,
        claim = was.claim,
        mount_path = was.mount_path,
        "plugin installation storage removed (ADR-0074 §7); the claim is left as it is"
    );
    Ok(Json(installation_view(&st, &updated).await))
}

/// An installation in `org` and the manifest slot `slot` of it, or 404.
async fn installation_and_slot(
    st: &PluginState,
    org: &str,
    name: &str,
    slot: &str,
) -> Result<(PluginInstallation, ConnectionSlot), ApiError> {
    let installation = store(st)?
        .installation(org, name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    let slot = installation
        .manifest
        .connections
        .iter()
        .find(|s| s.name == slot)
        .cloned()
        .ok_or_else(|| {
            ApiError::BadRequest(format!(
                "plugin installation `{name}` declares no connection slot `{slot}`"
            ))
        })?;
    Ok((installation, slot))
}

/// The keys present in the connection-credential scope — names only, never
/// a value — so a binding whose secret went missing reads "not set".
async fn credential_keys(st: &PluginState) -> Result<std::collections::BTreeSet<String>, ApiError> {
    match st.secrets.as_deref() {
        Some(secrets) => Ok(secrets
            .list_scoped(&plugin_connection_secret_scope())
            .await
            .map_err(crate::base::orgs::secret_err)?
            .into_iter()
            .collect()),
        None => Ok(Default::default()),
    }
}

/// Delete a credential no binding references any more. Best effort: a
/// failure leaves an unreachable secret (logged), never a broken binding.
async fn delete_connection_credential(st: &PluginState, credential_ref: &str) {
    if let Some(secrets) = st.secrets.as_deref() {
        match secrets
            .delete(&plugin_connection_secret_scope(), credential_ref)
            .await
        {
            // A passthrough binding's key names no secret.
            Ok(()) | Err(scarab_secrets::SecretError::NotFound) => {}
            Err(e) => {
                tracing::warn!(credential_ref, error = %e,
                    "plugin connection: an unreferenced credential could not be deleted");
            }
        }
    }
}

/// An installation's connection slots and what is bound to each, in
/// manifest order — never a credential. Administer on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/plugins/{name}/connections",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    summary = "A plugin's connection slots and their bindings",
    responses(
        (status = 200, body = [PluginConnectionDto]),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn list_plugin_connections(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<Vec<PluginConnectionDto>>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let store = store(&st)?;
    let installation = store
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    let bound = store
        .connections(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    let keys = credential_keys(&st).await?;
    let dtos: Vec<PluginConnectionDto> = installation
        .manifest
        .connections
        .iter()
        .map(|slot| connection_dto(slot, bound.iter().find(|c| c.slot == slot.name), &keys))
        .collect();
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dtos).await,
    ))
}

/// Bind a connection slot to its destination and credential (ADR-0072 §5),
/// replacing any previous binding whole. Administer on the Org.
///
/// The credential is written through to the secret store under a fresh
/// server-minted key and is never readable back; the previous binding's
/// credential is deleted once the new binding is stored. A response stream
/// the plugin has open on the old binding is cut within seconds.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/plugins/{name}/connections/{slot}",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        ("slot" = String, Path, description = "the manifest's connection slot")
    ),
    request_body = PutPluginConnectionRequest,
    summary = "Bind a plugin connection's destination and credential",
    responses(
        (status = 200, body = PluginConnectionDto),
        (status = 400, description = "unknown slot, or a malformed base URL, credential or CA"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins or the secret store not configured")
    )
)]
pub(crate) async fn put_plugin_connection(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name, slot)): Path<(String, String, String)>,
    StrictJson(body): StrictJson<PutPluginConnectionRequest>,
) -> Result<Json<PluginConnectionDto>, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let store = store(&st)?;
    // No secret store, no write-through target: refusing is the only honest
    // answer, as for forge connections (ADR-0060 part D).
    let secrets = st.secrets.as_deref().ok_or(ApiError::NotFound)?;
    let (installation, slot) = installation_and_slot(&st, &org, &name, &slot).await?;
    // A passthrough slot (ADR-0090) holds no credential: the broker forwards
    // the plugin's own signed exchange requests to the destination alone.
    let auth_scheme = if slot.is_passthrough() {
        if body.credential.is_some() {
            return Err(ApiError::BadRequest(format!(
                "connection slot `{}` is a passthrough slot: it holds no credential",
                slot.name
            )));
        }
        PluginConnectionAuthScheme::None
    } else if slot
        .auth_schemes
        .iter()
        .any(|s| s == PluginConnectionAuthScheme::Bearer.as_str())
    {
        PluginConnectionAuthScheme::Bearer
    } else {
        return Err(ApiError::BadRequest(format!(
            "connection slot `{}` allows no scheme the broker can inject",
            slot.name
        )));
    };
    let base_url = normalize_connection_base_url(&body.base_url)?;
    if auth_scheme == PluginConnectionAuthScheme::None {
        check_passthrough_base_url(&base_url)?;
    }
    let ca_pem = check_connection_ca(body.ca_pem.as_deref(), &base_url)?;

    // Secret first, row second: a failure in between leaves an orphan
    // secret (deleted below), never a binding whose credential never landed.
    // A passthrough binding's key names no secret.
    let credential_ref = mint_connection_credential_ref();
    if auth_scheme == PluginConnectionAuthScheme::Bearer {
        let credential =
            check_connection_credential(body.credential.as_deref().ok_or_else(|| {
                ApiError::BadRequest(format!(
                    "connection slot `{}` needs a `credential`",
                    slot.name
                ))
            })?)?;
        secrets
            .put(
                &plugin_connection_secret_scope(),
                scarab_secrets::Secret {
                    key: credential_ref.clone(),
                    value: credential.into_bytes(),
                },
            )
            .await
            .map_err(crate::base::orgs::secret_err)?;
    }
    let connection = PluginConnection {
        installation_id: installation.id.clone(),
        slot: slot.name.clone(),
        base_url,
        auth_scheme,
        credential_ref: credential_ref.clone(),
        ca_pem,
        updated_by: by.clone(),
        updated_at: st.clock.now().await.0,
    };
    let previous = match store.put_connection(&connection).await {
        Ok(previous) => previous,
        Err(e) => {
            delete_connection_credential(&st, &credential_ref).await;
            return Err(plugin_store_api_error(e));
        }
    };
    if let Some(previous) = previous {
        delete_connection_credential(&st, &previous).await;
    }
    // The destination is part of the authority: who aimed it where is the
    // audit line worth keeping. WARN, not INFO: the row keeps only the
    // current binding's `updated_by`, so this line is the only record of an
    // earlier binding, and must survive `RUST_LOG=warn`.
    tracing::warn!(
        org,
        installation = %installation.name,
        slot = %slot.name,
        base_url = %connection.base_url,
        by,
        "plugin connection bound (ADR-0072 §5)"
    );
    let keys = credential_keys(&st).await?;
    let dto = connection_dto(&slot, Some(&connection), &keys);
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// Unbind a connection slot and delete its credential. The broker answers
/// the plugin's requests on it with 409 from then on, and cuts a response
/// stream already open within seconds. Administer on the Org.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/plugins/{name}/connections/{slot}",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        ("slot" = String, Path, description = "the manifest's connection slot")
    ),
    summary = "Unbind a plugin connection and delete its credential",
    responses(
        (status = 204, description = "unbound"),
        (status = 400, description = "a slot the manifest does not declare, with nothing bound to it"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation or binding, or plugins not configured")
    )
)]
pub(crate) async fn delete_plugin_connection(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name, slot)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let by = org_admin(&st, &headers, &org).await?;
    let store = store(&st)?;
    let installation = store
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    // A binding is removed whether or not the manifest still declares its
    // slot, so one an older server kept past an upgrade can be cleared
    // (flow audit 0.14.0 L44). With none bound, an undeclared slot is 400.
    let Some(removed) = store
        .delete_connection(&installation.id, &slot)
        .await
        .map_err(plugin_store_api_error)?
    else {
        return Err(
            if installation
                .manifest
                .connections
                .iter()
                .any(|s| s.name == slot)
            {
                ApiError::NotFound
            } else {
                ApiError::BadRequest(format!(
                    "plugin installation `{name}` declares no connection slot `{slot}`"
                ))
            },
        );
    };
    delete_connection_credential(&st, &removed.credential_ref).await;
    // WARN: the row is gone, so this line is the only record of who unbound
    // it, and must survive `RUST_LOG=warn`.
    tracing::warn!(
        org,
        installation = %installation.name,
        slot = %slot,
        by,
        "plugin connection unbound (ADR-0072 §5)"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// An installation's broker journal, newest first: each request its plugin
/// sent to the CredentialBroker, forwarded or refused, from the last 14 days.
/// Administer on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/plugins/{name}/broker-journal",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        BrokerJournalQuery
    ),
    summary = "A plugin's broker journal, newest first",
    responses(
        (status = 200, body = BrokerJournalPage),
        (status = 400, description = "an unreadable query parameter"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn plugin_broker_journal(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
    Query(q): Query<BrokerJournalQuery>,
) -> Result<Json<BrokerJournalPage>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let store = store(&st)?;
    let installation = store
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    let limit = q
        .limit
        .unwrap_or(BROKER_JOURNAL_DEFAULT_LIMIT)
        .clamp(1, BROKER_JOURNAL_MAX_LIMIT) as usize;
    // One row past the page says whether an older page exists.
    let mut records = store
        .broker_journal(
            &installation.id,
            &BrokerJournalFilter {
                limit: limit + 1,
                before: q.before,
                phase: q.phase.map(Into::into),
                denied_only: q.denied.unwrap_or(false),
            },
        )
        .await
        .map_err(plugin_store_api_error)?;
    let more = records.len() > limit;
    records.truncate(limit);
    let next_before = more.then(|| records.last().map(|r| r.id)).flatten();
    Ok(Json(BrokerJournalPage {
        entries: records.into_iter().map(broker_journal_dto).collect(),
        next_before,
    }))
}

#[cfg(test)]
mod tests {
    use scarab_plugin::PluginManifest;

    use super::*;

    /// The fixture copy of the Argo CD plugin's manifest is admissible like
    /// any other. The plugin's own repository checks the file it ships.
    #[test]
    fn the_argocd_fixture_manifest_is_admitted() {
        let m: PluginManifest = serde_json::from_str(crate::test_support::ARGOCD_MANIFEST).unwrap();
        assert_eq!(scarab_plugin::admit_for_mmp(&m), Ok(()));
    }

    /// A passthrough destination is https with no path, as the cloud
    /// identities docs say (flow audit 0.18.0 L17b). Kills: a binding at
    /// `http://` (a cloud credential in clear) or with a path prefix (the
    /// cloud sees another path than the one the plugin signed).
    #[test]
    fn a_passthrough_destination_is_https_with_no_path() {
        let check = |raw: &str| {
            normalize_connection_base_url(raw)
                .is_ok_and(|url| check_passthrough_base_url(&url).is_ok())
        };
        assert!(check("https://sessions.example.com"));
        assert!(check("https://sessions.example.com/"));
        assert!(check("https://sessions.example.com:8443"));
        assert!(!check("http://sessions.example.com"));
        assert!(!check("https://sessions.example.com/v1"));
    }

    #[test]
    fn minted_ids_are_installation_ids() {
        for _ in 0..32 {
            assert!(scarab_plugin::is_installation_id(&mint_installation_id()));
        }
    }

    /// An upgrade read from a whole source in the repository the recorded
    /// source is in keeps the connection that one was read through, as a
    /// bare commit does: the upgrade dialog has no connection field, and a
    /// private repository read anonymously fails (flow audit C18). Another
    /// repository is read anonymously unless one is named.
    #[test]
    fn a_whole_source_in_the_recorded_repository_keeps_its_connection() {
        let commit = |c: char| c.to_string().repeat(40);
        let mut current: PluginInstallation = PluginInstallation {
            id: "0000000001".into(),
            org: "acme".into(),
            name: "argocd".into(),
            plugin: "argocd".into(),
            image: format!("ghcr.io/acme/argocd@sha256:{}", "a".repeat(64)),
            manifest: serde_json::from_str(crate::test_support::ARGOCD_MANIFEST).unwrap(),
            manifest_sha256: "0".repeat(64),
            source: Some(format!(
                "github.com/acme/private//plugin/manifest.json@{}",
                commit('1')
            )),
            source_connection: Some("gh-acme".into()),
            config: Default::default(),
            state: InstallationState::Enabled,
            state_version: 0,
            runtime_status: RuntimeStatus::Pending,
            runtime_message: String::new(),
            probe_passed_at: None,
            approved_by: "amy".into(),
            approved_at: 1,
            killed_by: None,
            killed_at: None,
            storage: None,
        };
        let read = |current: &PluginInstallation, source: &str, connection: Option<&str>| {
            let body = FetchPluginUpgradeRequest {
                source: Some(source.into()),
                commit: None,
                connection: connection.map(String::from),
                image: None,
            };
            let Ok((_, connection)) = upgrade_source(current, &body) else {
                panic!("a whole source reads");
            };
            connection
        };
        let same_repo = format!(
            "github.com/acme/private//other/manifest.yaml@{}",
            commit('2')
        );
        let other_repo = format!("github.com/acme/public//manifest.json@{}", commit('2'));
        assert_eq!(read(&current, &same_repo, None).as_deref(), Some("gh-acme"));
        assert_eq!(read(&current, &other_repo, None), None);
        assert_eq!(
            read(&current, &other_repo, Some("gh-other")).as_deref(),
            Some("gh-other")
        );
        current.source = None;
        assert_eq!(read(&current, &same_repo, None), None);
    }
}
