//! The early deletion of one ended Run's files: what was asked for, what it
//! covers, and how far it is.

use std::collections::{BTreeMap, BTreeSet};

use crate::{AttemptId, RunId, RunStatus, StepId, Timestamp};

/// A kind of file that a Run leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RunFileKind {
    /// What its Steps and services printed.
    Logs,
    Artifacts,
    /// The Workspace Snapshots its Steps stored.
    Outputs,
    /// The files a person gave it, which go with its outputs.
    UploadedFiles,
    /// The secrets a person typed for it, which go with its outputs.
    SecretInputs,
}

impl RunFileKind {
    pub const ALL: [Self; 5] = [
        Self::Logs,
        Self::Artifacts,
        Self::Outputs,
        Self::UploadedFiles,
        Self::SecretInputs,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Artifacts => "artifacts",
            Self::Outputs => "outputs",
            Self::UploadedFiles => "uploaded_files",
            Self::SecretInputs => "secret_inputs",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// How far the deletion of one kind is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDeletionState {
    /// Nobody can read the files. None is deleted yet.
    Waiting,
    Deleting,
    /// A listing of the store showed that none is left; of secret inputs, no row.
    Finished,
}

impl FileDeletionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Deleting => "deleting",
            Self::Finished => "finished",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Waiting, Self::Deleting, Self::Finished]
            .into_iter()
            .find(|k| k.as_str() == s)
    }
}

/// One kind of a [`RunFileDeletion`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDeletionProgress {
    pub kind: RunFileKind,
    pub state: FileDeletionState,
    /// What the passes found in the bucket, each object once. All of it is gone when
    /// the kind is finished.
    pub objects: u64,
    pub bytes: u64,
    pub finished_at: Option<Timestamp>,
    /// Stored outputs that stay, as another Run needs them.
    pub kept: u64,
    /// Up to 5 of those Runs.
    pub needed_by: Vec<RunId>,
}

/// A person's request to delete files of an ended Run before their period is
/// over. From then on nobody reads what it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFileDeletion {
    pub id: String,
    pub run: RunId,
    pub requested_by: String,
    pub requested_at: Timestamp,
    pub reason: String,
    /// How the Run had ended then, and when.
    pub run_status: RunStatus,
    pub run_ended_at: Timestamp,
    /// Somebody had approved a Gate of it.
    pub approved_gate: bool,
    pub deploy_run: bool,
    /// The Attempts the Run had then, by Step.
    pub attempts: BTreeMap<String, BTreeSet<String>>,
    /// The highest Take of its shared services then.
    pub last_take: Option<i64>,
    /// When all kinds were.
    pub finished_at: Option<Timestamp>,
    /// Artifacts of these Attempts that were stored after the deletion was finished,
    /// and deleted by the look an hour later.
    pub late_objects: u64,
    /// Those that were asked for, in the order of [`RunFileKind::ALL`].
    pub kinds: Vec<FileDeletionProgress>,
}

/// What a read of a Run's files is about.
#[derive(Debug, Clone, Copy)]
pub enum FilesRead<'a> {
    /// A file the Run was given, which no later Attempt replaces.
    OfTheRun,
    /// What this Attempt of a Step left. `None`: it is not known which Attempt.
    Attempt(&'a StepId, Option<&'a AttemptId>),
    /// What a shared service of this Take printed.
    Take(i64),
}

impl RunFileDeletion {
    /// Whether this deletion closes the `kind` that `read` is about. While it is
    /// unfinished it closes all of the kind, as the Run has no later Attempt then.
    pub fn closes(&self, kind: RunFileKind, read: FilesRead<'_>) -> bool {
        if !self.kinds.iter().any(|k| k.kind == kind) {
            return false;
        }
        if self.finished_at.is_none() {
            return true;
        }
        match read {
            FilesRead::OfTheRun | FilesRead::Attempt(_, None) => true,
            FilesRead::Attempt(step, Some(attempt)) => self
                .attempts
                .get(&step.0)
                .is_some_and(|covered| covered.contains(&attempt.0)),
            FilesRead::Take(take) => self.last_take.is_some_and(|last| take <= last),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a deletion that closes the log of a later Attempt for good, one
    /// that opens the covered ones again once it is finished, and one that closes
    /// a kind nobody asked for.
    #[test]
    fn a_finished_deletion_closes_what_it_covers_and_no_later_attempt() {
        let (build, a1, a2) = (
            StepId("build".into()),
            AttemptId("a1".into()),
            AttemptId("a2".into()),
        );
        let mut d = RunFileDeletion {
            id: "d".into(),
            run: RunId("r".into()),
            requested_by: "ada".into(),
            requested_at: Timestamp(1),
            reason: "a token was printed".into(),
            attempts: BTreeMap::from([("build".into(), BTreeSet::from(["a1".into()]))]),
            run_status: RunStatus::Succeeded,
            run_ended_at: Timestamp(0),
            approved_gate: false,
            deploy_run: false,
            last_take: Some(1),
            finished_at: None,
            late_objects: 0,
            kinds: vec![FileDeletionProgress {
                kind: RunFileKind::Logs,
                state: FileDeletionState::Waiting,
                objects: 0,
                bytes: 0,
                finished_at: None,
                kept: 0,
                needed_by: Vec::new(),
            }],
        };
        let first = FilesRead::Attempt(&build, Some(&a1));
        let later = FilesRead::Attempt(&build, Some(&a2));
        let unknown = FilesRead::Attempt(&build, None);
        let logs = RunFileKind::Logs;
        assert!(d.closes(logs, later), "an unfinished one closes all");
        assert!(!d.closes(RunFileKind::Artifacts, first));
        d.finished_at = Some(Timestamp(2));
        for closed in [first, unknown, FilesRead::Take(1), FilesRead::OfTheRun] {
            assert!(d.closes(logs, closed), "{closed:?}");
        }
        for open in [later, FilesRead::Take(2)] {
            assert!(!d.closes(logs, open), "{open:?}");
        }
    }
}
