//! PluginConnections (ADR-0072 §5, ADR 0097): per manifest connection slot,
//! an org admin binds the destination (`base_url`) and credential the
//! broker may use for it. A slot whose manifest declares `multiple` holds
//! several named connections (`default`, `qa`, `prod-us`); every other slot
//! holds `default` only. The credential is write-only — written through to
//! the SecretProvider under a server-minted key, never readable back by any
//! endpoint — and every bind replaces destination and credential together,
//! so a destination is never re-aimed with a credential entered for another.
//!
//! `…/connections/{slot}` binds and removes the slot's `default`, as before
//! named connections; `…/slots/{slot}/connections/{connection}` names the
//! connection. Both are the same operations, with the same step-up.
//!
//! A connection an open wait chose is not removed (409, [`super::waits`]).
//! A connection can be suspended (no step-up: it tightens) and resumed (a
//! step-up, as re-enabling a killed plugin): the broker refuses a suspended
//! connection's calls and cuts its streams, and the binding and the open
//! waits stay (ADR 0097 §7).

use std::collections::BTreeSet;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::{Extension, Json};
use scarab_identity::ChangeRecord;
use scarab_plugin::{
    connections_an_upgrade_deletes, link_bindings_an_upgrade_blocks, validate_connection_name,
    ConnectionSlot, ConnectionSuspension, ExchangeDeclaration, PluginConnection,
    PluginConnectionAuthScheme, PluginInstallation, PluginManifest, DEFAULT_CONNECTION,
    MAX_CONNECTION_BASE_URL_CHARS, MAX_CONNECTION_CA_PEM_BYTES, MAX_CONNECTION_CREDENTIAL_BYTES,
};

use crate::base::error::{ApiError, StrictJson};
use crate::plugin::state::PluginState;
use crate::plugin::store::{plugin_connection_secret_scope, plugin_store_api_error};
use crate::step_up::{change_event, ops, GuardCtx};

use super::dto::{connection_dto, slot_connection_dto};
use super::{
    org_admin, org_admin_caller, store, PluginConnectionDto, PluginSlotConnectionDto,
    PutPluginConnectionRequest,
};

/// The bound form of an admin's base URL: an absolute `http(s)` URL with a
/// host and no userinfo, query or fragment, without a trailing `/` — the
/// broker appends the matched path to it.
pub(super) fn normalize_connection_base_url(raw: &str) -> Result<String, ApiError> {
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

/// The `base_url` a passthrough connection is stored with: `template`, the
/// manifest's host template, when the request gives exactly that (a trailing
/// `/` aside), else a fixed destination ([`check_passthrough_base_url`]). Any
/// other URL whose host holds a brace is refused, so an admin cannot aim the
/// plugin with a template it did not declare. The template is compared as
/// typed, before a URL parser reads it.
fn passthrough_base_url(raw: &str, template: Option<&str>) -> Result<String, ApiError> {
    if let Some(template) = template {
        if raw.trim().trim_end_matches('/') == template {
            return Ok(template.to_string());
        }
    }
    let base_url = normalize_connection_base_url(raw)?;
    // After parsing: the parser decodes `%7B` in a host.
    if base_url.contains(['{', '}']) {
        return Err(ApiError::BadRequest(match template {
            Some(template) => format!(
                "base_url holds a placeholder but is not the host the plugin's manifest \
                 declares; give `{template}` exactly, or a fixed `https://host[:port]`"
            ),
            None => "base_url holds a placeholder, and the plugin's manifest declares no host \
                     with one; give a fixed `https://host[:port]`"
                .into(),
        }));
    }
    check_passthrough_base_url(&base_url)?;
    Ok(base_url)
}

/// The host template `manifest` declares for its exchange, as a base URL,
/// when `slot` is the exchange's connection.
fn base_url_template(manifest: &PluginManifest, slot: &ConnectionSlot) -> Option<String> {
    manifest
        .step_credential()
        .map(|r| &r.exchange)
        .filter(|e| e.connection == slot.name)
        .and_then(ExchangeDeclaration::base_url_template)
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
async fn credential_keys(st: &PluginState) -> Result<BTreeSet<String>, ApiError> {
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
pub(super) async fn delete_connection_credential(st: &PluginState, credential_ref: &str) {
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

/// Every connection slot of `installation`, in manifest order, with what is
/// bound in it — never a credential.
async fn connection_views(
    st: &PluginState,
    installation: &PluginInstallation,
) -> Result<Vec<PluginConnectionDto>, ApiError> {
    let store = store(st)?;
    let bound = store
        .connections(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    let last_calls = store
        .connection_last_calls(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    let keys = credential_keys(st).await?;
    Ok(installation
        .manifest
        .connections
        .iter()
        .map(|slot| {
            let template = base_url_template(&installation.manifest, slot);
            connection_dto(slot, template, &bound, &keys, &last_calls)
        })
        .collect())
}

/// The connections an upgrade of `installation` to `manifest` deletes, as
/// `(slot, name)` ([`connections_an_upgrade_deletes`]: every connection of
/// a slot the manifest drops, and each whose auth scheme its slot no longer
/// lists), or 409 when the manifest drops `multiple` from a slot that holds
/// a name other than `default`, or changes a link slot's
/// `per_connection_of` while it holds a link of such a name
/// ([`link_bindings_an_upgrade_blocks`]). The store decides again with the
/// same functions under the installation's lock; this answers it in the
/// review, before any step-up.
pub(super) async fn upgrade_connection_changes(
    st: &PluginState,
    installation: &PluginInstallation,
    manifest: &PluginManifest,
) -> Result<Vec<(String, String)>, ApiError> {
    let store = store(st)?;
    let bound = store
        .connections(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    let links = store
        .link_bindings(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    link_bindings_an_upgrade_blocks(&installation.manifest, manifest, &links)
        .map_err(ApiError::Conflict)?;
    connections_an_upgrade_deletes(manifest, &bound).map_err(ApiError::Conflict)
}

/// An installation's connection slots and what is bound to each, in
/// manifest order — never a credential. Each slot's top-level fields
/// describe its connection `default`; `connections` lists every connection
/// bound in it. Administer on the Org.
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
    let installation = store(&st)?
        .installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    let dtos = connection_views(&st, &installation).await?;
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dtos).await,
    ))
}

/// Bind the connection `connection` of `slot` to the request's destination
/// and credential, replacing any previous binding of that name whole.
///
/// The credential is written through to the secret store under a fresh
/// server-minted key and is never readable back; the previous binding's
/// credential is deleted once the new binding is stored. A name other than
/// `default` needs a slot that declares `multiple`; a slot holds at most
/// [`scarab_plugin::MAX_CONNECTIONS_PER_SLOT`] (409 past it, from the
/// store, which checks it under the installation's lock).
async fn bind_connection(
    st: &PluginState,
    headers: &HeaderMap,
    (org, name, slot): (&str, &str, &str),
    connection_name: &str,
    body: &PutPluginConnectionRequest,
) -> Result<(PluginInstallation, ConnectionSlot, PluginConnection), ApiError> {
    let by = org_admin(st, headers, org).await?;
    let store = store(st)?;
    // No secret store, no write-through target: refusing is the only honest
    // answer, as for forge connections (ADR-0060 part D).
    let secrets = st.secrets.as_deref().ok_or(ApiError::NotFound)?;
    let (installation, slot) = installation_and_slot(st, org, name, slot).await?;
    validate_connection_name(connection_name).map_err(|e| ApiError::BadRequest(e.to_string()))?;
    if connection_name != DEFAULT_CONNECTION && !slot.multiple {
        return Err(ApiError::BadRequest(format!(
            "connection slot `{}` holds only `{DEFAULT_CONNECTION}`: its manifest does not \
             declare `multiple`",
            slot.name
        )));
    }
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
    let base_url = if auth_scheme == PluginConnectionAuthScheme::None {
        let template = base_url_template(&installation.manifest, &slot);
        passthrough_base_url(&body.base_url, template.as_deref())?
    } else {
        normalize_connection_base_url(&body.base_url)?
    };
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
        name: connection_name.to_string(),
        base_url,
        auth_scheme,
        credential_ref: credential_ref.clone(),
        ca_pem,
        updated_by: by.clone(),
        updated_at: st.clock.now().await.0,
        // A bind never suspends nor resumes: the store keeps the row's.
        suspended: None,
    };
    let previous = match store.put_connection(&connection).await {
        Ok(previous) => previous,
        Err(e) => {
            delete_connection_credential(st, &credential_ref).await;
            return Err(plugin_store_api_error(e));
        }
    };
    if let Some(previous) = previous {
        delete_connection_credential(st, &previous).await;
    }
    // A re-bind keeps the connection's suspension, which the request's row
    // does not carry: answer it from the stored row (flow audit 0.24.0 L14).
    // Only while the stored row is this bind's (same credential key): a
    // concurrent re-bind's destination is never answered, or logged below,
    // as this one's.
    let stored = store
        .connection(&installation.id, &slot.name, &connection.name)
        .await
        .map_err(plugin_store_api_error)?
        .filter(|c| c.credential_ref == connection.credential_ref);
    let mut connection = connection;
    if let Some(stored) = stored {
        connection.suspended = stored.suspended;
    }
    // The destination is part of the authority: who aimed it where is the
    // audit line worth keeping. WARN, not INFO: the row keeps only the
    // current binding's `updated_by`, so this line is the only record of an
    // earlier binding, and must survive `RUST_LOG=warn`.
    tracing::warn!(
        org,
        installation = %installation.name,
        slot = %slot.name,
        connection = %connection.name,
        base_url = %connection.base_url,
        by,
        "plugin connection bound (ADR-0072 §5)"
    );
    Ok((installation, slot, connection))
}

/// Bind a connection slot's `default` connection to its destination and
/// credential (ADR-0072 §5), replacing any previous binding whole.
/// Administer on the Org.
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
        (status = 404, description = "no such installation, or plugins or the secret store not configured"),
        (status = 409, description = "the slot already holds the most connections it may")
    )
)]
pub(crate) async fn put_plugin_connection(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name, slot)): Path<(String, String, String)>,
    StrictJson(body): StrictJson<PutPluginConnectionRequest>,
) -> Result<Json<PluginConnectionDto>, ApiError> {
    let (installation, slot, _) = bind_connection(
        &st,
        &headers,
        (&org, &name, &slot),
        DEFAULT_CONNECTION,
        &body,
    )
    .await?;
    let dto = connection_views(&st, &installation)
        .await?
        .into_iter()
        .find(|c| c.slot == slot.name)
        .ok_or(ApiError::NotFound)?;
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// Bind a named connection of a connection slot to its destination and
/// credential, replacing any previous binding of that name
/// whole. A name other than `default` needs a slot whose manifest declares
/// `multiple`. Administer on the Org.
///
/// The credential is written through to the secret store under a fresh
/// server-minted key and is never readable back. A response stream the
/// plugin has open on this connection's old binding is cut within seconds;
/// the slot's other connections are not touched.
#[utoipa::path(
    put,
    path = "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        ("slot" = String, Path, description = "the manifest's connection slot"),
        ("connection" = String, Path, description = "the connection's name in the slot: a DNS-1123 label, `default` for the one a step that names none uses")
    ),
    request_body = PutPluginConnectionRequest,
    summary = "Bind a named plugin connection's destination and credential",
    responses(
        (status = 200, body = PluginSlotConnectionDto),
        (status = 400, description = "unknown slot, a name that is not a DNS-1123 label, a name other than `default` in a slot that does not declare `multiple`, or a malformed base URL, credential or CA"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins or the secret store not configured"),
        (status = 409, description = "the slot already holds the most connections it may")
    )
)]
pub(crate) async fn put_plugin_slot_connection(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name, slot, connection)): Path<(String, String, String, String)>,
    StrictJson(body): StrictJson<PutPluginConnectionRequest>,
) -> Result<Json<PluginSlotConnectionDto>, ApiError> {
    let (installation, _, connection) =
        bind_connection(&st, &headers, (&org, &name, &slot), &connection, &body).await?;
    let last_calls = store(&st)?
        .connection_last_calls(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    let keys = credential_keys(&st).await?;
    let dto = slot_connection_dto(&connection, &keys, &last_calls);
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// Remove the connection `connection` of `slot` and delete its credential.
/// A binding is removed whether or not the manifest still declares its
/// slot, so one an older server kept past an upgrade can be cleared (flow
/// audit 0.14.0 L44). With none bound, an undeclared slot is 400.
async fn unbind_connection(
    st: &PluginState,
    headers: &HeaderMap,
    (org, name, slot): (&str, &str, &str),
    connection: &str,
) -> Result<StatusCode, ApiError> {
    let by = org_admin(st, headers, org).await?;
    let store = store(st)?;
    let installation = store
        .installation(org, name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    // Only a connection that is bound is refused for its waits: a name
    // already gone keeps today's 404 (or 400) below.
    if store
        .connection(&installation.id, slot, connection)
        .await
        .map_err(plugin_store_api_error)?
        .is_some()
    {
        super::waits::refuse_if_chosen(st, &installation, slot, connection).await?;
    }
    let Some(removed) = store
        .delete_connection(&installation.id, slot, connection)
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
    delete_connection_credential(st, &removed.credential_ref).await;
    // WARN: the row is gone, so this line is the only record of who unbound
    // it, and must survive `RUST_LOG=warn`.
    tracing::warn!(
        org,
        installation = %installation.name,
        slot = %slot,
        connection = %removed.name,
        by,
        "plugin connection unbound (ADR-0072 §5)"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Unbind a connection slot's `default` connection and delete its
/// credential. The broker answers the plugin's requests on it with 409 from
/// then on, and cuts a response stream already open within seconds.
/// Administer on the Org.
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
        (status = 404, description = "no such installation or binding, or plugins not configured"),
        (status = 409, description = "an open wait chose it (`connection_chosen_by_open_waits`), naming the Runs and steps")
    )
)]
pub(crate) async fn delete_plugin_connection(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name, slot)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    unbind_connection(&st, &headers, (&org, &name, &slot), DEFAULT_CONNECTION).await
}

/// Remove a named connection of a connection slot and delete its
/// credential. The broker answers the plugin's requests that
/// name it with 404 from then on, and cuts a response stream already open on
/// it within seconds; the slot's other connections are not touched.
/// Administer on the Org.
#[utoipa::path(
    delete,
    path = "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        ("slot" = String, Path, description = "the manifest's connection slot"),
        ("connection" = String, Path, description = "the connection's name in the slot")
    ),
    summary = "Remove a named plugin connection and delete its credential",
    responses(
        (status = 204, description = "removed"),
        (status = 400, description = "a slot the manifest does not declare, with nothing of that name bound to it"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation or connection, or plugins not configured"),
        (status = 409, description = "an open wait chose it (`connection_chosen_by_open_waits`), naming the Runs and steps")
    )
)]
pub(crate) async fn delete_plugin_slot_connection(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name, slot, connection)): Path<(String, String, String, String)>,
) -> Result<StatusCode, ApiError> {
    unbind_connection(&st, &headers, (&org, &name, &slot), &connection).await
}

/// Suspend or resume the connection `connection` of `slot`, and answer it
/// as it now stands. A suspend works when the log cannot take its record; a
/// resume, which `guard` says was confirmed, does not.
async fn set_suspended(
    st: &PluginState,
    guard: &GuardCtx,
    headers: &HeaderMap,
    (org, name, slot, connection): (&str, &str, &str, &str),
    suspend: bool,
) -> Result<Json<PluginSlotConnectionDto>, ApiError> {
    let caller = org_admin_caller(st, headers, org).await?;
    let by = caller.principal.subject.clone();
    let store = store(st)?;
    let installation = store
        .installation(org, name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    let suspension = ConnectionSuspension {
        by: by.clone(),
        at: st.clock.now().await.0,
    };
    let recorded_as = |op| {
        change_event(
            &caller,
            op,
            Some(org.to_string()),
            &[org, name, slot, connection],
            guard.confirmation_id(),
            suspension.at,
        )
    };
    let record = if suspend {
        ChangeRecord::best_effort(recorded_as(&ops::PLUGIN_CONNECTION_SUSPEND))
    } else {
        ChangeRecord::required(recorded_as(&ops::PLUGIN_CONNECTION_RESUME))
    };
    let now = store
        .set_connection_suspended(
            &installation.id,
            slot,
            connection,
            suspend.then_some(&suspension),
            Some(&record),
        )
        .await
        .map_err(plugin_store_api_error)?
        .ok_or_else(|| {
            ApiError::NotFoundWith(format!(
                "plugin installation `{name}` has no connection `{connection}` in slot `{slot}`"
            ))
        })?;
    tracing::warn!(
        org,
        installation = %installation.name,
        slot,
        connection,
        by,
        "{}",
        if suspend {
            "plugin connection suspended (ADR 0097 §7)"
        } else {
            "plugin connection resumed (ADR 0097 §7)"
        }
    );
    let last_calls = store
        .connection_last_calls(&installation.id)
        .await
        .map_err(plugin_store_api_error)?;
    let keys = credential_keys(st).await?;
    let dto = slot_connection_dto(&now, &keys, &last_calls);
    Ok(Json(
        crate::base::people::shown(st.identities.as_deref(), dto).await,
    ))
}

/// Suspend a connection: from the next request on, the broker
/// refuses the plugin's calls on it (403 `suspended`), and it cuts a
/// response stream already open on it within seconds. The binding and the
/// open waits that chose it stay, and carry on after a resume. Suspending
/// one already suspended keeps who suspended it, and when. No step-up: it
/// tightens. Administer on the Org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/suspend",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        ("slot" = String, Path, description = "the manifest's connection slot"),
        ("connection" = String, Path, description = "the connection's name in the slot")
    ),
    summary = "Suspend a plugin connection",
    responses(
        (status = 200, body = PluginSlotConnectionDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation or connection, or plugins not configured")
    )
)]
pub(crate) async fn suspend_plugin_connection(
    State(st): State<PluginState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, name, slot, connection)): Path<(String, String, String, String)>,
) -> Result<Json<PluginSlotConnectionDto>, ApiError> {
    set_suspended(
        &st,
        &guard,
        &headers,
        (&org, &name, &slot, &connection),
        true,
    )
    .await
}

/// Resume a suspended connection: the broker serves the
/// plugin's calls on it again. Needs a step-up, as re-enabling a killed
/// plugin does. A connection that is not suspended is answered as it is.
/// Administer on the Org.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/resume",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name"),
        ("slot" = String, Path, description = "the manifest's connection slot"),
        ("connection" = String, Path, description = "the connection's name in the slot")
    ),
    summary = "Resume a suspended plugin connection",
    responses(
        (status = 200, body = PluginSlotConnectionDto),
        (status = 403, description = "not an org admin, or a step-up is required"),
        (status = 404, description = "no such installation or connection, or plugins not configured")
    )
)]
pub(crate) async fn resume_plugin_connection(
    State(st): State<PluginState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, name, slot, connection)): Path<(String, String, String, String)>,
) -> Result<Json<PluginSlotConnectionDto>, ApiError> {
    set_suspended(
        &st,
        &guard,
        &headers,
        (&org, &name, &slot, &connection),
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
