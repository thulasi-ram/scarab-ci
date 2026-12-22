//! What the checker returns: the outcome, the findings and what each
//! invariant looked at.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::finding::Finding;

/// The verdict's outcome. `just test chaos` exits 0, 1 and 3 for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Pass,
    /// At least one invariant does not hold.
    Fail,
    /// No invariant failed, but the scenario did not test what it names.
    Inconclusive,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Pass => "PASS",
            Outcome::Fail => "FAIL",
            Outcome::Inconclusive => "INCONCLUSIVE",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Verdict {
    /// `outcome == Pass`.
    pub pass: bool,
    pub outcome: Outcome,
    /// Why the scenario does not count as a test, when it does not.
    pub inconclusive: Vec<String>,
    pub checked_at_ms: i64,
    /// Every invariant that was evaluated, with the number of things it
    /// looked at (so "PASS" over nothing is visible).
    pub checked: BTreeMap<String, usize>,
    pub findings: Vec<Finding>,
    /// What I4 read back: per green Attempt, the objects in its snapshot
    /// closure and the bytes read from the bucket and hashed.
    pub snapshots: Vec<SnapshotSummary>,
    /// The Cache probe's lines (`crate::probes::cache::summary_lines`), set by the
    /// caller from the scenario file. No outcome reads them; C1 is judged
    /// in `evaluate`.
    #[serde(default)]
    pub cache: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotSummary {
    pub run: String,
    pub step: String,
    pub attempt: String,
    pub root: String,
    pub objects: usize,
    pub bytes_read: u64,
}
