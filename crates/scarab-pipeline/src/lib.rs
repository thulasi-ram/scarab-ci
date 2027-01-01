//! # scarab-pipeline — pipeline authoring & compilation
//!
//! Pure domain crate (serde / serde_json / scarab-yaml / cel /
//! thiserror only — all pure-computation deps per ADR-0031; no I/O, no clock,
//! no RNG, no infra). Turns authored YAML
//! into a validated, versioned [`PipelineIr`] — the *real* DSL (ADR-0009); YAML
//! is merely one frontend.
//!
//! ## Submit-time, not run-time
//!
//! Compilation performs **static** matrix expansion (ADR-0023): the cartesian
//! product of a step's matrix is materialised into concrete steps at
//! [`compile_yaml`] time, so the run's DAG is fully known before it starts —
//! bounded state for the engine, a fully drawable graph for the UI, and complete
//! validation up front. Anything the author gets wrong (a cycle, a dangling
//! `needs`, an empty matrix dimension) is rejected here with diagnostics, never
//! discovered mid-run.
//!
//! `when:` guards are kept as raw CEL strings; binding/evaluation of CEL lives in
//! the [`cel`] submodule and is wired up by a later slice.
//!
//! ## Modules
//!
//! From the bottom layer up: [`diagnostic`] (the error type, and reading its
//! lines back), [`params`] (the interface types and launch-parameter
//! coercion), [`step`] and [`ir`] (the IR types and the rules about their
//! values), [`compile`] (YAML to IR: libraries, `invoke:` inlining, matrix
//! expansion), [`validate`] (the checks a compiled IR must pass, and lint),
//! and [`when`] (which pipelines and steps run for an event).

pub mod cel;
mod compile;
pub mod cron;
pub mod diagnostic;
pub mod event;
pub mod event_reads;
mod ir;
pub mod oci;
pub mod params;
pub mod render;
pub mod scope;
mod step;
mod validate;
mod when;

pub use render::condition::{
    decide_condition, decide_skip_when, skip_when_scope, ConditionDecision, SkipDecision,
};
pub use render::{
    decide_library_identities, decide_plugin_connections, decide_registry_auth, preview_image,
    render, render_inputs, Facts, Rendered, Results, StepStatuses, Templates,
};
pub use scope::{
    file_placements, reads_run_inputs, Binding, BoundValue, FilePlacement, Guard, InstanceSource,
    OutputSource, Scope, ScopeInputs,
};

pub use compile::limits::{
    MAX_COMPILED_IR_BYTES, MAX_COMPILED_STEPS, MAX_INVOKE_DEPTH, MAX_MATRIX_COMBINATIONS,
    MAX_MATRIX_COMBINATIONS_PER_COMPILE, MAX_MATRIX_EXCLUDES, MAX_MATRIX_EXCLUDE_CHECKS,
    MAX_SOURCE_BYTES,
};
pub use compile::permissions::{
    asked_permissions, permission_changes, AskedPermission, AskedPermissions, PermissionChange,
    PermissionChanges,
};
pub use compile::secret_inputs::old_secret_declarations;
pub use compile::{
    catalog_of, check_installed_library, compile_with_libraries, compile_yaml,
    compile_yaml_with_libs, cron_schedules_of, invoke_refs, is_library, triggers_of,
    unresolved_library_stubs, unresolved_plugin_gate_stubs, upstream_pipeline_of, CatalogFacts,
    InstalledLibrary, Libraries, MAX_LIBRARY_SOURCE_BYTES,
};
pub use diagnostic::PipelineError;
pub use ir::{
    cron_schedules, is_clone_library, library_name_error, library_name_last_part, retired_build,
    scarab_sets_env, stored_gate, upstream_follows, url_path_segment, Concurrency, PipelineIr,
    PipelineKind, RetiredBuild, StoredGateKeys, TriggerFilter, Triggers,
    BUILDKIT_PROCESS_SANDBOX_ENV, BUILD_LIBRARY_DOCS, FORK_PR_ENV, IR_VERSION,
    IR_VERSION_APPROVE_WHEN_OUTPUTS, IR_VERSION_BEFORE_APPROVAL, IR_VERSION_FILE_PARAMS,
    IR_VERSION_IDENTITY_TARGETS, IR_VERSION_INSTANCES, IR_VERSION_LIBRARY_PERMISSIONS,
    IR_VERSION_MATRIX_LISTS, IR_VERSION_MAX, IR_VERSION_PLUGIN_CONNECTIONS, IR_VERSION_SCOPED,
    IR_VERSION_SECRET_INPUTS, IR_VERSION_SECRET_MODIFIER, IR_VERSION_SKIP_WHEN, LIBRARY_NAME_MAX,
    LIBRARY_NAME_RULE, MAX_UPSTREAM_CHAIN, PROCESS_SANDBOX_RESULT, RETIRED_CLONE,
    RETIRED_DEPLOYMENTS, SCARAB_SET_ENV, SCARAB_SET_ENV_PREFIXES, SIDECAR_LOG_SEPARATOR,
    UPSTREAM_STATUSES,
};
pub use params::{
    file_input_text, is_hidden_char, secret_input_value, sent_secret, text_view, Interface,
    OutputSpec, ParamFormat, ParamSpec, ParamType, FILE_INPUT_HINT, FILE_PARAM_MAX_BYTES,
    MAX_FILE_INPUTS, MAX_FILE_PLACEMENTS, MAX_SECRET_INPUTS, SECRET_INPUT_MAX_BYTES,
};
pub use scope::{referenced_secret, ValueSource};
pub use step::{
    cloud_identity_credential_server_url, cloud_identity_credentials_file,
    cloud_identity_token_env, cloud_identity_token_file, default_profile, is_check_lane_name,
    is_cloud_identity_name, is_cloud_identity_target_name, is_env_var_name, is_secret_file_name,
    library_identity_env, profile_named, validate_profile_registry, AllowFailure, CacheSpec,
    ConnectionChoice, ExitCodes, ForgeToken, Gate, GrantPermission, HttpReady, IdentityRef, Invoke,
    LibraryPermissions, LibraryRequest, Matrix, MatrixDimension, NamedPermission, NamedProfile,
    Needs, OriginEntry, OriginKind, PermissionKey, PermissionKind, PlacementProfile,
    PlacementProfiles, PluginGateDef, PluginGateSpec, ProfileOnlyFor, ReadyProbe, RegistryAuth,
    Resources, RetentionProfile, Retry, RetryOn, Sandbox, SecretInputRef, SecretRef, ServiceSpec,
    SharedServiceSpec, StepSecurity, StepSpec, When, CHECK_LANE_NAME_MAX,
    CLOUD_IDENTITY_CREDENTIAL_SERVER_PORT, CLOUD_IDENTITY_DIR, CLOUD_IDENTITY_ENV_PREFIX,
    CLOUD_IDENTITY_SERVER_TOKEN_FILE, FORGE_TOKEN_FILE, FORGE_USERNAME_FILE,
    FORK_RUN_APPROVAL_GATE_KIND, LIBRARY_IDENTITY_ENV_PREFIX, MAX_ALLOWED_EXIT_CODE,
    MAX_ANY_EXIT_CODE, MAX_CHECK_LANES, MAX_CLOUD_IDENTITY_NAME_CHARS,
    MAX_PLUGIN_GATE_EXPIRES_AFTER_SECS, MAX_STEP_IDENTITIES, MAX_STEP_TIMEOUT_SECS,
    RESERVED_SECRET_FILES, SECRETS_DIR,
};
pub use validate::checks::secret_env_warnings;
pub use validate::interface::{check_gate_outputs, validate_gate_interface, MAX_GATE_OUTPUT_BYTES};
pub use validate::lint::{lint, script_template_severity, Severity};
pub use validate::validate;
pub use when::{
    changed_paths_unapplied, changed_paths_unapplied_with_params, matches_trigger,
    reads_changed_paths, GuardedOff,
};
