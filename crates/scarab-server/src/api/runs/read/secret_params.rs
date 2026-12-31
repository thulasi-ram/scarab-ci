//! The secrets a Run was started with, as the Run page shows them (ADR
//! 0108): a name and a text made when the Run was created, never the value.

use scarab_engine::ports::SecretInput;
use serde::Serialize;
use utoipa::ToSchema;

/// One `type: secret` input of a Run.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunSecretParamDto {
    /// The input's name.
    pub name: String,
    /// What is shown in place of the value: its length, and for some values
    /// the last 4 characters.
    pub shown: String,
    /// The value was deleted, as the Run's files are after a while: a Step
    /// that uses it cannot run again.
    pub expired: bool,
}

impl From<SecretInput> for RunSecretParamDto {
    fn from(s: SecretInput) -> Self {
        Self {
            name: s.name,
            shown: s.shown,
            expired: !s.stored,
        }
    }
}
