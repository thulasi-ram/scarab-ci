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
    ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgePort, RepoHook, RepoRef,
};
use scarab_secrets::SecretProvider;

use crate::base::forge::connections_config::connection_adapter;
use crate::launch::repo_identity::{
    pin_repo_identity, recreated_refusal, IdentityPorts, RepoIdentity,
};
use crate::state::AppState;

pub(crate) use crate::base::forge::hooks::{connection_webhook_url, shared_webhook_url};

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
    replaces.push(shared_webhook_url(ports.public_url));
    crate::base::forge::hooks::put_hook(
        ports.secrets,
        ports.forge,
        ports.public_url,
        &conn.id,
        repo,
        replaces,
    )
    .await?;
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
