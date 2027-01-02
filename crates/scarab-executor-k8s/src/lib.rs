//! Kubernetes adapter for the [`scarab_engine::Executor`] port (ADR-0004).
//!
//! Each Step runs as **one bare Pod** with `restartPolicy: Never` — a clean,
//! individually-addressable, re-creatable object. The orchestrator owns retries
//! (ADR-0020); this adapter only creates the Pod, reflects its status, and
//! deletes it on cancel. `launch` is **idempotent on the step's fence**: the Pod
//! name is derived deterministically from `{run, step, attempt}`, so a relaunch
//! after a control-plane crash re-attaches to the existing Pod rather than
//! starting a second one (the double-effect guard, ADR-0021).
//!
//! The modules, from the bottom layer up: [`names`] (what Scarab calls the
//! objects and keys of a step Pod), [`resources`], [`strategic_merge`],
//! [`placement`] and [`overlay`] (the operator's and the author's layers),
//! [`admission`] (reading the API server's refusals), [`pod`] (building the
//! Pod), [`status`] (reading its status back), [`drain`] (the workspace drain's
//! verdicts) and [`executor`] (the [`K8sExecutor`] that drives all of them).

mod admission;
mod author_overlay;
pub mod cache_home;
mod drain;
mod executor;
mod names;
mod overlay;
mod placement;
mod pod;
mod resources;
mod status;
mod strategic_merge;
#[cfg(test)]
mod test_support;
/// The workspace token codec (ADR-0061): minted here for a Step Pod, verified
/// by the workspace service. Mint and verify live in ONE module on purpose —
/// the results token's message format is duplicated across two crates and that
/// is a standing drift hazard, not a pattern to copy.
pub mod workspace_token;

pub use author_overlay::{
    author_overlay_refusals, AuthorOverlayConfig, AUTHOR_OVERLAY_FIELDS, DEFAULT_AUTHOR_LABEL_KEYS,
    RESERVED_METADATA_PREFIXES,
};
pub use executor::attach::{AttachIo, StepAttacher};
pub use executor::attempt_watch::AttemptFence;
pub use executor::debug::{DebugLauncher, DebugPod};
pub use executor::logs::has_value_ledger_label;
pub use executor::managed::{
    run_label_value, ManagedKind, ManagedObject, ManagedPage, MANAGED_BY_SELECTOR,
};
pub use executor::sandbox_check::ProcessSandboxCheck;
pub use executor::workspace::artifact_prefix;
pub use executor::{K8sExecutor, KUBE_READ_TIMEOUT, LOG_FOLLOW_READ_TIMEOUT};
pub use names::{pod_name, VALUE_LEDGER_LABEL};
pub use placement::{
    PlacementConfig, PrivilegedPlacement, RunProject, SharedServiceAccount, StepAsks, TakenFromStep,
};
pub use pod::credential_server::DEFAULT_CREDENTIAL_SERVER_IMAGE;
pub use pod::secrets::{
    FORGE_SECRETS_MOUNT_PATH, FORGE_TOKEN_KEY, FORGE_USERNAME_KEY, SECRETS_DIR_ENV,
};
pub use pod::services::{build_network_policy, build_service, build_service_pod};
pub use pod::workspace::{
    eager_fetch_total, sandbox_is_launchable, workspace_feed_is_satisfiable, ARTIFACTS_MOUNT_PATH,
    DEFAULT_STEP_TIMEOUT_SECS, DEFAULT_WSFETCH_IMAGE, WORKSPACE_MOUNT_PATH,
    WORKSPACE_TERMINATION_GRACE_SECS,
};
pub use pod::{build_pod, ResultsEgress, WorkspaceFetch};
pub use status::{
    pod_infra_condition, pod_state, DEFAULT_UNSCHEDULABLE_GRACE_SECS, NUMERIC_USER_HINT,
};
