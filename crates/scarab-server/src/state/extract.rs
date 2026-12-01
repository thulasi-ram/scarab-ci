//! Extractors that read the state: a step route's [`RunStep`].

use axum::extract::{FromRequestParts, Path};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use scarab_engine::RunId;

use crate::base::step_path::{resolve_step, RunStep};
use crate::state::AppState;

impl FromRequestParts<AppState> for RunStep {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Response> {
        let Path((run, segment)) = Path::<(String, String)>::from_request_parts(parts, st)
            .await
            .map_err(IntoResponse::into_response)?;
        let step = resolve_step(st.db.as_ref(), &RunId(run.clone()), segment)
            .await
            .map_err(IntoResponse::into_response)?;
        Ok(RunStep { run, step: step.0 })
    }
}
