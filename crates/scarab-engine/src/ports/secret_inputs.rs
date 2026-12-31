//! Secret inputs (ADR 0108): the value a person typed for a Run's `type:
//! secret` input, sealed, beside the text people see in its place. The Run's
//! parameters hold neither.

use async_trait::async_trait;

use super::RetentionPeriods;
use crate::{DbError, RunId, Timestamp};

/// A secret input as a Run's creation stores it.
#[derive(Clone, PartialEq, Eq)]
pub struct NewSecretInput {
    /// The input's name.
    pub name: String,
    /// What people see: a length, and for some values the last characters.
    pub shown: String,
    /// The value, sealed for this Run and this name.
    pub sealed: Vec<u8>,
}

/// A secret input of a Run, without its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretInput {
    pub name: String,
    pub shown: String,
    /// The value is still stored. `false` once its period is over.
    pub stored: bool,
}

/// One stored value, to seal again under another key.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedSecretInput {
    pub run: RunId,
    pub name: String,
    pub sealed: Vec<u8>,
}

/// Each Run's secret inputs: written once while the Run is created, read when
/// a Step that names one launches.
#[async_trait]
pub trait SecretInputStore: Send + Sync {
    /// Record `run`'s secret inputs, every row or none. A second row for one
    /// name fails with [`DbError::Conflict`].
    async fn insert_secret_inputs(
        &self,
        run: &RunId,
        rows: &[NewSecretInput],
        now: Timestamp,
    ) -> Result<(), DbError>;

    /// `run`'s secret inputs by name; empty for a Run with none.
    async fn secret_inputs(&self, run: &RunId) -> Result<Vec<SecretInput>, DbError>;

    /// The sealed values of `run` that are still stored, `(name, sealed)` by
    /// name.
    async fn sealed_secret_inputs(&self, run: &RunId) -> Result<Vec<(String, Vec<u8>)>, DbError>;

    /// Runs that still hold a value and are due, as
    /// [`prunable_log_runs`](super::RetentionStore::prunable_log_runs) has it.
    /// A pinned Run is never due. A Run that ended while it was being created
    /// is due at once: no Step of it ever runs.
    async fn runs_with_due_secret_inputs(
        &self,
        now: Timestamp,
        periods: &RetentionPeriods,
        limit: u32,
    ) -> Result<Vec<RunId>, DbError>;

    /// Delete the values of `run` and keep the rest of the rows. How many
    /// went; 0 when the Run is no longer due, looked at again with its row
    /// locked, which a Rerun and a pin wait for.
    async fn delete_due_secret_inputs(
        &self,
        run: &RunId,
        now: Timestamp,
        periods: &RetentionPeriods,
    ) -> Result<u64, DbError>;

    /// At most `limit` stored values whose seal does not start with
    /// `seal_prefix`, in the order of `(run, name)` after `after`.
    async fn secret_inputs_not_sealed_with(
        &self,
        seal_prefix: &[u8],
        after: Option<(&RunId, &str)>,
        limit: u32,
    ) -> Result<Vec<SealedSecretInput>, DbError>;

    /// Store `sealed` in place of the value `old` holds. `false`, and nothing
    /// is written, when it holds another now or none.
    async fn reseal_secret_input(
        &self,
        old: &SealedSecretInput,
        sealed: &[u8],
    ) -> Result<bool, DbError>;
}
