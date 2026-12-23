//! PluginApi (ADR-0086 §3, §4): a Plugin calls core **as one caller**,
//! through the public API's own routes and handlers, served on the
//! CredentialBroker's listener. It is the public contract on another
//! listener, never a private API.
//!
//! Every PluginApi request carries two things, and is refused without
//! either:
//!
//! - the installation's projected ServiceAccount token for the audience
//!   `scarab-api` (`Authorization: Bearer …`), mapped to an enabled
//!   installation whose approved manifest registers an endpoint (it runs as
//!   `trusted_service`);
//! - a **DelegatedCallerHandle** ([`DELEGATED_CALLER_HANDLE_HEADER`]): the
//!   opaque value core gave the Plugin with the request it is serving. The
//!   installation token alone never acts as anyone.
//!
//! A handle is bound to one installation and its org, one caller
//! PrincipalToken and the ApiOperations it may use, and it expires. On every
//! call the middleware (`api::plugin::api`), before any handler runs:
//!
//! 1. proves the installation and reads its kill switch; it must register
//!    an endpoint, and its image must still be of a publisher the operator
//!    lists **now** ([`crate::plugin::policy::check_trusted_service`]): delisting a
//!    publisher refuses PluginApi at once, though it does not stop the Pod;
//! 2. finds the handle by its SHA-256 and checks it belongs to that
//!    installation and its org, has not expired and was heartbeated
//!    recently;
//! 3. re-reads the caller's PrincipalToken: live, an `oauth` token whose
//!    scope is the installation's org, whose audience is one of this
//!    installation's endpoint URLs and whose grant is for this installation;
//! 4. journals the call, with a request id the server mints (no journal
//!    row, no call: 503); every refusal from here on finishes that row with
//!    its status;
//! 5. checks the route's ApiOperation is in the handle's operations, in the
//!    token's own operation list (fail-closed, as `authenticate` checks every
//!    token), in some endpoint operation's `may` of the installed manifest,
//!    and one a delegated call can use at all ([`ops::delegable`]);
//! 6. takes one of the installation's broker permits (the read proxy's
//!    budget) and holds it until the response body ends, then one call, and
//!    one write for an operation that is not a read, from the handle's
//!    counters in one conditional UPDATE that refuses at zero;
//! 7. runs the route with the caller set for `authenticate`, which then
//!    builds the narrowed [`Caller`](crate::auth::Caller) from the token, as a replayed
//!    StepUpConfirmationRequest does, and finishes the journal row.
//!
//! The handler then runs its usual authorization against the caller's live
//! role. A delegated call never raises or satisfies a step-up
//! (`step_up::require` refuses it), so no operation that can need one is
//! served here, and no path lets it approve a gate.
//!
//! **Limits.** A handle's calls and writes are counted in Postgres, so they
//! hold across replicas. The broker permits are counted per replica, as the
//! read proxy's are. The ADR's request rates per caller and per installation
//! are not built here: the endpoint that takes outside requests counts them,
//! per replica too. The handles and the journal live on the broker's own
//! pool; the route handlers a delegated call runs read and write through the
//! main pool, as the public API does.
//!
//! **Which routes.** Only routes whose ApiOperation a handle could name
//! ([`crate::step_up::ops::delegable`]), and never the three gate routes the
//! broker already serves to a plugin that resolves gates (they keep
//! authenticating the installation alone, as before).

use sha2::{Digest, Sha256};

use scarab_identity::PrincipalToken;
use scarab_plugin::{
    DelegatedCallStore, DelegatedCallerHandle, PluginInstallation,
    DELEGATED_CALLER_HANDLE_MAX_CALLS, DELEGATED_CALLER_HANDLE_MAX_LIFETIME_MS,
};

use crate::base::error::ApiError;
use crate::plugin::policy::PluginPolicy;
use crate::step_up::ops::{self};
use scarab_engine::Clock;

/// The header a Plugin presents its DelegatedCallerHandle in.
pub const DELEGATED_CALLER_HANDLE_HEADER: &str =
    scarab_plugin::PLUGIN_DELEGATED_CALLER_HANDLE_HEADER;

/// The prefix of a handle's value, so a secret scanner can be taught it.
pub const DELEGATED_CALLER_HANDLE_PREFIX: &str = "scarab_dch_";

/// The broker routes a plugin that resolves gates already calls with its
/// installation token alone (ADR-0076 §7). PluginApi never serves them.
pub(crate) const PLUGIN_GATE_PATHS: [&str; 3] = [
    "/v1/orgs/{org}/gates",
    "/v1/runs/{id}/gates/{step}/release",
    "/v1/runs/{id}/gates/{step}/note",
];

/// Is the route `path` with operation `op` served on PluginApi?
pub(crate) fn served(path: &str, op: &ops::Op) -> bool {
    ops::delegable(op).is_ok() && !PLUGIN_GATE_PATHS.contains(&path)
}

/// The SHA-256 (hex) a handle's value is stored under.
pub fn delegated_caller_handle_hash(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Mint a DelegatedCallerHandle, kept in `store` (`None`: 404), for `token`'s owner, for one request
/// `installation` serves that matched the endpoint operations named
/// `operation_names` (`<path>/<operation>`, ADR-0086 §3). The names are
/// resolved in the installation's approved manifest; an unknown one is
/// refused. The installation must be enabled and `trusted_service`, its
/// publisher still listed, and the token live and scoped to the
/// installation's org. The handle's operations are the union of the
/// operations' `may`, narrowed to [delegable](ops::delegable) ones and to the
/// token's own list when it has one; its writes the sum of their `writes`;
/// its calls [`DELEGATED_CALLER_HANDLE_MAX_CALLS`]; its life at most
/// [`DELEGATED_CALLER_HANDLE_MAX_LIFETIME_MS`] and never past the token's.
/// Returns the value to hand the Plugin (shown nowhere else) and the stored
/// handle.
///
/// For the endpoint that forwards outside requests to a Plugin (step 7):
/// it accepts only an `oauth` token whose audience equals, byte for byte,
/// the canonical URL of the endpoint the request came to (PluginApi checks
/// the audience's path again on every call); it heartbeats the handle
/// ([`DelegatedCallStore::heartbeat_delegated_caller_handle`]) at least
/// every 60 seconds while the inbound connection is open, and deletes it
/// ([`DelegatedCallStore::delete_delegated_caller_handle`]) when the
/// connection closes; and it calls
/// [`crate::plugin::policy::check_trusted_service`] before forwarding anything.
pub async fn mint_delegated_caller_handle(
    store: Option<&dyn DelegatedCallStore>,
    policy: &PluginPolicy,
    clock: &dyn Clock,
    installation: &PluginInstallation,
    token: &PrincipalToken,
    operation_names: &[&str],
) -> Result<(String, DelegatedCallerHandle), ApiError> {
    let store = store.ok_or(ApiError::NotFound)?;
    if installation.state != scarab_plugin::InstallationState::Enabled {
        return Err(ApiError::Denied(format!(
            "plugin installation `{}` is killed",
            installation.name
        )));
    }
    crate::plugin::policy::check_trusted_service(
        policy,
        &installation.manifest,
        &installation.image,
    )?;
    let now = clock.now().await.0;
    if !token.is_live(now)
        || token.owner_subject.is_empty()
        || token.scope.org() != installation.org
    {
        return Err(ApiError::Unauthorized);
    }
    let declared = installation.manifest.endpoint_operations();
    let mut operations: Vec<String> = Vec::new();
    let mut writes: u32 = 0;
    for name in operation_names {
        let Some((_, op)) = declared.iter().find(|(n, _)| n.as_str() == *name) else {
            return Err(ApiError::BadRequest(format!(
                "plugin installation `{}` declares no endpoint operation `{name}`",
                installation.name
            )));
        };
        for id in &op.may {
            let delegable = ops::by_id(id).is_some_and(|o| ops::delegable(o).is_ok());
            if delegable && token.admits_operation(Some(id.as_str())) && !operations.contains(id) {
                operations.push(id.clone());
            }
        }
        writes = writes.saturating_add(op.writes);
    }
    operations.sort();
    let value = format!("{DELEGATED_CALLER_HANDLE_PREFIX}{}", random_secret());
    let handle = DelegatedCallerHandle {
        id: uuid::Uuid::new_v4().to_string(),
        installation_id: installation.id.clone(),
        org: installation.org.clone(),
        token_id: token.id.clone(),
        operations,
        writes_left: writes,
        calls_left: DELEGATED_CALLER_HANDLE_MAX_CALLS,
        created_at: now,
        heartbeat_at: now,
        expires_at: now
            .saturating_add(DELEGATED_CALLER_HANDLE_MAX_LIFETIME_MS)
            .min(token.expires_at),
    };
    store
        .put_delegated_caller_handle(&handle, &delegated_caller_handle_hash(&value))
        .await
        .map_err(crate::plugin::store::plugin_store_api_error)?;
    Ok((value, handle))
}

/// 32 bytes of CSPRNG, base64url without padding.
fn random_secret() -> String {
    use base64::Engine as _;
    use rand::RngCore as _;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A manifest's `may` is refused for anything off the closed list,
    /// whatever its step-up class: an Exempt write (a Policy, a kill), an
    /// account read, an inline Run, as well as a crown jewel or the debug
    /// shell.
    #[test]
    fn only_the_listed_operations_are_delegable() {
        for id in [
            "gate.approve",
            "step.debug_pod",
            "step.attach",
            "token.mint_own",
            "token.revoke",
            "policy.create",
            "plugin.kill",
            "plugin.uninstall",
            "run.create",
            "run.snapshots_pin",
            "account.read",
            "settings.read",
            "gate.release_external",
            "step.results_ingest",
            "auth.login",
            "server.read",
        ] {
            let op = ops::by_id(id).unwrap_or_else(|| panic!("`{id}` is an operation"));
            assert!(ops::delegable(op).is_err(), "`{id}` is delegable");
        }
        for id in ops::DELEGABLE_OPERATIONS {
            let op = ops::by_id(id).unwrap_or_else(|| panic!("`{id}` is an operation"));
            assert_eq!(ops::delegable(op), Ok(()), "{id}");
        }
    }
}
