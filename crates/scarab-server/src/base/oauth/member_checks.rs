//! Who checks a GitHub org's members (git-bug 14e1dd0): a sign-in, the
//! background listing, or nothing. Both the sign-in
//! ([`super::forge_orgs`]) and the listing ([`super::org_listing`]) decide
//! from these rules, without a call to the forge, so a sign-in on any
//! replica decides as the listing does.
//!
//! - On a host with at most [`SIGN_IN_CHECKS_UP_TO`] GitHub org
//!   connections, a sign-in asks about each org. On a busier host
//!   ([`busy_host`]) the listing lists each org it can serve
//!   ([`listing_serves`]), and a sign-in asks about the rest.
//! - An org whose members nothing can check ([`members_unchecked`]) fails
//!   closed on any host.

use scarab_forge::{installation_id_of, ForgeAdapters, ForgeConnection, ForgeKind};

/// A forge host with at most this many GitHub org connections is asked
/// about each of them at every sign-in; one with more is listed in the
/// background (git-bug 14e1dd0).
pub(super) const SIGN_IN_CHECKS_UP_TO: usize = 5;

/// Whether a host with `github_org_connections` GitHub org connections is
/// busy: more than [`SIGN_IN_CHECKS_UP_TO`], so its orgs are listed in the
/// background instead of asked about at each sign-in.
pub(super) fn busy_host(github_org_connections: usize) -> bool {
    github_org_connections > SIGN_IN_CHECKS_UP_TO
}

/// Whether the background listing can list an org served by `connections`:
/// each is a connection whose adapter can list org members (a GitHub App
/// connection pinned to an installation). Decided from the stored
/// connections and the server's App setting, without a call, so a sign-in
/// on any replica decides as the listing does; an org it does not serve is
/// checked at sign-in.
pub(super) async fn listing_serves(
    adapters: &dyn ForgeAdapters,
    connections: &[ForgeConnection],
) -> bool {
    for c in connections {
        match adapters.adapter_for_connection(c).await {
            Ok(adapter) if adapter.lists_org_members() => {}
            _ => return false,
        }
    }
    !connections.is_empty()
}

/// Whether nothing can check who is in the org connection `c` serves: it is
/// a GitHub App connection with no installation recorded. Without an
/// installation there is no token to ask GitHub with, at sign-in or in a
/// listing, so such an org counts nobody as a member but the connection's
/// own account (by id). Decided from the stored connection and whether the
/// server runs in App mode, without a call to the forge. In token mode every connection
/// can be checked with its own token.
pub(super) async fn members_unchecked(adapters: &dyn ForgeAdapters, c: &ForgeConnection) -> bool {
    c.kind == ForgeKind::GitHub
        && c.installation_id
            .or_else(|| installation_id_of(&c.id))
            .is_none()
        // A registered App's connection is in App mode whatever the
        // server runs (git-bug 0765b19). Otherwise `Ok(None)` only in token
        // mode: an `Err` (the App's key not readable) is still App mode,
        // and the org still cannot be checked.
        && (scarab_forge::github_app_of(c).is_some()
            || !matches!(adapters.github_app().await, Ok(None)))
}
