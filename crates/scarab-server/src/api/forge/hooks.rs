//! Each Forgejo connection's own webhook secret and endpoint (flow audit A1).
//!
//! A Forgejo connection's hooks post to `/webhooks/forgejo/{connection id}`,
//! signed with a secret only that connection has, and that endpoint takes a
//! delivery only for a repository bound through the connection. Before, one
//! server-wide secret verified every Forgejo delivery at `/webhooks/forgejo`,
//! and Scarab gave it to every Forgejo host an org admin connected: any of
//! them could sign a push naming another org's repository.
//!
//! The secret is kept in [`crate::base::forge::webhook_secrets`]. Hooks made
//! before (on the shared endpoint) are moved at the server's start
//! ([`crate::serve::forgejo_hook_move`]). Registering a bound repo's
//! webhook (enabling it, its Register webhook action, a connection's
//! re-sync) goes through [`try_register_webhook`].

use scarab_forge::{
    ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgePort, HookRegistration, RepoHook,
    RepoRef,
};
use scarab_secrets::SecretProvider;

use crate::base::forge::connections_config::connection_adapter;
use crate::base::forge::webhook_secrets::ensure_webhook_secret;
use crate::launch::repo_identity::{
    pin_repo_identity, recreated_refusal, IdentityPorts, RepoIdentity,
};
use crate::state::AppState;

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
    /// Whether an admin registers the hook now, or the server's start does
    /// ([`ForgeIdRead`]): what the repository's id is recorded as read for.
    pub read: ForgeIdRead,
    /// Where a repository created again on the forge is recorded as a
    /// Diagnosis; `None` records none.
    pub diagnoses: Option<&'a dyn scarab_project::repair::DiagnosisStore>,
    /// The time a Diagnosis is noted at.
    pub clock: &'a dyn scarab_engine::Clock,
}

/// Put `repo`'s hook on `conn`'s own endpoint, signed with its secret, and
/// record that it is there ([`RepoHook::Own`]). Replaces a hook on the
/// shared endpoint and on any URL in `replaces` (a connection the repo was
/// bound through before). The answer is the reason it failed, for a person.
/// A repository the forge now answers another id for than the one recorded
/// (deleted and created again) gets no hook.
pub(crate) async fn register_hook(
    ports: &HookPorts<'_>,
    conn: &ForgeConnection,
    repo: &RepoRef,
    mut replaces: Vec<String>,
) -> Result<(), String> {
    // A repository created again on the forge under the name is not this
    // Project (flow audit B11): its events are refused, so no hook is made
    // for it. Its id is recorded here when none is.
    let identity = IdentityPorts {
        connections: ports.connections,
        diagnoses: ports.diagnoses,
        clock: ports.clock,
    };
    if let RepoIdentity::Recreated {
        recorded,
        now,
        diagnosis,
    } = pin_repo_identity(identity, ports.forge, conn, repo, ports.read).await
    {
        return Err(recreated_refusal(
            repo,
            recorded,
            now,
            diagnosis.as_deref(),
            "its events are refused and no webhook was registered",
        ));
    }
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
            read: ForgeIdRead::ByAdmin,
            diagnoses: crate::api::forge::repo_identity::diagnoses(st).as_deref(),
            clock: st.clock.as_ref(),
        },
        conn,
        repo,
        replaces,
    )
    .await
}
