//! What runs around a Step on the executor: the secret and forge-credential
//! executors, the redaction ledger, the Pod log tail, the infra observer,
//! Step Pod naming, retention of what a Step leaves behind, and what a launch
//! gives a Step less of than its Pipeline declares.

pub mod forge_token;
pub mod infra_observer;
pub mod log_ledger;
pub mod log_tail;
pub mod retention;
pub mod secret_executor;
pub mod step_pods;
pub(crate) mod withheld;
