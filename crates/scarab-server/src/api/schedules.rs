//! A Project's cron schedules, read: what the cron scheduler
//! (`launch::schedules`) fires and what it last fired.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_engine::ScheduleFire;
use scarab_identity::Action;
use serde::Serialize;
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::ApiError;
use crate::state::AppState;

/// One schedule, with its Pipeline's last fire.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduleDto {
    /// The pipeline file, `.scarab/<name>.yaml`.
    pub pipeline: String,
    /// The cron expression as written, in UTC.
    pub schedule: String,
    /// The next slot, Unix milliseconds. The default branch is read again
    /// then; a schedule removed since does not fire.
    pub next_fire_at: i64,
    /// The default-branch commit this schedule was read from.
    pub source_sha: String,
    /// The Pipeline's last claimed slot, when it has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fire: Option<ScheduleFireDto>,
}

/// A claimed slot.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduleFireDto {
    /// The schedule that fired.
    pub schedule: String,
    /// The slot, Unix milliseconds.
    pub slot_at: i64,
    /// `pending`, `run`, `refused` (see the refused runs), `skipped` (its
    /// `when:` or step guards left nothing to run) or `missed` (the forge
    /// could not be read in time).
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
}

/// `GET /v1/repos/{org}/{repo}/schedules` body.
#[derive(Debug, Serialize, ToSchema)]
pub struct ScheduleListResponse {
    pub schedules: Vec<ScheduleDto>,
}

/// A Project's `on: cron:` schedules, as last read from its default branch,
/// with each one's next slot and its Pipeline's last fire. Read on the
/// Project.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/schedules",
    params(
        ("org" = String, Path, description = "org slug"),
        ("repo" = String, Path, description = "project (repo) name")
    ),
    summary = "The Project's cron schedules and their next and last fires",
    responses((status = 200, body = ScheduleListResponse))
)]
pub(crate) async fn list_schedules(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
) -> Result<Json<ScheduleListResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    authorize_scoped(&st, &headers, Action::Read, Some(&scope)).await?;
    let Some(store) = st.schedules.clone() else {
        return Ok(Json(ScheduleListResponse {
            schedules: Vec::new(),
        }));
    };
    let rows = store.project_schedules(&org, &repo).await?;
    let last: HashMap<String, ScheduleFire> = store
        .last_fires(&org, &repo)
        .await?
        .into_iter()
        .map(|f| (f.pipeline.clone(), f))
        .collect();
    let schedules = rows
        .into_iter()
        .map(|r| ScheduleDto {
            last_fire: last.get(&r.pipeline).map(|f| ScheduleFireDto {
                schedule: f.schedule.clone(),
                slot_at: f.slot_at.0,
                outcome: f.outcome.clone(),
                run_id: f.run_id.clone(),
            }),
            pipeline: r.pipeline,
            schedule: r.schedule,
            next_fire_at: r.next_fire_at.0,
            source_sha: r.source_sha,
        })
        .collect();
    Ok(Json(ScheduleListResponse { schedules }))
}
