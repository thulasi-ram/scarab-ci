//! The rows the checker gathers from Postgres and the cluster after a run.

#[derive(Debug, Clone, Default)]
pub struct RunRow {
    pub id: String,
    pub status: String,
    pub creating: bool,
}

#[derive(Debug, Clone)]
pub struct EventRow {
    pub run: String,
    pub seq: i64,
    pub at: i64,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Default)]
pub struct AttemptRow {
    pub run: String,
    pub step: String,
    pub attempt: String,
    pub outcome: Option<String>,
    pub output_snapshot: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct StepRow {
    pub run: String,
    pub step: String,
    pub status: String,
    pub output_snapshot: Option<String>,
    pub evidence_attempt: Option<String>,
}

/// The result of walking one green Attempt's snapshot closure.
#[derive(Debug, Clone, Default)]
pub struct SnapshotCheck {
    pub run: String,
    pub step: String,
    pub attempt: String,
    pub root: String,
    pub objects: usize,
    pub bytes: u64,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PackRow {
    pub pack_key: String,
    pub fence_key: String,
    pub committed: bool,
    /// Unix seconds (`depot_packs.created_at`).
    pub created_at: i64,
    pub bytes: i64,
    /// HEAD result: `Ok(size)` or the error.
    pub object: Result<u64, String>,
}

#[derive(Debug, Clone, Default)]
pub struct LiveObject {
    pub kind: String,
    pub name: String,
    pub run: Option<String>,
    pub phase: Option<String>,
}
