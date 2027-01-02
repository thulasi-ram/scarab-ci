//! # scarab-forge — the source-forge port (GitHub/GitLab/…)
//!
//! Pure domain crate. Defines [`ForgePort`], the outbound port through which
//! the engine talks to a code host, plus the normalized event/model types.
//! Bodies are stubs; real impls live in adapter crates (e.g. `scarab-forge-github`).

mod access;
mod caps;
mod changed_paths;
pub mod conditional;
mod error;
mod event;
mod forge_kind;
mod port;
pub mod preflight;
mod pull_request;
mod refs;
mod registry;
mod status;

/// The shared **`ForgePort` contract-test suite** (ADR-0046): the behavioural
/// contract every adapter must pass, runnable against any implementation —
/// the fakes, the GitHub adapter (live-gated), the Forgejo adapter
/// (live-gated). Two real adapters plus this suite is what keeps future ones
/// (GitLab, Bitbucket) honest.
pub mod contract;

pub use access::{
    CheckoutCredential, Collaborator, ForgeTeam, Permissions, RegistryCredential, TeamMember,
};
pub use caps::{
    body_too_large, cap_status_description, cap_trigger_title, without_nul, CappedBody,
    ALLOWED_FAILURES_MAX, CHANGED_PATHS_MAX, COMPARE_BODY_MAX_BYTES, FORGE_BODY_MAX_BYTES,
    PUSH_COMPARE_COMMITS_MAX, STATUS_DESCRIPTION_MAX, TRIGGER_TITLE_MAX,
};
pub use changed_paths::{
    is_full_commit_id, is_zero_sha, push_deletes_ref, push_ids_answer, push_payload_paths,
    release_action_starts_runs, ChangedPaths, PathsUnknown, CHANGED_FILES_TIMEOUT_SECS,
};
pub use error::{error_body, ForgeError, ERROR_BODY_MAX_BYTES};
pub use event::{DelegationTrail, Event, TriggerKind, WebhookDelivery};
pub use forge_kind::ForgeKind;
pub use port::{
    repository_id_from, repository_identity_from, ForgeAccount, ForgePort, HookRegistration,
    RepoIdentityRead, RepoOwner,
};
pub use pull_request::{
    is_commit_sha, pull_request_action_starts_runs, pull_request_head_branch,
    pull_request_head_is_branch, pull_request_head_sha, pull_request_origin, PullRequestOrigin,
};
pub use refs::{
    encode_url_component, filter_refs, project_name_key, ref_name_path, repo_path_url, Commit,
    ForgeRef, RefKind, RepoRef,
};
pub use registry::declared::{
    DeclaredApplied, DeclaredConnection, DeclaredConnectionStore, DeclaredPlan, DeclaredRefusal,
    NotApplied, RegisteredConnection, WebhookSecretStore,
};
pub use registry::{
    derived_orgs, installation_id_of, is_reserved_org, reassigned, ConnectionChange, DeliveryIds,
    DeliveryPins, DeliveryRecord, DeliveryTry, ForgeAdapters, ForgeConnection,
    ForgeConnectionStore, ForgeIdRead, GivenRoles, OrgAssignView, OrgGivenRoles, RegistryError,
    RepoHook, ResolvedRepo, SharedHookCutoff, UnprovenReach, SHARED_HOOK_GRACE_MS,
};
pub use registry::{
    github_app_credential_ref, github_app_of, github_app_of_credential_ref, GithubAppDelete,
    GithubAppStore, RegisteredGithubApp,
};
pub use status::{Status, StatusState};
