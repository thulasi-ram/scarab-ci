//! A Step publishing its results: the sidecar's fenced write of named,
//! typed values.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use scarab_engine::{
    AttemptId, DbError, RunId, SkippedResults, StepId, StepWithheld, Withheld, WithheldCause,
    WithheldKind,
};

use crate::base::error::ApiError;
use crate::state::AppState;

/// HTTP header carrying the fence-scoped step-results ingest token (`sha256=<hex>`).
const RESULTS_TOKEN_HEADER: &str = "x-scarab-results-token";

/// HTTP header carrying the attempt id the token is scoped to.
const RESULTS_ATTEMPT_HEADER: &str = "x-scarab-attempt";

/// HTTP header in which the sidecar lists the files under `/scarab/results`
/// it did not read (git-bug 869e9e3, RS1): a JSON object, ASCII only,
/// `{"misnamed": [<file>, …], "invalid": [<file>, …], "more": <n>}`
/// ([`SkippedResults`]); `more` counts the names a capped list left out. A
/// sidecar from before it sends none, and a server from before it ignores
/// it.
const RESULTS_SKIPPED_HEADER: &str = "x-scarab-results-skipped";

/// Cap on an ingested results body — results are small consumable values
/// (ADR-0041), not blobs.
const RESULTS_MAX_BYTES: usize = 64 * 1024;

/// The most bytes of a request body the ingest reads. Past it the body is
/// refused as too large, as one over [`RESULTS_MAX_BYTES`] once re-encoded
/// is, and the same reason is recorded on the step; the slack is for
/// whitespace a re-encoding drops. The handler reads the body itself, after
/// the token is checked, so axum's own 2 MiB limit never answers first
/// with nothing recorded.
const RESULTS_BODY_MAX_BYTES: usize = 4 * RESULTS_MAX_BYTES;

/// The message an ADR-0042 results token signs: the `{run}:{step}:{attempt}`
/// fence. The k8s executor mints `HMAC-SHA256(secret, this)`; this endpoint
/// verifies it. Kept as one function so both sides format the fence identically.
pub fn results_token_message(run: &str, step: &str, attempt: &str) -> String {
    format!("{run}:{step}:{attempt}")
}

/// Store a step's named results (sidecar only)
///
/// Ingest a step's named results: the trusted per-Pod egress
/// sidecar POSTs `{ name: value, … }` here, authenticated by a fence-scoped
/// token, and the control plane persists them to `step_runs.results`. The
/// untrusted step never calls this — only the sidecar holds the token.
///
/// 404 when no token secret is configured; 401 on a bad/missing token; 400
/// for an over-large body (the reason recorded on the step) or one that is
/// not a JSON object; 404 for an unknown step; 409 when the attempt is no
/// longer the step's running frontier. The write is idempotent on the fence
/// (a re-drive overwrites deterministically).
#[utoipa::path(
    post,
    path = "/v1/runs/{id}/steps/{step}/results",
    params(
        ("id" = String, Path, description = "run id"),
        ("step" = String, Path, description = "a step key (preferred) or the authored step id, percent-encoded")
    ),
    request_body(content = Object, description = "the Step's results: `{ name: value, … }`"),
    responses(
        (status = 202, description = "results recorded"),
        (status = 400, description = "results too large, or not a JSON object"),
        (status = 401, description = "bad or missing token"),
        (status = 404, description = "no such step, or results ingest disabled"),
        (status = 409, description = "the attempt is not the step's running frontier")
    )
)]
pub(crate) async fn ingest_step_results(
    State(st): State<AppState>,
    headers: HeaderMap,
    crate::state::step_path::RunStep { run: id, step }: crate::state::step_path::RunStep,
    body: Body,
) -> Result<StatusCode, ApiError> {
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

    // Bound the payload — results are small values, not blobs. Said on the
    // step too (git-bug 869e9e3): the sidecar gives up after its retries, and
    // the settle fails the step with this reason rather than as a delivery
    // the operator must look at. A body past what is read is refused the
    // same way, after the token check, so only a sidecar's write is
    // recorded.
    let results = match read_capped(body, RESULTS_BODY_MAX_BYTES).await? {
        Some(bytes) => Some(
            serde_json::from_slice::<std::collections::BTreeMap<String, serde_json::Value>>(&bytes)
                .map_err(|e| ApiError::BadRequest(format!("results are not a JSON object: {e}")))?,
        ),
        None => None,
    };
    // A Step's results are its own output: a NUL in one is replaced, not
    // refused, so the rest of its results still arrive.
    let results = results.map(replace_nul_in_results);
    let too_large = match &results {
        Some(results) => serde_json::to_vec(results).unwrap_or_default().len() > RESULTS_MAX_BYTES,
        None => true,
    };
    let Some(results) = results.filter(|_| !too_large) else {
        record_withheld(
            &st,
            &run,
            &step,
            attempt,
            Withheld::new(
                WithheldKind::Results,
                WithheldCause::TooLarge,
                format!(
                    "the step's results are larger than {} KiB together, so none was stored; \
                     a result is a small value, and a file belongs in `artifacts:`",
                    RESULTS_MAX_BYTES / 1024
                ),
            ),
        )
        .await;
        return Err(ApiError::BadRequest(format!(
            "results exceed {RESULTS_MAX_BYTES} bytes"
        )));
    };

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
        Ok(()) => {
            // The files the sidecar did not read, said on the step (RS1).
            if let Some(skipped) = skipped_files(&headers) {
                let declared = declared_results(&st, &run, &step).await;
                if let Some(w) = skipped.withheld(&declared) {
                    record_withheld(&st, &run, &step, attempt, w).await;
                }
            }
            Ok(StatusCode::ACCEPTED)
        }
        Err(DbError::Conflict) => Err(ApiError::Conflict(format!(
            "attempt `{attempt}` of step `{}` is no longer running: its results were \
             already settled",
            step.0
        ))),
        Err(e) => Err(e.into()),
    }
}

/// `body`'s bytes, or `None` once it runs past `max` bytes (the rest is not
/// read). A body the connection lost mid-way is a 400, not "too large".
async fn read_capped(body: Body, max: usize) -> Result<Option<Vec<u8>>, ApiError> {
    use futures::StreamExt;
    let mut stream = body.into_data_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| ApiError::BadRequest(format!("reading the results failed: {e}")))?;
        if out.len() + chunk.len() > max {
            return Ok(None);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(Some(out))
}

/// The files under `/scarab/results` the sidecar did not read, from its
/// [`RESULTS_SKIPPED_HEADER`], capped. `None` when it sent none, or one that
/// does not parse.
fn skipped_files(headers: &HeaderMap) -> Option<SkippedResults> {
    let raw = headers.get(RESULTS_SKIPPED_HEADER)?.to_str().ok()?;
    let skipped: SkippedResults = serde_json::from_str(raw).ok()?;
    let skipped = skipped.capped();
    (!skipped.is_empty()).then_some(skipped)
}

/// The names `step` of `run` declares in `results:`, from the stored IR.
/// Empty when it declares none, or the IR cannot be read.
async fn declared_results(st: &AppState, run: &RunId, step: &StepId) -> Vec<String> {
    let Ok(Some(ir)) = st.db.run_ir(run).await else {
        return Vec::new();
    };
    ir.get("steps")
        .and_then(|s| s.as_array())
        .into_iter()
        .flatten()
        .find(|s| s.get("id").and_then(|i| i.as_str()) == Some(step.0.as_str()))
        .and_then(|s| s.get("results"))
        .and_then(|r| serde_json::from_value::<Vec<String>>(r.clone()).ok())
        .unwrap_or_default()
}

/// Record `w` on Attempt `attempt` of `step` and warn of it once, naming the
/// Run and the Step. Best effort: the answer to the sidecar does not wait on
/// it.
async fn record_withheld(st: &AppState, run: &RunId, step: &StepId, attempt: &str, w: Withheld) {
    let record = StepWithheld {
        step: step.clone(),
        attempt: AttemptId(attempt.to_string()),
        withheld: w,
    };
    let now = st.clock.now().await;
    for r in scarab_engine::withheld::record(st.db.as_ref(), run, vec![record], now).await {
        tracing::warn!(
            run = %run.0,
            step = %step.0,
            attempt = %attempt,
            reason = %r.withheld.reason,
            "the step's results were not all read"
        );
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
