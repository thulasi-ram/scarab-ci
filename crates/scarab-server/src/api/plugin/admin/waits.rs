//! The open waits of an installation's plugin gates, as its admin sees them
//! (ADR 0097 §5, §10): a connection an open wait chose is not removed (409,
//! naming the Runs and steps), and the uninstall confirm and the upgrade
//! review list the waits they leave without a plugin or a connection.
//!
//! These are guardrails, not locks. Run creation decides a gate's
//! connections, and a wait opens, in transactions of their own; a Run
//! created, or a wait opened, between this read and a remove keeps a name
//! that is gone, and its plugin's calls on it are answered 404 until the
//! name is bound again or the wait ends.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Serialize;
use utoipa::ToSchema;

use scarab_engine::PendingGateWait;
use scarab_plugin::{
    chosen_connection, chosen_connections, PluginInstallation, PluginManifest, PluginPrincipal,
};

use crate::base::error::ApiError;
use crate::plugin::state::PluginState;
use crate::plugin::store::plugin_store_api_error;

use super::{org_admin, store};

/// How many open waits one store read returns.
const WAITS_PAGE: u32 = 500;

/// The most open waits a list answers with.
pub(super) const MAX_OPEN_WAITS_LISTED: usize = 100;

/// The most Runs a 409 names; the rest are counted.
const MAX_WAITS_NAMED: usize = 10;

/// An open wait of one of the installation's gates.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginOpenWaitDto {
    pub run_id: String,
    /// The Run's project (its repository in the org), which the Run's page
    /// is under; absent for a Run stored without one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The gate step's id.
    pub step: String,
    /// When the wait opened (Unix ms).
    pub waiting_since: i64,
    /// The chosen connection of each slot the installation's manifest
    /// declares; `default` where the step named none. Of an installation
    /// this server cannot read, the choices stored with the wait.
    pub connections: BTreeMap<String, String>,
}

/// An installation's open waits.
#[derive(Debug, Serialize, ToSchema)]
pub struct PluginOpenWaitsDto {
    /// By Run id, then step, at most 100.
    pub waits: Vec<PluginOpenWaitDto>,
    /// More waits are open than listed.
    pub truncated: bool,
}

/// One open wait of an installation's gates, with its stored choice.
pub(super) struct OpenWait(PendingGateWait);

impl OpenWait {
    /// Whether the wait chose the connection `connection` of `slot`: its
    /// stored choice, or `default` where it holds none
    /// ([`chosen_connection`]).
    pub(super) fn chose(&self, slot: &str, connection: &str) -> bool {
        chosen_connection(self.0.connections.as_ref(), slot) == connection
    }

    /// With `manifest` `None` (this server cannot read the installation),
    /// `connections` holds only the choices stored with the wait.
    pub(super) fn dto(&self, manifest: Option<&PluginManifest>) -> PluginOpenWaitDto {
        let stored = self.0.connections.as_ref();
        PluginOpenWaitDto {
            run_id: self.0.run.0.clone(),
            project: self.0.project.clone(),
            step: self.0.step.0.clone(),
            waiting_since: self.0.started_at.0,
            connections: match manifest {
                Some(manifest) => chosen_connections(manifest, stored),
                None => stored.cloned().unwrap_or_default(),
            },
        }
    }
}

/// The open waits of the gates of installation `name` of `org` that `keep`
/// keeps, by Run, step and attempt, read page by page until `max` are kept
/// or none are left; and whether more were kept than returned. Only waits of
/// Runs in `org`: the releaser `plugin:<name>` is the same in every org.
pub(super) async fn open_waits(
    st: &PluginState,
    (org, name): (&str, &str),
    max: usize,
    keep: impl Fn(&OpenWait) -> bool,
) -> Result<(Vec<OpenWait>, bool), ApiError> {
    let releaser = PluginPrincipal::of(name).subject().to_string();
    let mut kept = Vec::new();
    let mut after = None;
    loop {
        let page = st
            .db
            .pending_plugin_gates(org, &releaser, after.as_ref(), WAITS_PAGE)
            .await
            .map_err(ApiError::Db)?;
        let last = page.len() < WAITS_PAGE as usize;
        after = page.last().map(PendingGateWait::key);
        for wait in page.into_iter().map(OpenWait).filter(|w| keep(w)) {
            if kept.len() == max {
                return Ok((kept, true));
            }
            kept.push(wait);
        }
        if last {
            return Ok((kept, false));
        }
    }
}

/// Refuse removing the connection `connection` of `slot` while an open
/// wait of the installation's gates chose it: a 409 naming
/// the first Runs and steps. A wait from before choices were stored chose
/// `default`.
pub(super) async fn refuse_if_chosen(
    st: &PluginState,
    installation: &PluginInstallation,
    slot: &str,
    connection: &str,
) -> Result<(), ApiError> {
    let (waits, more) = open_waits(
        st,
        (&installation.org, &installation.name),
        usize::MAX,
        |w| w.chose(slot, connection),
    )
    .await?;
    if waits.is_empty() {
        return Ok(());
    }
    let mut named: Vec<String> = waits
        .iter()
        .take(MAX_WAITS_NAMED)
        .map(|w| format!("Run `{}` step `{}`", w.0.run.0, w.0.step.0))
        .collect();
    let rest = waits.len().saturating_sub(MAX_WAITS_NAMED);
    if rest > 0 || more {
        named.push(format!("{rest} more"));
    }
    Err(ApiError::Coded {
        status: StatusCode::CONFLICT,
        code: "connection_chosen_by_open_waits",
        message: format!(
            "connection `{connection}` of slot `{slot}` is the chosen connection of open waits: \
             {}; remove it once they end, or reject them first",
            named.join(", ")
        ),
    })
}

/// The open waits of an installation's gates: what the
/// uninstall confirm lists. An uninstall does not refuse them: they expire
/// or are rejected. Administer on the Org.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/plugins/{name}/open-waits",
    params(
        ("org" = String, Path, description = "org"),
        ("name" = String, Path, description = "installation name")
    ),
    summary = "A plugin's open gate waits",
    responses(
        (status = 200, body = PluginOpenWaitsDto),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such installation, or plugins not configured")
    )
)]
pub(crate) async fn list_plugin_open_waits(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path((org, name)): Path<(String, String)>,
) -> Result<Json<PluginOpenWaitsDto>, ApiError> {
    org_admin(&st, &headers, &org).await?;
    let installation = store(&st)?
        .stored_installation(&org, &name)
        .await
        .map_err(plugin_store_api_error)?
        .ok_or(ApiError::NotFound)?;
    let (waits, truncated) =
        open_waits(&st, (&org, &name), MAX_OPEN_WAITS_LISTED, |_| true).await?;
    Ok(Json(PluginOpenWaitsDto {
        waits: waits
            .iter()
            .map(|w| w.dto(installation.manifest()))
            .collect(),
        truncated,
    }))
}
