//! A Step publishing its results: the sidecar's fenced write of named,
//! typed values.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use scarab_engine::{AttemptId, DbError, RunId, StepId};

use crate::base::error::ApiError;
use crate::state::AppState;

/// HTTP header carrying the fence-scoped step-results ingest token (`sha256=<hex>`).
const RESULTS_TOKEN_HEADER: &str = "x-scarab-results-token";

/// HTTP header carrying the attempt id the token is scoped to.
const RESULTS_ATTEMPT_HEADER: &str = "x-scarab-attempt";

/// Cap on an ingested results body — results are small consumable values
/// (ADR-0041), not blobs.
const RESULTS_MAX_BYTES: usize = 64 * 1024;

/// The message an ADR-0042 results token signs: the `{run}:{step}:{attempt}`
/// fence. The k8s executor mints `HMAC-SHA256(secret, this)`; this endpoint
/// verifies it. Kept as one function so both sides format the fence identically.
pub fn results_token_message(run: &str, step: &str, attempt: &str) -> String {
    format!("{run}:{step}:{attempt}")
}

/// Ingest a step's named results: the trusted per-Pod egress
/// sidecar POSTs `{ name: value, … }` here, authenticated by a fence-scoped
/// token, and the control plane persists them to `step_runs.results`. The
/// untrusted step never calls this — only the sidecar holds the token.
///
/// 404 when no token secret is configured; 401 on a bad/missing token; 404 for
/// an unknown step; 413 for an over-large body; 409 when the attempt is no
/// longer the step's running frontier. The write is idempotent on the fence
/// (a re-drive overwrites deterministically).
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/steps/{step}/results",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    responses(
        (status = 202, description = "results recorded"),
        (status = 401, description = "bad or missing token"),
        (status = 404, description = "no such step, or results ingest disabled"),
        (status = 409, description = "the attempt is not the step's running frontier")
    )
)]
pub(crate) async fn ingest_step_results(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    Json(results): Json<std::collections::BTreeMap<String, serde_json::Value>>,
) -> Result<StatusCode, ApiError> {
    // A Step's results are its own output: a NUL in one is replaced, not
    // refused, so the rest of its results still arrive.
    let results = replace_nul_in_results(results);
    // Ingest is opt-in: without a configured secret the endpoint 404s.
    let Some(secret) = st.results_token_secret.as_ref() else {
        return Err(ApiError::NotFound);
    };
    let run = RunId(id);
    let step = StepId(step);

    // Verify the fence-scoped token = HMAC(secret, "{run}:{step}:{attempt}").
    let attempt = headers
        .get(RESULTS_ATTEMPT_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("0");
    let message = results_token_message(&run.0, &step.0, attempt);
    let token = headers
        .get(RESULTS_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok());
    scarab_forge_github::verify_signature(secret, message.as_bytes(), token)
        .map_err(|_| ApiError::Unauthorized)?;

    // Bound the payload — results are small values, not blobs.
    let encoded = serde_json::to_vec(&results).unwrap_or_default();
    if encoded.len() > RESULTS_MAX_BYTES {
        return Err(ApiError::BadRequest(format!(
            "results exceed {RESULTS_MAX_BYTES} bytes"
        )));
    }

    // The token authenticates the fence; still require the step to exist so a
    // stray token can't create phantom rows.
    let exists = st
        .db
        .steps_of_run(&run)
        .await?
        .iter()
        .any(|s| s.step == step);
    if !exists {
        return Err(ApiError::NotFound);
    }

    // The fence the token authenticated names the attempt — the ingested
    // results land on that attempt's immutable evidence row as well as the
    // step's latest-evidence denormalization (ADR-0056) — but only while that
    // attempt is the step's frontier and the step still runs (review safety
    // S1). A late POST after the verdict was released (the bounded drain,
    // git-bug f02588d), or from a superseded attempt, would overwrite results
    // dependents already consumed: 409, nothing written.
    match st
        .db
        .ingest_attempt_results(&run, &step, &AttemptId(attempt.to_string()), &results)
        .await
    {
        Ok(()) => Ok(StatusCode::ACCEPTED),
        Err(DbError::Conflict) => Err(ApiError::Conflict(format!(
            "attempt `{attempt}` of step `{}` is no longer running: its results were \
             already settled",
            step.0
        ))),
        Err(e) => Err(e.into()),
    }
}

/// `results` with every NUL (U+0000), in a name or anywhere in a value,
/// replaced by U+FFFD. Postgres `jsonb` cannot hold U+0000, so a result
/// carrying one failed the write with a 500 (git-bug 10584e2); U+FFFD shows the
/// reader where the text was changed.
fn replace_nul_in_results(
    results: std::collections::BTreeMap<String, serde_json::Value>,
) -> std::collections::BTreeMap<String, serde_json::Value> {
    fn text(s: String) -> String {
        if s.contains('\0') {
            s.replace('\0', "\u{FFFD}")
        } else {
            s
        }
    }
    fn value(v: serde_json::Value) -> serde_json::Value {
        use serde_json::Value;
        match v {
            Value::String(s) => Value::String(text(s)),
            Value::Array(items) => Value::Array(items.into_iter().map(value).collect()),
            Value::Object(fields) => Value::Object(
                fields
                    .into_iter()
                    .map(|(k, v)| (text(k), value(v)))
                    .collect(),
            ),
            other => other,
        }
    }
    results
        .into_iter()
        .map(|(k, v)| (text(k), value(v)))
        .collect()
}

/// A 400 when a dispatch `reason` holds a NUL (U+0000): Postgres cannot store
/// it as the Run's Headline, so it failed the write with a 500 (git-bug
/// 10584e2).
pub(crate) fn refuse_nul_reason(reason: Option<&str>) -> Result<(), ApiError> {
    if reason.is_some_and(|r| r.contains('\0')) {
        return Err(ApiError::BadRequest(
            "reason contains a NUL character".into(),
        ));
    }
    Ok(())
}
