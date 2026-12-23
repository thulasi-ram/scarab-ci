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

use crate::base::forge::hooks::shared_webhook_url;
use crate::base::forge::registry_words;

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

/// What is known of a repository's webhook once Scarab has tried to
/// register it (flow audit 0.18.0 L8, L9): the answer to enabling a
/// repository and to its Register webhook action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HookOutcome {
    /// Forgejo: the hook posts to the connection's own endpoint, and that
    /// is recorded.
    Registered,
    /// Forgejo: the forge took the hook, but the record of it could not be
    /// written. Its pushes start runs while the hook is there; the
    /// repository shows no webhook recorded until a retry records it.
    NotRecorded(String),
    /// No hook was made; the reason, for a person.
    Failed(String),
    /// A GitHub App connection: the App's one webhook carries every
    /// installation's events, and Scarab registers nothing per repository.
    /// `confirmed` when a delivery to it has been seen: the registered
    /// App's check, or a delivery recorded for the server's App.
    GithubApp { confirmed: bool },
    /// A GitHub token connection: Scarab registers no webhook; one is added
    /// on GitHub by hand.
    GithubToken,
}

impl HookOutcome {
    /// Why the hook is not there, or not recorded.
    pub(crate) fn failure(&self) -> Option<&str> {
        match self {
            HookOutcome::NotRecorded(e) | HookOutcome::Failed(e) => Some(e),
            _ => None,
        }
    }
}

/// Put `repo`'s hook on `conn`'s own endpoint, signed with its secret, and
/// record that it is there ([`RepoHook::Own`]). Replaces a hook on the
/// shared endpoint and on any URL in `replaces` (a connection the repo was
/// bound through before). A repository the forge now answers another id for
/// than the one recorded (deleted and created again) gets no hook.
pub(crate) async fn register_hook(
    ports: &HookPorts<'_>,
    conn: &ForgeConnection,
    repo: &RepoRef,
    mut replaces: Vec<String>,
) -> HookOutcome {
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
        return HookOutcome::Failed(recreated_refusal(
            repo,
            recorded,
            now,
            diagnosis.as_deref(),
            "its events are refused and no webhook was registered",
        ));
    }
    replaces.push(shared_webhook_url(ports.public_url));
    if let Err(e) = crate::base::forge::hooks::put_hook(
        ports.connections,
        ports.secrets,
        ports.forge,
        ports.public_url,
        conn,
        repo,
        replaces,
    )
    .await
    {
        return HookOutcome::Failed(e);
    }
    match ports
        .connections
        .set_repo_hook(&conn.id, repo, RepoHook::Own)
        .await
    {
        Ok(()) => HookOutcome::Registered,
        Err(e) => HookOutcome::NotRecorded(format!(
            "the hook was registered but could not be recorded: {}",
            registry_words(&e)
        )),
    }
}

/// Register the forge-side webhook for `repo` on `conn`, and say what is
/// known of it then ([`HookOutcome`]). A Forgejo hook posts to the
/// connection's own endpoint, signed with its own secret, and replaces the
/// repo's hooks on the shared endpoint and on any URL in `replaces` (flow
/// audit A1); Forgejo replaces a hook that already points at the same URL,
/// so it carries the current secret. A documented no-op on GitHub, where
/// the App receives every installation's events on one endpoint: there the
/// answer says whether that endpoint has delivered, or that a token
/// connection's hook is added by hand.
pub(crate) async fn try_register_webhook(
    st: &AppState,
    conn: &scarab_forge::ForgeConnection,
    repo: &scarab_forge::RepoRef,
    replaces: Vec<String>,
) -> HookOutcome {
    let Ok(forge) = connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), conn).await
    else {
        return HookOutcome::Failed("no forge adapter is wired for this connection".into());
    };
    if conn.kind != scarab_forge::ForgeKind::Forgejo {
        if let Err(e) = forge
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
        {
            return HookOutcome::Failed(e.to_string());
        }
        return github_hook(st, conn).await;
    }
    let (Some(connections), Some(secrets)) = (st.connections.as_deref(), st.secrets.as_deref())
    else {
        return HookOutcome::Failed(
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

/// What is known of a GitHub connection's webhook: an App's one webhook,
/// confirmed once a delivery to it has been seen, or none Scarab manages
/// for a token connection. A store that cannot be read answers unconfirmed.
async fn github_hook(st: &AppState, conn: &ForgeConnection) -> HookOutcome {
    if let Some(app) = scarab_forge::github_app_of(conn) {
        let confirmed = match st.github_apps.as_deref() {
            Some(apps) => apps
                .github_app(app)
                .await
                .ok()
                .flatten()
                .is_some_and(|a| a.hook_confirmed),
            None => false,
        };
        return HookOutcome::GithubApp { confirmed };
    }
    if conn.installation_id.is_none() {
        return HookOutcome::GithubToken;
    }
    let confirmed = match st.connections.as_deref() {
        Some(connections) => connections
            .last_delivery_at(
                conn.kind,
                &crate::base::forge::delivery_ids::connection_delivery_ids(conn),
            )
            .await
            .ok()
            .flatten()
            .is_some(),
        None => false,
    };
    HookOutcome::GithubApp { confirmed }
}
