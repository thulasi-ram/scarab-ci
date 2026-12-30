//! How long Runs keep one kind of file, as
//! [`RetentionStore`](super::RetentionStore) is asked with it.

/// How long after a Run ended one kind of its files is kept, by the retention
/// profile that its Pipeline names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetentionPeriods {
    /// For a Run that names no profile, or one that is not in `by_profile`.
    pub default_ms: i64,
    /// Each profile of the operator with its period. No name is there twice.
    pub by_profile: Vec<(String, i64)>,
}

impl RetentionPeriods {
    /// The same period for every Run.
    pub fn flat(ms: i64) -> Self {
        Self {
            default_ms: ms,
            by_profile: Vec::new(),
        }
    }

    /// The period of a Run that names `profile`.
    pub fn of(&self, profile: Option<&str>) -> i64 {
        self.by_profile
            .iter()
            .find(|(name, _)| Some(name.as_str()) == profile)
            .map_or(self.default_ms, |(_, ms)| *ms)
    }

    /// No Run has a shorter one.
    pub fn shortest(&self) -> i64 {
        self.all().fold(self.default_ms, i64::min)
    }

    /// No Run has a longer one.
    pub fn longest(&self) -> i64 {
        self.all().fold(self.default_ms, i64::max)
    }

    /// The files of a Run that ended at `ended_at` and names `profile`, with no
    /// keys yet, when its period is over at `clock`.
    pub fn files_due(
        &self,
        profile: Option<String>,
        ended_at: i64,
        clock: i64,
    ) -> Option<DueFiles> {
        let kept_ms = self.of(profile.as_deref());
        (ended_at <= clock - kept_ms).then_some(DueFiles {
            profile,
            kept_ms,
            object_keys: Vec::new(),
        })
    }

    fn all(&self) -> impl Iterator<Item = i64> + '_ {
        self.by_profile.iter().map(|(_, ms)| *ms)
    }
}

/// The files of one kind that a Run no longer keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueFiles {
    /// The profile that the Run names, also when the operator has none of that
    /// name.
    pub profile: Option<String>,
    /// The period that applied.
    pub kept_ms: i64,
    /// Where they are in the object store, read while the Run could not be
    /// reopened. An Attempt that starts later writes to other keys.
    pub object_keys: Vec<String>,
}

impl DueFiles {
    pub fn kept_days(&self) -> i64 {
        self.kept_ms / (24 * 60 * 60 * 1000)
    }
}
