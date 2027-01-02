//! `GET /v1/repos/{org}/{repo}/pipelines/recent-runs`: the recent Runs of
//! each pipeline of a repository, and what the caller ran there last. The
//! Run pipeline page's list reads it beside the catalog, which reads the
//! forge and says nothing about Runs.

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_engine::{HandStartedRun, PipelineRecentRun, RunStatus};
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::auth::authorize_scoped_caller;
use crate::base::error::ApiError;
use crate::base::run_facts::run_status_name;
use crate::state::AppState;

/// The most pipelines one answer holds.
const MAX_PIPELINES: u32 = 300;
/// The Runs of one pipeline: the bars of one row.
const RUNS_EACH: u32 = 10;
/// The fewest Runs that succeeded among them for "usually takes".
const USUAL_FROM: usize = 3;
/// How many of the caller's own Runs are looked through for the lists below.
const OWN_RUNS: u32 = 50;
/// The most of the caller's pipelines, and of their refs.
const OWN_SHOWN: usize = 5;

#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineRecentRunsResponse {
    /// The pipelines that have Runs, by the name its Runs carry, sorted. At
    /// most 300.
    pub pipelines: Vec<PipelineRecentRunsDto>,
    /// More pipelines have Runs: ask again with `after` the last one here.
    pub more: bool,
    /// The pipelines the caller started by hand last, newest first, at most
    /// five.
    pub your_pipelines: Vec<OwnPipelineDto>,
    /// The branches and tags the caller started a Run from last, newest
    /// first, at most five.
    pub your_refs: Vec<OwnRefDto>,
}

/// One pipeline's recent Runs.
#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineRecentRunsDto {
    /// The name its Runs carry as `pipeline`: a catalog entry's `run_name`,
    /// else its `name`.
    pub pipeline: String,
    /// Newest first, at most ten.
    pub runs: Vec<PipelineRecentRunDto>,
    /// The median duration of those that succeeded, in milliseconds. Absent
    /// with fewer than three.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usual_duration_ms: Option<i64>,
}

/// One recent Run of a pipeline. Each field is as in the repository's list
/// of Runs.
#[derive(Debug, Serialize, ToSchema)]
pub struct PipelineRecentRunDto {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_number: Option<i64>,
    pub status: String,
    pub created_at: i64,
    pub duration_ms: i64,
}

/// A pipeline the caller started by hand.
#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct OwnPipelineDto {
    /// The name its Runs carry.
    pub pipeline: String,
    /// When the caller last started it (epoch millis).
    pub at: i64,
}

/// A branch or tag the caller started a Run from.
#[derive(Debug, PartialEq, Eq, Serialize, ToSchema)]
pub struct OwnRefDto {
    /// The full ref name, such as `refs/heads/main`.
    pub git_ref: String,
    /// When the caller last started a Run from it (epoch millis).
    pub at: i64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecentRunsQuery {
    after: Option<String>,
}

/// List the recent Runs of each pipeline of a repository
///
/// The recent Runs of each pipeline of a repository, and the pipelines and
/// refs the caller used last. Read capability on the repository, as for its
/// list of Runs.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/pipelines/recent-runs",
    params(
        ("org" = String, Path, description = "org slug"),
        ("repo" = String, Path, description = "project (repo) name"),
        ("after" = Option<String>, Query, description = "only the pipelines whose name sorts after this one")
    ),
    responses((status = 200, body = PipelineRecentRunsResponse))
)]
pub(crate) async fn recent_runs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<RecentRunsQuery>,
) -> Result<Json<PipelineRecentRunsResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, Some(&scope)).await?;
    // One more than is answered, to say whether there are more.
    let mut pipelines = st
        .db
        .recent_runs_by_pipeline(
            &org,
            &repo,
            q.after.as_deref().unwrap_or_default(),
            MAX_PIPELINES + 1,
            RUNS_EACH,
        )
        .await?;
    let more = pipelines.len() > MAX_PIPELINES as usize;
    pipelines.truncate(MAX_PIPELINES as usize);
    let own = st
        .db
        .runs_started_by_hand(&org, &repo, caller.principal.handle(), OWN_RUNS)
        .await?;
    Ok(Json(PipelineRecentRunsResponse {
        pipelines: pipelines
            .into_iter()
            .map(|p| PipelineRecentRunsDto {
                usual_duration_ms: usual_duration(&p.runs),
                pipeline: p.pipeline,
                runs: p.runs.into_iter().map(Into::into).collect(),
            })
            .collect(),
        more,
        your_pipelines: latest(&own, |r| r.pipeline.as_deref())
            .into_iter()
            .map(|(pipeline, at)| OwnPipelineDto { pipeline, at })
            .collect(),
        your_refs: latest(&own, |r| {
            // A Run started at a commit names no branch to offer again.
            r.git_ref
                .as_deref()
                .filter(|g| g.starts_with("refs/heads/") || g.starts_with("refs/tags/"))
        })
        .into_iter()
        .map(|(git_ref, at)| OwnRefDto { git_ref, at })
        .collect(),
    }))
}

fn duration_ms(r: &PipelineRecentRun) -> i64 {
    (r.updated_at.0 - r.created_at.0).max(0)
}

impl From<PipelineRecentRun> for PipelineRecentRunDto {
    fn from(r: PipelineRecentRun) -> Self {
        PipelineRecentRunDto {
            duration_ms: duration_ms(&r),
            id: r.run.0,
            run_number: r.run_number,
            status: run_status_name(r.status).to_string(),
            created_at: r.created_at.0,
        }
    }
}

/// The median duration of the Runs of `runs` that succeeded, when there are
/// at least [`USUAL_FROM`].
fn usual_duration(runs: &[PipelineRecentRun]) -> Option<i64> {
    let mut took: Vec<i64> = runs
        .iter()
        .filter(|r| r.status == RunStatus::Succeeded)
        .map(duration_ms)
        .collect();
    took.sort_unstable();
    (took.len() >= USUAL_FROM).then(|| took[took.len() / 2])
}

/// The first [`OWN_SHOWN`] different values `of` finds in `runs` (newest
/// first), each with when its newest Run was created.
fn latest(
    runs: &[HandStartedRun],
    of: impl Fn(&HandStartedRun) -> Option<&str>,
) -> Vec<(String, i64)> {
    let mut out: Vec<(String, i64)> = Vec::new();
    for r in runs {
        let Some(value) = of(r) else { continue };
        if out.iter().all(|(seen, _)| seen != value) {
            out.push((value.to_string(), r.created_at.0));
            if out.len() == OWN_SHOWN {
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_engine::{RunId, Timestamp};

    /// Kills: the mean, which one long wait at a gate moves; a failed Run
    /// counted; and a duration "usual" from two Runs.
    #[test]
    fn the_usual_duration_is_the_median_of_three_or_more_that_succeeded() {
        let run = |status, took: i64| PipelineRecentRun {
            run: RunId("r".into()),
            run_number: None,
            status,
            created_at: Timestamp(100),
            updated_at: Timestamp(100 + took),
        };
        let ok = |took| run(RunStatus::Succeeded, took);
        assert_eq!(usual_duration(&[ok(5), ok(7)]), None);
        assert_eq!(
            usual_duration(&[ok(9000), ok(5), run(RunStatus::Failed, 1), ok(7)]),
            Some(7)
        );
    }
}
