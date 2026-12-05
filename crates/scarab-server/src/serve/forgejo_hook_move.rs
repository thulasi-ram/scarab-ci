//! The startup move of Forgejo hooks off the shared `/webhooks/forgejo`
//! onto each connection's own endpoint and secret (flow audit A1).

use std::sync::Arc;

use scarab_forge::{
    ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeKind, RepoHook, RepoRef,
};
use scarab_secrets::SecretProvider;

use crate::api::forge::hooks::{ensure_webhook_secret, register_hook, HookPorts};

/// The lease the startup hook move runs under, so one replica moves hooks.
pub const HOOK_MOVE_LEASE: &str = "forgejo-hook-move";

/// How long the move holds its lease without renewing it; renewed before
/// each repository.
const HOOK_MOVE_LEASE_TTL_MS: i64 = 5 * 60 * 1000;

/// What the startup hook move needs.
pub struct HookMove {
    pub db: Arc<dyn scarab_engine::Db>,
    pub connections: Arc<dyn ForgeConnectionStore>,
    pub secrets: Arc<dyn SecretProvider>,
    pub adapters: Arc<dyn ForgeAdapters>,
    pub public_url: String,
    /// This replica's lease owner id.
    pub owner: String,
}

/// Move every Forgejo hook that still posts to the shared endpoint to its
/// connection's own, in a task of its own, once, on the replica that takes
/// the [`HOOK_MOVE_LEASE`]. A repository whose move fails stays on the
/// shared endpoint (which keeps taking its deliveries) and is tried again
/// at the next start, or when its webhook is registered again or its
/// connection re-synced.
///
/// A config-owned connection's hooks are registered here too, when none is
/// recorded: its repositories cannot be enabled or re-registered through
/// the API, and nobody can read its secret to make a hook by hand.
pub fn spawn_hook_move(job: HookMove) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move { job.run().await })
}

impl HookMove {
    /// Take or renew the lease; `false` when another replica holds it.
    async fn lead(&self) -> bool {
        match self
            .db
            .lease(HOOK_MOVE_LEASE, &self.owner, HOOK_MOVE_LEASE_TTL_MS)
            .await
        {
            Ok(lease) => lease.owner == self.owner,
            Err(e) => {
                tracing::warn!(error = %e, "forgejo hook move: the lease could not be taken");
                false
            }
        }
    }

    async fn run(self) {
        if !self.lead().await {
            tracing::info!("forgejo hook move: another replica moves the hooks");
            return;
        }
        let connections = match self.connections.list_connections().await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(error = %e, "forgejo hook move: the connections could not be read");
                return;
            }
        };
        let config_owned = self
            .connections
            .config_owned_connection_ids()
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "forgejo hook move: config-owned connections unknown");
                Vec::new()
            });
        for conn in connections.iter().filter(|c| c.kind == ForgeKind::Forgejo) {
            if !self
                .move_connection(conn, config_owned.contains(&conn.id))
                .await
            {
                break;
            }
        }
        if let Err(e) = self.db.release_lease(HOOK_MOVE_LEASE, &self.owner).await {
            tracing::warn!(error = %e, "forgejo hook move: releasing the lease failed");
        }
    }

    /// Move `conn`'s hooks; `false` when the lease was lost.
    async fn move_connection(&self, conn: &ForgeConnection, config_owned: bool) -> bool {
        if let Err(e) = ensure_webhook_secret(self.secrets.as_ref(), &conn.id).await {
            tracing::warn!(
                connection = %conn.id,
                error = %e,
                "forgejo hook move: the connection's webhook secret could not be stored; \
                 its hooks stay where they are"
            );
            return true;
        }
        let hooks = match self.connections.repo_hooks(&conn.id).await {
            Ok(hooks) => hooks,
            Err(e) => {
                tracing::warn!(connection = %conn.id, error = %e, "forgejo hook move: its repositories could not be read");
                return true;
            }
        };
        let due: Vec<RepoRef> = hooks
            .into_iter()
            .filter(|(_, hook)| match hook {
                Some(RepoHook::Shared) => true,
                None => config_owned,
                Some(RepoHook::Own) => false,
            })
            .map(|(repo, _)| repo)
            .collect();
        if due.is_empty() {
            return true;
        }
        let forge = match self.adapters.adapter_for_connection(conn).await {
            Ok(forge) => forge,
            Err(e) => {
                tracing::warn!(
                    connection = %conn.id,
                    error = %e,
                    repos = due.len(),
                    "forgejo hook move: no adapter for the connection; its hooks stay on \
                     /webhooks/forgejo and are tried again at the next start"
                );
                return true;
            }
        };
        tracing::info!(
            connection = %conn.id,
            repos = due.len(),
            "forgejo hook move: moving the connection's hooks to its own endpoint"
        );
        let ports = HookPorts {
            connections: self.connections.as_ref(),
            secrets: self.secrets.as_ref(),
            forge: forge.as_ref(),
            public_url: &self.public_url,
        };
        for repo in due {
            if !self.lead().await {
                tracing::warn!("forgejo hook move: the lease was lost; another replica goes on");
                return false;
            }
            match register_hook(&ports, conn, &repo, Vec::new()).await {
                Ok(()) => tracing::info!(
                    connection = %conn.id,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    "forgejo hook move: the hook posts to the connection's endpoint now"
                ),
                Err(e) => tracing::warn!(
                    connection = %conn.id,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    error = %e,
                    "forgejo hook move: the hook could not be moved; it is tried again at the \
                     next start, a re-sync of the connection, or Register webhook"
                ),
            }
        }
        true
    }
}
