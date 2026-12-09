//! The forge side of a Forgejo connection's webhooks (flow audit A1): where
//! a connection's hooks post, and putting one on a repository, signed with
//! the connection's own secret. What the server records of it is the
//! caller's: enabling a repository, its Register webhook action, the
//! startup move, a connection's re-sync, and a Project's move to another
//! connection (git-bug ea2fa30), which puts the new connection's hook on the
//! repository before the binding moves.

use scarab_forge::{ForgePort, HookRegistration, RepoRef};
use scarab_secrets::SecretProvider;

use super::webhook_secrets::ensure_webhook_secret;

/// The shared endpoint hooks posted to before each connection had its own.
pub(crate) fn shared_webhook_url(public_url: &str) -> String {
    format!("{}/webhooks/forgejo", public_url.trim_end_matches('/'))
}

/// Where `connection_id`'s hooks post.
pub(crate) fn connection_webhook_url(public_url: &str, connection_id: &str) -> String {
    format!(
        "{}/{}",
        shared_webhook_url(public_url),
        scarab_forge::encode_url_component(connection_id)
    )
}

/// Can only a forge running on *this very host* deliver to `url`?
///
/// The dev default for `SCARAB_PUBLIC_URL` is loopback, and a forge will happily
/// register a hook pointing at it — so the deployment looks healthy and the
/// deliveries go to the forge's own localhost forever. Worth a warning at the
/// moment the hook is created, which is the last point anyone is watching.
pub(crate) fn is_loopback_callback(url: &str) -> bool {
    let authority = url
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    // Strip userinfo, then the port — but not the colons inside a bracketed v6
    // literal (`[::1]:8080`).
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    host.eq_ignore_ascii_case("localhost")
        || host.eq_ignore_ascii_case("ip6-localhost")
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Put a hook posting to `connection_id`'s own endpoint, signed with its
/// secret (made now when it has none), on `repo` through `forge` (the
/// connection's adapter), and remove the repository's hooks posting to a
/// URL in `replaces`. The hook is made before any is removed, so a failure
/// leaves one that delivers. The answer is the reason it failed, for a
/// person.
pub(crate) async fn put_hook(
    secrets: &dyn SecretProvider,
    forge: &dyn ForgePort,
    public_url: &str,
    connection_id: &str,
    repo: &RepoRef,
    replaces: Vec<String>,
) -> Result<(), String> {
    let secret = ensure_webhook_secret(secrets, connection_id)
        .await
        .map_err(|e| format!("the connection's webhook secret could not be read or stored: {e}"))?;
    let callback = connection_webhook_url(public_url, connection_id);
    if is_loopback_callback(&callback) {
        tracing::warn!(
            callback = %callback,
            repo = %format!("{}/{}", repo.owner, repo.name),
            "registering a webhook whose callback is loopback: only a forge on \
             this host can ever deliver to it. Set SCARAB_PUBLIC_URL to the URL \
             the forge reaches Scarab on."
        );
    }
    forge
        .register_webhook(
            repo,
            &HookRegistration {
                callback_url: callback,
                secret: Some(secret),
                replaces,
            },
        )
        .await
        .map_err(|e| e.to_string())
}
