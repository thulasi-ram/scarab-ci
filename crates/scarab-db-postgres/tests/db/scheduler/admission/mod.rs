//! Admission: which Runs of a project or a concurrency group start, and
//! which an older one gives way to.
//!
//! - [`concurrency`]: a group's single slot, `queue` and `cancel-in-progress`.
//! - [`fairness`]: the per-project and global caps, and priority.
//! - [`supersede`]: newest-wins on the same repo, ref and pipeline.
//! - [`replace_waiting`]: a newer Run of a `replace-waiting` group replacing
//!   older ones that have not reached their commit point (ADR-0092).

mod concurrency;
mod fairness;
mod replace_waiting;
mod supersede;
