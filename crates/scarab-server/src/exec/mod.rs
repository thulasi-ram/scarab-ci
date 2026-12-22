//! What runs around a Step on the executor: the secret and forge-credential
//! executors, the redaction ledger, the Pod log tail, the infra observer,
//! Step Pod naming, retention of what a Step leaves behind, and what a launch
//! gives a Step less of than its Pipeline declares, the cloud identities a
//! Step may have, whether the org still gives a library the ones it chose,
//! the step credential exchange that serves a `certificate` one, and the
//! renewal of their credentials, and the startup check of BuildKit's process
//! sandbox.

pub mod build_sandbox;
pub mod cloud_identity;
pub mod forge_token;
pub mod identity_refresh;
pub mod infra_observer;
pub(crate) mod library_identity;
pub mod log_ledger;
pub mod log_tail;
pub mod retention;
pub mod secret_executor;
pub mod step_credential;
pub mod step_pods;
pub(crate) mod withheld;
