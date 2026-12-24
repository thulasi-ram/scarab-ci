//! The Data Depot role (ADR-0061, ADR-0063): its service and its expiry
//! sweep, and this process's clients of it.

use std::sync::Arc;

use scarab_executor_k8s::workspace_token;
use scarab_workspace_client::WorkspaceClient;

use crate::base::config::WorkspaceServiceConfig;
use run_files::{fail_fast, unix_now, RunFileDepot};

/// `scarab-server depot repair-records`.
pub mod borrows;
mod bucket;
pub mod depot_expiry;
mod edges;
/// Storing a Run's file inputs in the Depot (ADR 0096).
pub mod run_files;
/// `scarab-server depot verify`.
pub mod verify;
/// `--role workspace`: the ADR-0061 workspace service. Its own router, its own
/// `/readyz`, and NO durable core — see the module docs.
pub mod workspaced;

/// Lifetime of the `browse`-scope workspace token this process mints for itself.
///
/// Short, because it is minted per request and never stored: the only thing the
/// window has to cover is one HTTP round trip to the workspace service plus clock
/// skew between the two Pods. Five minutes is generous for both and still means a
/// token captured off the wire is worthless almost immediately — unlike the
/// results token, which never expires at all (ADR-0061 D1.4 names that as one of
/// the three reasons this is a separate credential).
const BROWSE_TOKEN_TTL_SECS: i64 = 300;

/// The Depot clients this process holds, from the workspace service config
/// (both `None` without one):
///
/// - the Browse client (ADR-0061/0067): ONE client, two jobs. Its
///   `cache_only_cas` twin is the warm tier of the tiered READ handle;
///   held concretely it is also the executor's drain-rendezvous handle,
///   because reading a fence's drain record back (`drain_record`) is a
///   client capability, not a `Cas` port method. Its token is minted **per
///   request**, in `browse` scope, for this process's own use
///   (`workspace_token::browse_claims`): a token has an `exp`, so one minted
///   at boot would start 401-ing a day later from nothing anyone changed,
///   and one with no meaningful expiry would rebuild the results token's
///   wart that ADR-0061 D1.4 refused to inherit;
/// - the [`RunFileDepot`] that stores a Run's file inputs.
pub fn depot_clients(
    ws: Option<&WorkspaceServiceConfig>,
) -> (Option<Arc<WorkspaceClient>>, Option<RunFileDepot>) {
    let Some(ws) = ws else {
        return (None, None);
    };
    let secret = ws.token_secret.clone();
    let browse = WorkspaceClient::with_minted_token_tuned(
        ws.url.clone(),
        move || {
            workspace_token::mint(
                &secret,
                &workspace_token::browse_claims(unix_now() + BROWSE_TOKEN_TTL_SECS),
            )
        },
        fail_fast(),
    );
    let files = RunFileDepot::new(ws.url.clone(), ws.token_secret.clone());
    (Some(Arc::new(browse)), Some(files))
}
