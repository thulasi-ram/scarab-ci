//! Replaying stored decisions under a draft policy: which verdicts it would
//! change.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use scarab_policy::decision::{PolicyOutcome, PolicyResult};
use scarab_policy::evaluate::evaluate;
use scarab_policy::ir::Level;
use scarab_policy::policy::{Checkpoint, Mode};
use scarab_policy::store::{DecisionFilter, DecisionRecord};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::state::AppState;

use crate::api::policies::dry_run::{draft_row, input_over_cap, match_context};
use crate::api::policies::{blocking, compiled_body, store, store_api_error, stored_at, At};

/// `POST …/policy-test/replay`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyReplayRequest {
    /// The draft Policy, compiled at the org level.
    #[schema(value_type = Object)]
    pub policy: Value,
    /// The stored org Policy the draft edits: each decision's `before` is
    /// that Policy's part in it. Absent for a new Policy: `before` is
    /// `allow`.
    #[serde(default)]
    pub policy_id: Option<String>,
    /// How many of the newest decisions at the draft's checkpoint to read
    /// (default and cap 200).
    #[serde(default)]
    pub limit: Option<usize>,
}

/// What a draft would change over the recorded decisions. Nothing is
/// enforced or recorded.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyReplayResponse {
    pub checkpoint: String,
    /// Decisions read: the newest at the checkpoint, at most `limit`.
    pub read: usize,
    /// Decisions the draft was evaluated against.
    pub evaluated: usize,
    /// Decisions not evaluated: no recorded input (the Run was over an
    /// input list cap), or an input of a schema version this server does
    /// not evaluate.
    pub skipped: usize,
    /// The decisions whose outcome for this Policy would change, newest
    /// first.
    pub changed: Vec<ReplayChangeDto>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct ReplayChangeDto {
    pub decision_id: String,
    /// The Run the decision is about; absent for a refused `run.create`.
    pub run_id: Option<String>,
    pub project: Option<String>,
    /// The Step and attempt of a `step.admit` decision.
    pub step_id: Option<String>,
    pub attempt: Option<u32>,
    pub at: i64,
    /// `allow`, `deny` or `would_deny`: the stored Policy's part in the
    /// recorded decision, or `allow` when it had none.
    pub before: String,
    /// The same for the draft.
    pub after: String,
    /// The messages of the draft's rules that matched, or why one failed;
    /// empty when `after` is `allow`.
    pub messages: Vec<String>,
}

/// The most decisions one replay reads.
pub const MAX_REPLAY: usize = 200;

/// A Policy's part in a decision: an enforced deny or failed rule denies,
/// an audit-mode one would deny, anything else allows.
fn verdict_of(r: &PolicyResult) -> &'static str {
    match (&r.outcome, r.mode) {
        (PolicyOutcome::Denied { .. }, _) | (PolicyOutcome::Error { .. }, Mode::Enforce) => "deny",
        (PolicyOutcome::WouldDeny { .. }, _) | (PolicyOutcome::Error { .. }, Mode::Audit) => {
            "would_deny"
        }
        _ => "allow",
    }
}

fn messages_of(r: &PolicyResult) -> Vec<String> {
    match &r.outcome {
        PolicyOutcome::Denied { messages } | PolicyOutcome::WouldDeny { messages } => {
            messages.clone()
        }
        PolicyOutcome::Error { message } => vec![message.clone()],
        _ => Vec::new(),
    }
}

/// The draft's part in each recorded decision, against the stored Policy's
/// (`policy_id`): the decisions whose outcome changes, how many were
/// evaluated, and how many had no input to evaluate. Runs on the blocking
/// pool.
fn replay(
    checkpoint: Checkpoint,
    draft: &scarab_policy::ir::PolicyIr,
    policy_id: Option<&str>,
    records: &[DecisionRecord],
) -> (Vec<ReplayChangeDto>, usize, usize) {
    let (mut changed, mut evaluated, mut skipped) = (Vec::new(), 0, 0);
    for record in records {
        let d = &record.decision;
        let input = &d.input;
        let readable = !input.is_null()
            && scarab_policy::ir::schema_for(checkpoint, d.schema_version).is_some()
            && input_over_cap(checkpoint, input, d.schema_version).is_ok();
        let ctx = match match_context(checkpoint, input) {
            Ok(ctx) if readable => ctx,
            _ => {
                skipped += 1;
                continue;
            }
        };
        evaluated += 1;
        let decision = evaluate(
            checkpoint,
            d.schema_version,
            input,
            &ctx,
            std::slice::from_ref(draft),
        );
        let Some(after) = decision.results.first() else {
            continue;
        };
        let before = policy_id
            .and_then(|id| d.results.iter().find(|r| r.policy_id == id))
            .map(verdict_of)
            .unwrap_or("allow");
        if before != verdict_of(after) {
            changed.push(ReplayChangeDto {
                decision_id: record.id.clone(),
                run_id: record.run_id.clone(),
                project: record.project.clone(),
                step_id: record.step_id.clone(),
                attempt: record.attempt,
                at: record.at,
                before: before.to_string(),
                after: verdict_of(after).to_string(),
                messages: messages_of(after),
            });
        }
    }
    (changed, evaluated, skipped)
}

/// Evaluate a draft Policy over the newest recorded decisions at its
/// checkpoint and answer the ones whose outcome for this Policy would
/// change: "Try it" in the policy editor. With `policy_id`, `before` is the
/// stored Policy's part in each decision; without, a new Policy's `before`
/// is `allow`. A decision with no recorded input is skipped and counted.
/// The built-in Environment rules and the plugin default are not part of
/// the comparison. Nothing is enforced or recorded. Needs Administer on the
/// org, as a draft does.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policy-test/replay",
    params(("org" = String, Path, description = "org")),
    request_body = PolicyReplayRequest,
    summary = "Replay a draft Policy over recorded decisions",
    responses(
        (status = 200, body = PolicyReplayResponse),
        (status = 400, description = "the draft does not compile"),
        (status = 403, description = "not an org admin"),
        (status = 404, description = "no such org Policy, or policies not configured")
    )
)]
pub(crate) async fn policy_test_replay(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<PolicyReplayRequest>,
) -> Result<Json<PolicyReplayResponse>, ApiError> {
    authorize_scoped(
        &st,
        &headers,
        Action::Administer,
        Some(&rbac_scope(&org, None)),
    )
    .await?;
    let store = store(&st)?;
    let policy = compiled_body(body.policy, Level::Org).await?;
    if let Some(id) = &body.policy_id {
        // The Policy being edited: an org Policy of this org, live or not.
        stored_at(store, &At::org(&org), id).await?;
    }
    let checkpoint = policy.checkpoint;
    let limit = body.limit.unwrap_or(MAX_REPLAY).clamp(1, MAX_REPLAY);
    let records = store
        .filtered_org_decisions(
            &org,
            limit,
            None,
            &DecisionFilter {
                checkpoint: Some(checkpoint),
                ..DecisionFilter::default()
            },
        )
        .await
        .map_err(store_api_error)?;
    let read = records.len();
    let policy_id = body.policy_id;
    let (changed, evaluated, skipped) = blocking(move || {
        let id = policy_id.clone().unwrap_or_default();
        let ir = draft_row(&org, id, policy)
            .compile()
            .expect("the draft compiled above");
        replay(checkpoint, &ir, policy_id.as_deref(), &records)
    })
    .await?;
    Ok(Json(PolicyReplayResponse {
        checkpoint: checkpoint.as_str().to_string(),
        read,
        evaluated,
        skipped,
        changed,
    }))
}
