//! Starting a Run: reading the pipeline, admission, persisting the Run, and
//! the triggers that start one (a forge event, a dispatch, a schedule, an
//! upstream Run).

pub mod admission;
pub mod connections;
pub mod dispatch;
pub mod file_inputs;
pub mod followups;
pub mod forge_status;
mod given_inputs;
pub mod governance;
pub mod library_permissions;
pub mod origin;
pub mod persist;
pub mod ports;
pub mod repo_identity;
pub mod schedules;
pub mod secret_inputs;
pub mod trigger;
