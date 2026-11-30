//! What the checker and the probes report: one invariant's finding and its
//! severity.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    /// The invariant does not hold: the verdict is FAIL.
    Fail,
    /// Reported, not counted: a known slow path or an ADR open question.
    Warn,
    Info,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub invariant: String,
    pub severity: Severity,
    pub detail: String,
}
