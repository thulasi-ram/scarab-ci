//! Each Forgejo connection's own webhook secret and endpoint (flow audit A1).
//!
//! A Forgejo connection's hooks post to `/webhooks/forgejo/{connection id}`,
//! signed with a secret only that connection has, and that endpoint takes a
//! delivery only for a repository bound through the connection. Before, one
//! server-wide secret verified every Forgejo delivery at `/webhooks/forgejo`,
//! and Scarab gave it to every Forgejo host an org admin connected: any of
//! them could sign a push naming another org's repository.
//!
//! The secret is made when the connection is created, kept in the secret
//! store beside the connection's credential, read by nothing but the
//! endpoint and hook registration, and removed with the connection. Hooks
//! made before (on the shared endpoint) are moved at the server's start
//! ([`crate::serve::forgejo_hook_move`]). Registering a bound repo's
//! webhook (enabling it, its Register webhook action, a connection's
//! re-sync) goes through [`try_register_webhook`].

use scarab_forge::{
    ForgeConnection, ForgeConnectionStore, ForgePort, HookRegistration, RepoHook, RepoRef,
};
use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};

use crate::base::connections_config::connection_adapter;
use crate::base::orgs::FORGE_CREDENTIALS_ORG;
use crate::state::AppState;

/// Random bytes in a connection's webhook secret (sent hex-encoded).
const SECRET_BYTES: usize = 32;

fn scope() -> SecretScope {
    SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.to_string(),
    }
}

/// The key, in [`FORGE_CREDENTIALS_ORG`], of `connection_id`'s webhook secret.
fn secret_key(connection_id: &str) -> String {
    format!("{connection_id}-webhook-secret")
}

/// `connection_id`'s webhook secret, or `None` when it has none. A stored
/// empty value is none: a zero-length HMAC key is no secret.
pub(crate) async fn webhook_secret(
    secrets: &dyn SecretProvider,
    connection_id: &str,
) -> Result<Option<String>, SecretError> {
    match secrets.get(&scope(), &secret_key(connection_id)).await {
        Ok(secret) => String::from_utf8(secret.value)
            .map(|s| Some(s).filter(|s| !s.is_empty()))
            .map_err(|_| SecretError::Backend("a webhook secret is not UTF-8".into())),
        Err(SecretError::NotFound) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `connection_id`'s webhook secret, made and stored now when it has none:
/// [`SECRET_BYTES`] from the operating system's generator, hex-encoded.
///
/// The connection's create makes it, and the startup move makes it for a
/// connection from before (or one an older server created during a rolling
/// upgrade). The store has no create-if-absent, so what is stored is read
/// back and returned; two writers at once could still each register a hook
/// with their own value, and the loser's deliveries are refused until its
/// webhook is registered again.
pub(crate) async fn ensure_webhook_secret(
    secrets: &dyn SecretProvider,
    connection_id: &str,
) -> Result<String, SecretError> {
    if let Some(secret) = webhook_secret(secrets, connection_id).await? {
        return Ok(secret);
    }
    let mut bytes = [0u8; SECRET_BYTES];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    secrets
        .put(
            &scope(),
            Secret {
                key: secret_key(connection_id),
                value: to_hex(&bytes).into_bytes(),
            },
        )
        .await?;
    webhook_secret(secrets, connection_id)
        .await?
        .ok_or(SecretError::NotFound)
}

/// Remove `connection_id`'s webhook secret; one already gone is not an error.
pub(crate) async fn delete_webhook_secret(
    secrets: &dyn SecretProvider,
    connection_id: &str,
) -> Result<(), SecretError> {
    match secrets.delete(&scope(), &secret_key(connection_id)).await {
        Ok(()) | Err(SecretError::NotFound) => Ok(()),
        Err(e) => Err(e),
    }
}

/// How long a connection's webhook secret, once read, answers its
/// endpoint without a read of the store.
const HOOK_SECRET_TTL: std::time::Duration = std::time::Duration::from_secs(60);

/// Connections whose secret the cache holds at most; past it the cache
/// starts again empty.
const HOOK_SECRET_CAP: usize = 1024;

/// The webhook secrets of Forgejo connections this replica read in the
/// last [`HOOK_SECRET_TTL`] (review RT-L4). A post to
/// `/webhooks/forgejo/{id}` is unauthenticated until its signature is
/// checked, and each one read the connection and decrypted its secret, so
/// a client could make the server do that in a loop. Only a secret found
/// for a Forgejo connection is kept, so the entries are bounded by the
/// connections there are (and by [`HOOK_SECRET_CAP`]). A connection's
/// delete drops its entry on this replica; on another, a deleted
/// connection's secret is used for at most the TTL, and its deliveries
/// then reach no repository.
#[derive(Clone, Default)]
pub(crate) struct HookSecretCache {
    entries: std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, (String, std::time::Instant)>>,
    >,
}

impl HookSecretCache {
    /// `connection_id`'s secret, when read less than the TTL ago.
    pub(crate) fn get(&self, connection_id: &str) -> Option<String> {
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries
            .get(connection_id)
            .filter(|(_, at)| at.elapsed() < HOOK_SECRET_TTL)
            .map(|(secret, _)| secret.clone())
    }

    pub(crate) fn put(&self, connection_id: &str, secret: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.len() >= HOOK_SECRET_CAP && !entries.contains_key(connection_id) {
            entries.clear();
        }
        entries.insert(
            connection_id.to_string(),
            (secret.to_string(), std::time::Instant::now()),
        );
    }

    pub(crate) fn forget(&self, connection_id: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.remove(connection_id);
    }
}

fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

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

/// What registering a Forgejo hook reads and writes.
pub(crate) struct HookPorts<'a> {
    pub connections: &'a dyn ForgeConnectionStore,
    pub secrets: &'a dyn SecretProvider,
    /// The adapter of the connection the hook is for.
    pub forge: &'a dyn ForgePort,
    pub public_url: &'a str,
}

/// Put `repo`'s hook on `conn`'s own endpoint, signed with its secret, and
/// record that it is there ([`RepoHook::Own`]). Replaces a hook on the
/// shared endpoint and on any URL in `replaces` (a connection the repo was
/// bound through before). The answer is the reason it failed, for a person.
pub(crate) async fn register_hook(
    ports: &HookPorts<'_>,
    conn: &ForgeConnection,
    repo: &RepoRef,
    mut replaces: Vec<String>,
) -> Result<(), String> {
    let secret = ensure_webhook_secret(ports.secrets, &conn.id)
        .await
        .map_err(|e| format!("the connection's webhook secret could not be read or stored: {e}"))?;
    let callback = connection_webhook_url(ports.public_url, &conn.id);
    if is_loopback_callback(&callback) {
        tracing::warn!(
            callback = %callback,
            repo = %format!("{}/{}", repo.owner, repo.name),
            "registering a webhook whose callback is loopback: only a forge on \
             this host can ever deliver to it. Set SCARAB_PUBLIC_URL to the URL \
             the forge reaches Scarab on."
        );
    }
    replaces.push(shared_webhook_url(ports.public_url));
    ports
        .forge
        .register_webhook(
            repo,
            &HookRegistration {
                callback_url: callback,
                secret: Some(secret),
                replaces,
            },
        )
        .await
        .map_err(|e| e.to_string())?;
    ports
        .connections
        .set_repo_hook(&conn.id, repo, RepoHook::Own)
        .await
        .map_err(|e| format!("the hook was registered but could not be recorded: {e}"))
}

/// Register the forge-side webhook for `repo` on `conn`, returning the failure as
/// a human string. A Forgejo hook posts to the connection's own endpoint,
/// signed with its own secret, and replaces the repo's hooks on the shared
/// endpoint and on any URL in `replaces` (flow audit A1); Forgejo replaces a
/// hook that already points at the same URL, so it carries the current
/// secret. A documented no-op on GitHub, where the App receives every
/// installation's events on one endpoint.
pub(crate) async fn try_register_webhook(
    st: &AppState,
    conn: &scarab_forge::ForgeConnection,
    repo: &scarab_forge::RepoRef,
    replaces: Vec<String>,
) -> Result<(), String> {
    let forge = connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), conn)
        .await
        .map_err(|_| "no forge adapter is wired for this connection".to_string())?;
    if conn.kind != scarab_forge::ForgeKind::Forgejo {
        return forge
            .register_webhook(
                repo,
                &scarab_forge::HookRegistration {
                    callback_url: format!(
                        "{}/webhooks/{}",
                        st.public_url.trim_end_matches('/'),
                        conn.kind.as_str()
                    ),
                    secret: None,
                    replaces,
                },
            )
            .await
            .map_err(|e| e.to_string());
    }
    let (Some(connections), Some(secrets)) = (st.connections.as_deref(), st.secrets.as_deref())
    else {
        return Err(
            "the server has no secret store for the connection's webhook secret; \
                    no webhook was created"
                .to_string(),
        );
    };
    register_hook(
        &HookPorts {
            connections,
            secrets,
            forge: forge.as_ref(),
            public_url: &st.public_url,
        },
        conn,
        repo,
        replaces,
    )
    .await
}
