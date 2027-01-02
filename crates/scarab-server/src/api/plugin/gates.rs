//! Plugin gates through the API (ADR-0076 §7): a plugin lists the open waits
//! of the gates that name it, and releases or fails them.
//!
//! A plugin acts as its **PluginPrincipal** `plugin:<installation>` with a
//! projected ServiceAccount token for the audience `scarab-api`, checked by
//! `PluginState::plugin_api_tokens`. It holds no issued API token. Its role,
//! **PluginGateResolver**, allows exactly two things, both in its own org:
//!
//! - `GET /v1/orgs/{org}/gates?pending=true&releaser=me`: the open waits of
//!   gates of kind `plugin` whose releaser is the calling installation, with
//!   their rendered inputs, paged by a cursor;
//! - `POST /v1/runs/{id}/gates/{step}/release` with `{"attempt", "passed",
//!   "outputs" | "reason"}`: answer one of those waits, fenced on its Attempt;
//! - `POST /v1/runs/{id}/gates/{step}/note` with `{"attempt", "note"}`, on the
//!   broker listener only: say why one of those waits is not answered yet.
//!   The Run page shows the latest note while the gate waits; it never moves
//!   the gate.
//!
//! Everything else is refused: another org's Run or gate list (404), a gate
//! of another kind, a manual gate among them (404, the same answer as no
//! gate), a gate another installation releases (404), a wait that passed its
//! expiry (409), and a pass while a connection the wait chose is unbound
//! (409 `connection_unbound`) or suspended (409 `connection_suspended`); a
//! fail still goes through. A plugin never approves a manual gate: the
//! approve route takes a person's session only. This is a machine path, like
//! an external gate's token: no step-up.
//!
//! The installation, and so the org, comes only from the token's
//! ServiceAccount, mapped by id and read from the store on every request
//! (the kill switch applies at once), never from anything the plugin sends.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use base64::Engine;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use scarab_engine::{AttemptId, PendingGateKey, PluginGateError, PluginGateVerdict, RunId, StepId};
use scarab_plugin::{PluginCapability, PluginInstallation};

use crate::base::error::ApiError;
use crate::exec::secret_executor::sealed_inputs::{fill_references, NotOpened};
use crate::govern::gate_release::GateRelease;
use crate::plugin::gates::api_token_installation;
use crate::plugin::state::PluginState;
use crate::plugin::store::InstalledConnections;

/// How the note on a wait starts whose secret inputs cannot be opened.
const NO_INPUTS_NOTE: &str = "Scarab cannot give the plugin its inputs";

/// The page size of the pending-gates query when none is asked for, and the
/// most it returns.
pub const PENDING_GATES_DEFAULT_LIMIT: u32 = 50;
pub const PENDING_GATES_MAX_LIMIT: u32 = 200;

/// The header an external gate's token rides in. A request without it and
/// with a bearer token is a plugin's.
const GATE_TOKEN_HEADER: &str = "x-scarab-gate-token";

/// Whether a release request is a plugin's (a bearer token, no external gate
/// token).
pub(crate) fn is_plugin_call(headers: &HeaderMap) -> bool {
    headers.get(GATE_TOKEN_HEADER).is_none()
        && headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("Bearer "))
}

/// The installation a `scarab-api` token proves, enabled and allowed to
/// resolve gates. 401 for a token that proves nothing (or with no verifier
/// wired); 403 for a killed installation or one whose approved manifest
/// does not ask for `resolve_gates`.
pub(crate) async fn authenticate(
    st: &PluginState,
    headers: &HeaderMap,
) -> Result<PluginInstallation, ApiError> {
    let installation = api_token_installation(st, headers).await?;
    if !installation.manifest.has(PluginCapability::ResolveGates) {
        return Err(ApiError::Denied(format!(
            "plugin installation `{}` was not approved to resolve gates",
            installation.name
        )));
    }
    Ok(installation)
}

/// `GET /v1/orgs/{org}/gates` query.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct PendingGatesQuery {
    /// Must be `true`: only open waits are listed.
    pub pending: Option<bool>,
    /// Must be `me`: the waits whose releaser is the calling plugin.
    pub releaser: Option<String>,
    /// The `next` cursor of the previous page.
    pub after: Option<String>,
    /// At most this many waits (default 50, at most 200).
    pub limit: Option<u32>,
}

/// One open wait of a plugin gate.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PendingGateDto {
    pub run: String,
    /// The gate's step id in the Run.
    pub step: String,
    /// The gate's step key: the `{step}` of the release route,
    /// `POST /v1/runs/{run}/gates/{key}/release`. Absent from a server
    /// before step keys; name the step by its id then, percent-encoded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The gate's name in the plugin's manifest.
    pub gate: String,
    /// The wait's Attempt: a release names it, and an answer to another wait
    /// is dropped.
    pub attempt: String,
    /// When the wait began (Unix ms).
    pub waiting_since: i64,
    /// When the wait expires and fails (Unix ms).
    pub expires_at: Option<i64>,
    /// The gate's inputs, rendered when it was reached. A secret input is
    /// here as its value, always as text: keep it out of logs and out of
    /// what the plugin returns or shows.
    #[schema(value_type = Object)]
    pub inputs: serde_json::Value,
    /// The connection the gate chose in each slot of the plugin's manifest:
    /// the name its Step named, or `default`. A plugin whose
    /// slot declares `multiple` calls `/slots/{slot}/connections/{name}/…`
    /// for the wait.
    #[serde(default)]
    pub connections: std::collections::BTreeMap<String, String>,
}

/// A page of open waits.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PendingGatesPage {
    pub gates: Vec<PendingGateDto>,
    /// Pass as `after` for the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

fn encode_cursor(key: &PendingGateKey) -> String {
    let json = serde_json::to_vec(key).unwrap_or_default();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
}

fn decode_cursor(raw: &str) -> Result<PendingGateKey, ApiError> {
    let bad = || ApiError::BadRequest("`after` is not a cursor this query returned".into());
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| bad())?;
    serde_json::from_slice(&bytes).map_err(|_| bad())
}

/// List the gates waiting on the calling plugin
///
/// List the open waits of the gates that name the calling plugin. Only a plugin's `scarab-api` token is accepted; another org's list
/// is a 404. The query reads current state, so a restarted plugin catches up
/// with nothing to replay.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/gates",
    params(("org" = String, Path, description = "org"), PendingGatesQuery),
    responses(
        (status = 200, description = "a page of open waits naming the calling plugin", body = PendingGatesPage),
        (status = 400, description = "`pending` is not `true`, `releaser` is not `me`, or a bad cursor"),
        (status = 401, description = "no plugin `scarab-api` token, or one that proves nothing"),
        (status = 403, description = "the installation is killed, or was not approved to resolve gates"),
        (status = 404, description = "another org")
    )
)]
pub(crate) async fn list_pending_gates(
    State(st): State<PluginState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<PendingGatesQuery>,
) -> Result<Json<PendingGatesPage>, ApiError> {
    let installation = authenticate(&st, &headers).await?;
    if installation.org != org {
        return Err(ApiError::NotFound);
    }
    if q.pending != Some(true) {
        return Err(ApiError::BadRequest(
            "only open waits are listed: pass `pending=true`".into(),
        ));
    }
    if q.releaser.as_deref() != Some("me") {
        return Err(ApiError::BadRequest(
            "only the caller's gates are listed: pass `releaser=me`".into(),
        ));
    }
    let limit = q
        .limit
        .unwrap_or(PENDING_GATES_DEFAULT_LIMIT)
        .clamp(1, PENDING_GATES_MAX_LIMIT);
    let after = q.after.as_deref().map(decode_cursor).transpose()?;
    let releaser = installation.principal().subject().to_string();
    let mut waits = st
        .db
        .pending_plugin_gates(&org, &releaser, after.as_ref(), limit + 1)
        .await
        .map_err(ApiError::Db)?;
    let more = waits.len() > limit as usize;
    waits.truncate(limit as usize);
    let next = more
        .then(|| waits.last().map(|w| encode_cursor(&w.key())))
        .flatten();
    // The gate's name and expiry live in the Run's Pipeline; read each Run's
    // once per page.
    let mut irs: std::collections::BTreeMap<String, Option<serde_json::Value>> = Default::default();
    let mut gates = Vec::with_capacity(waits.len());
    for mut w in waits {
        if !irs.contains_key(&w.run.0) {
            let ir = st.db.run_ir(&w.run).await.map_err(ApiError::Db)?;
            irs.insert(w.run.0.clone(), ir);
        }
        let entry = irs
            .get(&w.run.0)
            .and_then(|ir| ir.as_ref())
            .and_then(|ir| ir.get("steps"))
            .and_then(|s| s.as_array())
            .and_then(|steps| {
                steps
                    .iter()
                    .find(|s| s.get("id").and_then(|i| i.as_str()) == Some(w.step.0.as_str()))
            });
        let gate = entry
            .and_then(|e| e.pointer("/plugin_gate/gate"))
            .and_then(|g| g.as_str())
            .unwrap_or_default()
            .to_string();
        let expires_at = entry
            .and_then(scarab_pipeline::stored_gate)
            .and_then(|g| g.expires_after)
            .map(|secs| w.started_at.0.saturating_add(i64::from(secs) * 1000));
        // A gate whose secret cannot be opened now is not listed: the plugin
        // would act on inputs it was not given. The Run page says so while it
        // waits, and the plugin's next read tries again.
        let sealer = st.sealer.as_deref();
        let filled = fill_references(st.db.as_ref(), sealer, &w.run, &mut w.inputs).await;
        let note = match &filled {
            Ok(false) => None,
            Ok(true) => st
                .db
                .gate_wait_note(&w.run, &w.step, &w.attempt)
                .await
                .map_err(ApiError::Db)?
                .filter(|(note, _)| note.starts_with(NO_INPUTS_NOTE))
                .map(|_| "Scarab gives the plugin its inputs again.".to_string()),
            Err(NotOpened::Db(_)) => None,
            Err(e) => {
                tracing::error!(run = %w.run.0, step = %w.step.0, error = %e,
                    "a plugin gate is not listed to its plugin");
                Some(format!("{NO_INPUTS_NOTE}: {e}"))
            }
        };
        if let Some(note) = note {
            let now = st.clock.now().await;
            st.db
                .set_gate_wait_note(&w.run, &w.step, &w.attempt, &note, now)
                .await
                .map_err(ApiError::Db)?;
        }
        match filled {
            Ok(_) => {}
            Err(NotOpened::Db(e)) => return Err(ApiError::Db(e)),
            Err(_) => continue,
        }
        let key = st
            .db
            .step_key(&w.run, &w.step)
            .await
            .map_err(ApiError::Db)?;
        gates.push(PendingGateDto {
            run: w.run.0,
            step: w.step.0,
            key,
            gate,
            attempt: w.attempt.0,
            waiting_since: w.started_at.0,
            expires_at,
            inputs: w.inputs,
            connections: scarab_plugin::chosen_connections(
                &installation.manifest,
                w.connections.as_ref(),
            ),
        });
    }
    Ok(Json(PendingGatesPage { gates, next }))
}

/// A plugin's answer on `POST /v1/runs/{id}/gates/{step}/release`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginGateRelease {
    /// The wait being answered, as the pending-gates query listed it.
    pub attempt: String,
    /// `true` releases the gate with `outputs`; `false` fails it with
    /// `reason`.
    pub passed: bool,
    /// A release's outputs: exactly what the gate declares, each of its type.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub outputs: serde_json::Map<String, serde_json::Value>,
    /// Why the gate failed: 1 to 1024 bytes, required with `passed: false`.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Answer one of the calling plugin's open waits (the plugin half of
/// `release_gate_external`).
pub(crate) async fn release(
    st: &PluginState,
    headers: &HeaderMap,
    run: &str,
    step: &str,
    body: &Bytes,
) -> Result<StatusCode, ApiError> {
    let installation = authenticate(st, headers).await?;
    let run = RunId(run.to_string());
    let step = StepId(step.to_string());
    // Ownership first, before anything that answers differently: another
    // org's Run, a gate of another kind, or a plugin gate another
    // installation releases is not there for this plugin. Only then the
    // body, the Environment, the library yank and the wait, so a 400 or a
    // 409 and its message only ever describe the caller's own gate.
    let tenant = st.db.run_tenant(&run).await.map_err(ApiError::Db)?;
    if tenant.map(|(org, _)| org) != Some(installation.org.clone()) {
        return Err(ApiError::NotFound);
    }
    let releaser = installation.principal().subject().to_string();
    if !scarab_engine::releases_plugin_gate(st.db.as_ref(), &run, &step, &releaser)
        .await
        .map_err(ApiError::Db)?
    {
        return Err(ApiError::NotFound);
    }
    let req: PluginGateRelease = serde_json::from_slice(body)
        .map_err(|e| ApiError::BadRequest(format!("bad gate release body: {e}")))?;
    let reason = match (req.passed, req.reason.as_deref()) {
        (false, r) => Some(
            crate::govern::gate_release::gate_reject_reason(r.unwrap_or_default())?.to_string(),
        ),
        (true, _) => None,
    };
    if req.passed {
        // A release proceeds only where the run may still proceed: the
        // same checks an external gate's token release makes. A fail only
        // stops the Run, so it skips them.
        let ctx = st.db.run_deploy_context(&run).await?;
        let release = GateRelease::check(
            st.db.as_ref(),
            st.environment_governance.as_deref(),
            st.libraries.as_deref(),
            ctx.as_ref(),
            &run,
            &step,
            "the gate cannot release",
        )
        .await;
        release.environment?;
        // ADR-0076 §6: never one inlined from a yanked library version.
        release.step?;
        // ADR 0097 §7: never while a connection the wait chose is unbound or
        // suspended.
        refuse_if_a_chosen_connection_is_unavailable(st, &installation, &run, &step).await?;
    }
    let resolved = scarab_engine::resolve_plugin_gate(
        st.db.as_ref(),
        st.clock.as_ref(),
        &run,
        &step,
        &releaser,
        &AttemptId(req.attempt),
        PluginGateVerdict {
            passed: req.passed,
            reason,
            outputs: req.outputs,
        },
    )
    .await
    .map_err(|e| match e {
        PluginGateError::NotFound => ApiError::NotFound,
        e @ (PluginGateError::NotWaiting(_) | PluginGateError::Expired(_)) => {
            ApiError::Conflict(e.to_string())
        }
        PluginGateError::Invalid(m) => ApiError::BadRequest(m),
        PluginGateError::Db(e) => ApiError::Db(e),
    })?;
    if !resolved {
        return Err(ApiError::Conflict(
            "the gate is no longer awaiting a verdict".into(),
        ));
    }
    Ok(StatusCode::ACCEPTED)
}

/// Refuse a pass while a connection the wait of gate `step` chose is not
/// bound in its slot (409 `connection_unbound`) or is suspended (409
/// `connection_suspended`). The choice is the stored one in each slot of the
/// manifest, `default` where it holds none, as the admin's open waits read
/// it. The wait stays open: it can pass after the connection is bound again
/// or resumed, or expire. A fail verdict is not checked, since it only stops
/// the Run (flow audit 0.24.0 L1).
///
/// An unbind is refused while an open wait chose the name, but the
/// scheduler opens a wait before it checks the choice is still bound, so an
/// unbind can commit in between (flow audit 0.25.0 L2).
async fn refuse_if_a_chosen_connection_is_unavailable(
    st: &PluginState,
    installation: &PluginInstallation,
    run: &RunId,
    step: &StepId,
) -> Result<(), ApiError> {
    let store = st.plugins.as_deref().ok_or(ApiError::NotFound)?;
    let stored = st
        .db
        .gate_connections(run, step)
        .await
        .map_err(ApiError::Db)?;
    let installed = InstalledConnections::of(store, installation.clone())
        .await
        .map_err(crate::plugin::store::plugin_store_api_error)?;
    if let Some((slot, name)) = installed.unserved(stored.as_ref()) {
        return Err(ApiError::Coded {
            status: StatusCode::CONFLICT,
            code: "connection_unbound",
            message: format!(
                "connection `{name}` of slot `{slot}`, which this wait chose, is not bound; \
                 the gate passes only after an admin binds it again"
            ),
        });
    }
    let chosen = scarab_plugin::chosen_connections(&installation.manifest, stored.as_ref());
    for (slot, name) in &chosen {
        let connection = store
            .connection(&installation.id, slot, name)
            .await
            .map_err(crate::plugin::store::plugin_store_api_error)?;
        if connection.is_some_and(|c| c.suspended.is_some()) {
            return Err(ApiError::Coded {
                status: StatusCode::CONFLICT,
                code: "connection_suspended",
                message: format!(
                    "connection `{name}` of slot `{slot}`, which this wait chose, is suspended; \
                     the gate passes only after an admin resumes it"
                ),
            });
        }
    }
    Ok(())
}

/// The most a gate note may hold, as a fail's reason.
pub const GATE_NOTE_MAX_BYTES: usize = 1024;

/// A plugin's note on `POST /v1/runs/{id}/gates/{step}/note`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginGateNote {
    /// The open wait the note is about, as the pending-gates query listed it.
    pub attempt: String,
    /// Why the wait is not answered yet: 1 to 1024 bytes, no NUL.
    pub note: String,
}

/// Store the calling plugin's note on one of its open waits (git-bug
/// 9f76ee1). The same ownership order as [`release`]: another org's Run, a
/// gate of another kind or another installation's gate is a 404 before the
/// body is read. A closed or superseded wait is a 409.
pub(crate) async fn note_on_broker(
    State(st): State<PluginState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let installation = authenticate(&st, &headers).await?;
    let run = RunId(id);
    let step = StepId(step);
    let tenant = st.db.run_tenant(&run).await.map_err(ApiError::Db)?;
    if tenant.map(|(org, _)| org) != Some(installation.org.clone()) {
        return Err(ApiError::NotFound);
    }
    let releaser = installation.principal().subject().to_string();
    if !scarab_engine::releases_plugin_gate(st.db.as_ref(), &run, &step, &releaser)
        .await
        .map_err(ApiError::Db)?
    {
        return Err(ApiError::NotFound);
    }
    let req: PluginGateNote = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("bad gate note body: {e}")))?;
    let note = req.note.trim();
    if note.is_empty() || note.len() > GATE_NOTE_MAX_BYTES || note.contains('\0') {
        return Err(ApiError::BadRequest(format!(
            "note: 1 to {GATE_NOTE_MAX_BYTES} bytes, no NUL character"
        )));
    }
    scarab_engine::note_plugin_gate(
        st.db.as_ref(),
        st.clock.as_ref(),
        &run,
        &step,
        &releaser,
        &AttemptId(req.attempt),
        note,
    )
    .await
    .map_err(|e| match e {
        PluginGateError::NotFound => ApiError::NotFound,
        e @ (PluginGateError::NotWaiting(_) | PluginGateError::Expired(_)) => {
            ApiError::Conflict(e.to_string())
        }
        PluginGateError::Invalid(m) => ApiError::BadRequest(m),
        PluginGateError::Db(e) => ApiError::Db(e),
    })?;
    Ok(StatusCode::NO_CONTENT)
}

/// The release route as the broker listener serves it: a plugin's answer
/// only. An external gate's token is not taken there.
pub(crate) async fn release_on_broker(
    State(st): State<PluginState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    release(&st, &headers, &id, &step, &body).await
}
