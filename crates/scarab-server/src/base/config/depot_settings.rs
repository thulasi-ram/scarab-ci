//! Which settings the Data Depot (`--role workspace`) reads (git-bug 9615349).
//!
//! The Depot serves the workspace store and nothing else, so its config gate
//! reads the settings below and no other: a login provider, a plugin setting
//! or a connections file that is wrong or half set in its environment does
//! not stop it. The chart gives the Depot Pod these and no other key of the
//! server's Secret; `scripts/chart_render_check.sh` reads this list, and
//! fails when the Pod gets a `SCARAB_*` name that is not in it.

use crate::base::config::cli::Role;

/// Every `SCARAB_*` setting the Depot reads, clap's own included.
/// `scripts/chart_render_check.sh` reads the lines between the brackets: one
/// name on each.
pub const DEPOT_SETTINGS: &[&str] = &[
    "SCARAB_ROLE",
    "SCARAB_ADDR",
    "SCARAB_DATABASE_URL",
    "SCARAB_OBJECT_DIR",
    "SCARAB_LOG_FORMAT",
    "SCARAB_S3_BUCKET",
    "SCARAB_S3_ENDPOINT",
    "SCARAB_S3_REGION",
    "SCARAB_S3_ACCESS_KEY",
    "SCARAB_S3_SECRET_KEY",
    "SCARAB_CAS_CONCURRENCY",
    "SCARAB_WORKSPACE_TOKEN_SECRET",
    "SCARAB_WORKSPACE_DATA_DIR",
    "SCARAB_WORKSPACE_WARM_BUDGET_BYTES",
    "SCARAB_WORKSPACE_WARM_MIN_FREE_INODES_PERCENT",
    "SCARAB_DEPOT_BLOB_AUTHZ",
    "SCARAB_DEPOT_DATABASE_LOGIN",
];

/// The `SCARAB_*` names among `set`, the variables of the Depot's environment,
/// that the Depot ignores, sorted. Names only: a value can be a secret. Left
/// out are what the image sets for the server (`SCARAB_UI_DIR`), and the
/// addresses Kubernetes adds for each Service of the namespace
/// (`SCARAB_WORKSPACE_SERVICE_HOST`, `SCARAB_WORKSPACE_PORT_8080_TCP`, ...).
pub fn ignored_by_the_depot(set: impl IntoIterator<Item = String>) -> Vec<String> {
    let set: std::collections::BTreeSet<String> = set
        .into_iter()
        .filter(|name| name.starts_with("SCARAB_"))
        .collect();
    let services: Vec<&str> = set
        .iter()
        .filter_map(|name| name.strip_suffix("_SERVICE_HOST"))
        .collect();
    let of_a_service = |name: &str| {
        services.iter().any(|service| {
            name.strip_prefix(service).is_some_and(|rest| {
                rest == "_PORT" || rest.starts_with("_PORT_") || rest.starts_with("_SERVICE_")
            })
        })
    };
    set.iter()
        .filter(|name| {
            !DEPOT_SETTINGS.contains(&name.as_str())
                && *name != "SCARAB_UI_DIR"
                && !of_a_service(name)
        })
        .cloned()
        .collect()
}

/// `env` as `role` reads it: for the Depot, a setting it does not use is
/// unset, whatever the environment holds.
pub(super) fn settings_of(
    role: Role,
    env: impl Fn(&str) -> Option<String>,
) -> impl Fn(&str) -> Option<String> {
    move |key| match role {
        Role::Workspace if !DEPOT_SETTINGS.contains(&key) => None,
        _ => env(key),
    }
}
