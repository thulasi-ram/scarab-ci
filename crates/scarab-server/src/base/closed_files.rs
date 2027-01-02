//! Files of a Run that an admin has had deleted before their retention ended.
//! Every read of a Run's logs, artifacts, stored outputs and uploaded files asks
//! here first, before it looks at an index, the bucket or the Data Depot, whose
//! disk can have a copy for days.

use scarab_engine::{
    AttemptId, Db, DbError, FilesRead, RunFileDeletion, RunFileKind, RunId, StepId, StepRun,
};

use crate::base::error::ApiError;

/// The early deletions of one Run.
pub(crate) struct ClosedFiles(Vec<RunFileDeletion>);

impl ClosedFiles {
    pub(crate) async fn of(db: &dyn Db, run: &RunId) -> Result<Self, DbError> {
        Ok(Self(db.run_file_deletions(run).await?))
    }

    fn closing(&self, kind: RunFileKind, read: FilesRead<'_>) -> Option<&RunFileDeletion> {
        self.0.iter().find(|d| d.closes(kind, read))
    }

    /// Whether the deletion covers what `attempt` of `step` left of `kind`.
    pub(crate) fn closes(&self, kind: RunFileKind, step: &StepId, attempt: &AttemptId) -> bool {
        let read = FilesRead::Attempt(step, Some(attempt));
        self.closing(kind, read).is_some()
    }

    /// 410 when `read` is about files that an admin has had deleted.
    pub(crate) fn refuse(&self, kind: RunFileKind, read: FilesRead<'_>) -> Result<(), ApiError> {
        match self.closing(kind, read) {
            None => Ok(()),
            Some(deletion) => Err(ApiError::Gone(said(deletion, kind))),
        }
    }

    /// [`refuse_all_in`](Self::refuse_all_in) of all Steps of `run`, which has ended.
    pub(crate) async fn refuse_all_of(
        &self,
        db: &dyn Db,
        run: &RunId,
        kind: RunFileKind,
    ) -> Result<(), ApiError> {
        if self.closing(kind, FilesRead::OfTheRun).is_none() {
            return Ok(());
        }
        self.refuse_all_in(kind, &db.steps_of_run(run).await?)
    }

    /// 410 when `steps` of an ended Run have nothing of `kind` left to read: a
    /// deletion goes on, or one covers every Attempt they have.
    pub(crate) fn refuse_all_in(
        &self,
        kind: RunFileKind,
        steps: &[StepRun],
    ) -> Result<(), ApiError> {
        let Some(deletion) = self.closing(kind, FilesRead::OfTheRun) else {
            return Ok(());
        };
        let later = steps
            .iter()
            .flat_map(|s| s.attempts.iter().map(|a| (&s.step, &a.id)))
            .any(|(step, attempt)| !self.closes(kind, step, attempt));
        if later {
            return Ok(());
        }
        Err(ApiError::Gone(said(deletion, kind)))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// What a deletion of `kind` says to somebody who wants to read it.
pub(crate) fn said(deletion: &RunFileDeletion, kind: RunFileKind) -> String {
    let what = match kind {
        RunFileKind::Logs => "logs",
        RunFileKind::Artifacts => "artifacts",
        RunFileKind::Outputs => "stored outputs",
        RunFileKind::UploadedFiles => "uploaded files",
        RunFileKind::SecretInputs => "secret inputs",
    };
    let day = chrono::DateTime::from_timestamp_millis(deletion.requested_at.0)
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    format!(
        "an admin deleted these {what} on {day}, before their retention ended: \
         /v1/runs/{}/file-deletions says who and why",
        deletion.run.0
    )
}
