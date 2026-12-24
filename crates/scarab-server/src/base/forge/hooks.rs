//! The forge side of a Forgejo connection's webhooks (flow audit A1): where
//! a connection's hooks post, and putting one on a repository, signed with
//! the connection's own secret. What the server records of it is the
//! caller's: enabling a repository, its Register webhook action, the
//! startup move, a connection's re-sync, and a Project's move to another
//! connection (git-bug ea2fa30), which puts the new connection's hook on the
//! repository before the binding moves.

use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgePort, HookRegistration, RepoRef};
use scarab_secrets::{SecretError, SecretProvider};

use super::registry_words;
use super::webhook_secrets::{delete_webhook_secret, ensure_webhook_secret, webhook_secret};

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

/// Can only a forge running on this host deliver to `url`?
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

/// What a person is told when the secret store failed on a connection's
/// webhook secret; its error goes to the log.
fn secret_words(e: &SecretError) -> String {
    tracing::error!(error = %e, "a connection's webhook secret could not be read or changed");
    "the connection's webhook secret could not be read or stored. An operator finds the error in \
     the server's log"
        .to_string()
}

/// Put a hook posting to `conn`'s own endpoint, signed with its secret (made
/// now when it has none), on `repo` through `forge` (the connection's
/// adapter), and remove the repository's hooks posting to a
/// URL in `replaces`. The hook is made before any is removed, so a failure
/// leaves one that delivers. The answer is the reason it failed, for a
/// person.
///
/// A server that starts can move `conn` to another host meanwhile. It
/// deletes the secret before it commits the new URL, so the secret made here
/// can be a new one that the old host was just given. The URL is read again
/// for that, after the hook is made and once the move is committed, and such
/// a secret is deleted: the new host's hooks are never signed with it.
pub(crate) async fn put_hook(
    connections: &dyn ForgeConnectionStore,
    secrets: &dyn SecretProvider,
    forge: &dyn ForgePort,
    public_url: &str,
    conn: &ForgeConnection,
    repo: &RepoRef,
    replaces: Vec<String>,
) -> Result<(), String> {
    let secret = ensure_webhook_secret(secrets, &conn.id)
        .await
        .map_err(|e| secret_words(&e))?;
    let callback = connection_webhook_url(public_url, &conn.id);
    if is_loopback_callback(&callback) {
        tracing::warn!(
            callback = %callback,
            repo = %format!("{}/{}", repo.owner, repo.name),
            "registering a webhook whose callback is loopback: only a forge on \
             this host can ever deliver to it. Set SCARAB_PUBLIC_URL to the URL \
             the forge reaches Scarab on."
        );
    }
    let registered = forge
        .register_webhook(
            repo,
            &HookRegistration {
                callback_url: callback,
                secret: Some(secret.clone()),
                replaces,
            },
        )
        .await;
    // Also after an error: the host may have taken the request.
    let url = connections.settled_base_url(&conn.id).await.map_err(|e| {
        format!(
            "whether the connection still has its host is not known: {}",
            registry_words(&e)
        )
    })?;
    if url.is_some_and(|url| url != conn.base_url) {
        let stored = webhook_secret(secrets, &conn.id).await;
        if stored.map_err(|e| secret_words(&e))?.as_ref() == Some(&secret) {
            delete_webhook_secret(secrets, &conn.id)
                .await
                .map_err(|e| secret_words(&e))?;
        }
        return Err(
            "the connection moved to another host while its webhook was registered; register \
             it again"
                .into(),
        );
    }
    registered.map_err(|e| e.to_string())
}
