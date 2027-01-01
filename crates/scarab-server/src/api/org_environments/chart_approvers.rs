//! Confirming a person the Helm chart names as an approver (ADR-0101 §4).
//! Someone who was not a member of the org when the chart first named them,
//! or who left it since, does not count by their name alone: whoever signs
//! in with a login first has it. An org admin says that this is the person.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::{Extension, Json};
use scarab_identity::security_event_kind::CHART_APPROVER_CONFIRMED;
use scarab_identity::{ApproverKind, NamedApproverEntry};
use serde::Deserialize;
use utoipa::ToSchema;

use super::{shown_environment, OrgEnvironmentDto};
use crate::api::groups::member_groups::org_admin;
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::base::people::ApproverKindDto;
use crate::govern::state::GovernState;
use crate::step_up::ops;
use crate::step_up::GuardCtx;

/// `POST /v1/orgs/{org}/environments/{env}/approvers/confirm` body.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfirmApproverRequest {
    /// The person's name as the chart writes it: the entry's `name` in
    /// `managed_by_chart.waiting`.
    pub name: String,
    /// The id of the person the page showed under that name (`person.id`).
    /// 409 when the name stands for somebody else by now.
    pub person: String,
}

/// Confirm that a person who signed in is the approver the Helm chart names.
/// Org admin, with a passkey confirmation that names the person. Recorded in
/// the org's security events (`chart_item.approver_confirmed`).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/environments/{env}/approvers/confirm",
    params(
        ("org" = String, Path, description = "org"),
        ("env" = String, Path, description = "environment name")
    ),
    request_body = ConfirmApproverRequest,
    summary = "Confirm a person the Helm chart names as an approver (step-up)",
    responses(
        (status = 200, body = OrgEnvironmentDto),
        (status = 403, description = "not an org admin, or `step_up_required`"),
        (status = 404, description = "no such Environment, the chart does not own it, or it has no such approver who waits"),
        (status = 409, description = "the name stands for somebody else than the person sent, or was confirmed meanwhile")
    )
)]
pub(crate) async fn confirm_environment_approver(
    State(st): State<GovernState>,
    Extension(guard): Extension<GuardCtx>,
    headers: HeaderMap,
    Path((org, env)): Path<(String, String)>,
    StrictJson(body): StrictJson<ConfirmApproverRequest>,
) -> Result<Json<OrgEnvironmentDto>, ApiError> {
    let caller = org_admin(&st, &headers, &org).await?;
    let store = st.chart_items.as_deref().ok_or(ApiError::NotFound)?;
    let environments = st.org_environments.as_deref().ok_or(ApiError::NotFound)?;
    let environment = environments
        .get_org_environment(&org, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    let person = shown_environment(&st, &environment)
        .await?
        .managed_by_chart
        .ok_or(ApiError::NotFound)?
        .waiting
        .into_iter()
        .find(|w| w.kind == ApproverKindDto::Person && w.name == body.name)
        .ok_or(ApiError::NotFound)?
        .person
        .filter(|p| p.id == body.person)
        .ok_or_else(|| {
            ApiError::Conflict(format!(
                "`{}` is not the person you were shown any more; reload and look again",
                body.name
            ))
        })?;
    caller
        .refuse_naming_itself(
            &st,
            &rbac_scope(&org, None),
            std::iter::once(person.id.as_str()),
        )
        .await?;
    guard
        .require(vec![format!(
            "`{}`{} can approve for environment `{env}`, as the approver `{}` of the Helm chart",
            person.handle,
            person
                .display_name
                .as_deref()
                .map(|n| format!(" ({n})"))
                .unwrap_or_default(),
            body.name
        )])
        .await?;
    let now = st.clock.now().await.0;
    let mut event = crate::step_up::event(
        CHART_APPROVER_CONFIRMED,
        &caller.principal.subject,
        caller.event_label(),
        Some(org.clone()),
        now,
    );
    event.op = Some(ops::ENVIRONMENT_APPROVER_CONFIRM.id.to_string());
    event.target = Some(env.clone());
    event.confirmation_id = guard.confirmation_id();
    event.session_hash = caller.session.as_ref().map(|s| s.id_hash.clone());
    event.detail = serde_json::json!({
        "approver": body.name,
        "person": person.handle,
        "person_id": person.id,
    });
    let approver = NamedApproverEntry {
        kind: ApproverKind::Person,
        name: body.name,
    };
    store
        .confirm_person(&org, &env, &approver, &person.id, now, &event)
        .await?;
    let environment = environments
        .get_org_environment(&org, &env)
        .await?
        .ok_or(ApiError::NotFound)?;
    Ok(Json(shown_environment(&st, &environment).await?))
}
