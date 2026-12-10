//! The startup move of Forgejo hooks off the shared `/webhooks/forgejo`
//! onto each connection's own endpoint and secret (flow audit A1). The same
//! pass reads the forge ids of config-declared connections' repositories
//! (flow audit B11).

use std::collections::BTreeMap;
use std::sync::Arc;

use scarab_forge::{
    ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind, RepoHook,
    RepoRef, SharedHookCutoff,
};
use scarab_secrets::SecretProvider;

use crate::api::forge::hooks::{register_hook, HookPorts};
use crate::base::forge::hooks::connection_webhook_url;
use crate::base::forge::webhook_secrets::ensure_webhook_secret;
use crate::launch::repo_identity::{pin_repo_identity, IdentityPorts};

/// The lease the startup hook move runs under, so one replica moves hooks.
pub const HOOK_MOVE_LEASE: &str = "forgejo-hook-move";

/// How long the move holds its lease without renewing it; renewed before
/// each repository.
const HOOK_MOVE_LEASE_TTL_MS: i64 = 5 * 60 * 1000;

/// How long a replica that does not hold the lease waits before it asks
/// again (flow audit L23): each replica takes the lease once the one ahead
/// of it has finished, runs the pass (by then it finds little or nothing to
/// move) and warns.
const HOOK_MOVE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// How many times a pass that could not read the connections is tried
/// before the replica stops and says it could not check.
const HOOK_MOVE_UNREAD_TRIES: u32 = 3;

/// What a startup hook move did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HookMoveReport {
    /// Whether this replica held the lease and ran the pass to its end.
    /// `false` only when it could not read the connections.
    pub led: bool,
    /// Per Forgejo connection, the repositories whose hook still posts to
    /// the shared `/webhooks/forgejo` after the move: what the start's
    /// warning lists. Empty when the connections could not be read.
    pub not_moved: BTreeMap<String, Vec<RepoRef>>,
    /// Per Forgejo connection, the enabled repositories with no hook
    /// recorded (flow audit L22): enabled by an older server during a
    /// rolling upgrade, or whose registration failed when they were
    /// enabled. Their events start no Run until their webhook is registered.
    pub no_hook: BTreeMap<String, Vec<RepoRef>>,
}

/// How one pass under the lease ended.
enum Pass {
    Done(HookMoveReport),
    /// The lease was lost mid-move; the replica that took it goes on.
    LeaseLost,
    /// The connections could not be read.
    Unread,
}

/// What the startup hook move needs.
pub struct HookMove {
    pub db: Arc<dyn scarab_engine::Db>,
    pub connections: Arc<dyn ForgeConnectionStore>,
    pub secrets: Arc<dyn SecretProvider>,
    pub adapters: Arc<dyn ForgeAdapters>,
    pub public_url: String,
    /// This replica's lease owner id.
    pub owner: String,
    /// Whether `SCARAB_FORGEJO_WEBHOOK_SECRET` is set, so `/webhooks/forgejo`
    /// takes deliveries until it closes: a hook left there is then a
    /// security exposure (flow audit M1), and otherwise its deliveries are
    /// refused.
    pub shared_secret_set: bool,
}

/// Move every Forgejo hook that still posts to the shared endpoint to its
/// connection's own, in a task of its own, under the [`HOOK_MOVE_LEASE`].
/// Every replica runs the pass once, one after the other: one that does not
/// hold the lease waits for it (flow audit L23), so each start warns, and a
/// pass whose lease was lost mid-move is finished by the next replica. A
/// repository whose move fails stays on the shared endpoint (which keeps
/// taking its deliveries while `SCARAB_FORGEJO_WEBHOOK_SECRET` is set) and
/// is tried again by the next pass, or when its webhook is registered again
/// or its connection re-synced.
///
/// A config-owned connection's hooks are registered here too, when none is
/// recorded or the one recorded is no longer on the repository: its
/// repositories cannot be enabled or re-registered through the API, and
/// nobody can read its secret to make a hook by hand. The forge ids of a
/// config-owned connection's repositories, Forgejo or GitHub, are read here
/// when none is recorded, for the same reason.
///
/// At the end it warns once per connection whose repositories still have a
/// hook on the shared endpoint, naming them (review RT-L2). While the
/// server-wide secret is set, that is a security exposure (flow audit M1):
/// anyone holding the secret can sign a delivery for those repositories and
/// start a Run there, for as long as they stay. It also warns of enabled
/// repositories with no hook recorded (flow audit L22).
pub fn spawn_hook_move(job: HookMove) -> tokio::task::JoinHandle<HookMoveReport> {
    tokio::spawn(async move { job.run().await })
}

impl HookMove {
    /// The ports a pin of a repository's id writes to: only repositories
    /// with no id recorded are pinned here, so no Diagnosis is recorded.
    fn identity(&self) -> IdentityPorts<'_> {
        IdentityPorts {
            connections: self.connections.as_ref(),
            diagnoses: None,
            clock: &crate::base::clock::SystemClock,
        }
    }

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

    async fn run(self) -> HookMoveReport {
        let mut said_waiting = false;
        let mut unread = 0;
        loop {
            if !self.lead().await {
                if !said_waiting {
                    tracing::info!(
                        "forgejo hook move: another replica is moving the hooks; this one \
                         runs the pass and warns once that one has finished"
                    );
                    said_waiting = true;
                }
                tokio::time::sleep(HOOK_MOVE_WAIT).await;
                continue;
            }
            let pass = self.pass().await;
            if !matches!(pass, Pass::LeaseLost) {
                if let Err(e) = self.db.release_lease(HOOK_MOVE_LEASE, &self.owner).await {
                    tracing::warn!(error = %e, "forgejo hook move: releasing the lease failed");
                }
            }
            match pass {
                Pass::Done(report) => return report,
                Pass::LeaseLost => {}
                Pass::Unread => {
                    unread += 1;
                    if unread >= HOOK_MOVE_UNREAD_TRIES {
                        self.warn_unchecked();
                        return HookMoveReport::default();
                    }
                }
            }
            tokio::time::sleep(HOOK_MOVE_WAIT).await;
        }
    }

    /// One pass under the lease: move what is due, then list what is left.
    async fn pass(&self) -> Pass {
        let connections = match self.connections.list_connections().await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(error = %e, "forgejo hook move: the connections could not be read");
                return Pass::Unread;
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
        let forgejo: Vec<&ForgeConnection> = connections
            .iter()
            .filter(|c| c.kind == ForgeKind::Forgejo)
            .collect();
        for conn in &forgejo {
            if !self
                .move_connection(conn, config_owned.contains(&conn.id))
                .await
            {
                return Pass::LeaseLost;
            }
        }
        for conn in connections
            .iter()
            .filter(|c| c.kind == ForgeKind::GitHub && config_owned.contains(&c.id))
        {
            if !self.read_github_ids(conn).await {
                return Pass::LeaseLost;
            }
        }
        let mut report = self.left_over(&forgejo, &config_owned).await;
        report.led = true;
        Pass::Done(report)
    }

    /// The pass could not read the connections, so nothing says which
    /// repositories' hooks still post to the shared endpoint.
    fn warn_unchecked(&self) {
        if self.shared_secret_set {
            tracing::warn!(
                "forgejo hook move: the connections could not be read, so this start could not \
                 check which Forgejo hooks still post to /webhooks/forgejo. While \
                 SCARAB_FORGEJO_WEBHOOK_SECRET is set, anyone holding it can start Runs in any \
                 repository whose hook has not moved; the org pages mark them"
            );
        } else {
            tracing::warn!(
                "forgejo hook move: the connections could not be read, so this start could not \
                 check which Forgejo hooks have not moved; the org pages mark them"
            );
        }
    }

    /// Per connection, the repositories still marked as posting to the
    /// shared endpoint and those with no hook recorded, each connection
    /// warned of with their names.
    async fn left_over(
        &self,
        forgejo: &[&ForgeConnection],
        config_owned: &[String],
    ) -> HookMoveReport {
        let mut out = HookMoveReport::default();
        let cutoff = self
            .connections
            .shared_hook_cutoff()
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "forgejo hook move: when /webhooks/forgejo closes is unknown");
                None
            });
        for conn in forgejo {
            let hooks = match self.connections.repo_hooks(&conn.id).await {
                Ok(hooks) => hooks,
                Err(e) => {
                    tracing::warn!(connection = %conn.id, error = %e, "forgejo hook move: could not read which hooks have not moved");
                    continue;
                }
            };
            let mut shared = Vec::new();
            let mut none = Vec::new();
            for (repo, hook) in hooks {
                match hook {
                    Some(RepoHook::Shared) => shared.push(repo),
                    None => none.push(repo),
                    Some(RepoHook::Own) => {}
                }
            }
            // What registers a hook again (pre-release review 0.14.0 C-5):
            // Register webhook, refused for a connection managed by
            // configuration, whose hooks only the start registers. A re-sync
            // leaves a repository with no hook recorded alone.
            let fix = if config_owned.contains(&conn.id) {
                "The connection is managed by configuration, so the server tries again at each \
                 start; the warnings above say why it failed"
            } else {
                "Press Register webhook on each one's Settings tab"
            };
            if !shared.is_empty() {
                self.warn_shared(&conn.id, &shared, cutoff.as_ref(), fix);
                out.not_moved.insert(conn.id.clone(), shared);
            }
            if !none.is_empty() {
                tracing::warn!(
                    connection = %conn.id,
                    repos = %names(&none),
                    "forgejo hook move: these enabled repositories have no webhook recorded, so \
                     their events start no Runs. {fix}"
                );
                out.no_hook.insert(conn.id.clone(), none);
            }
        }
        out
    }

    /// Warn of `conn`'s repositories whose hook still posts to the shared
    /// endpoint: a security exposure while the server-wide secret is set and
    /// the endpoint has not closed (flow audit M1), refused deliveries
    /// otherwise.
    fn warn_shared(
        &self,
        conn: &str,
        shared: &[RepoRef],
        cutoff: Option<&SharedHookCutoff>,
        retry: &str,
    ) {
        let fix = format!(
            "Fix what stops the move (often a token that may not manage the repository's \
             hooks). {retry}"
        );
        let closed = cutoff.is_some_and(|c| c.closed);
        let closes_on = cutoff.map_or("(unknown)", |c| c.closes_on.as_str());
        if self.shared_secret_set && !closed {
            tracing::warn!(
                connection = %conn,
                repos = %names(shared),
                closes_on = %closes_on,
                "forgejo hook move: security exposure: these repositories' hooks still post to \
                 /webhooks/forgejo, which verifies with SCARAB_FORGEJO_WEBHOOK_SECRET. Every \
                 Forgejo host that secret was given to holds it, so the admin of any of them can \
                 sign a push for these repositories and start a Run there until \
                 /webhooks/forgejo closes on {closes_on}; after that their events start no \
                 Runs. {fix}, then unset SCARAB_FORGEJO_WEBHOOK_SECRET once no start lists a \
                 repository"
            );
        } else if closed {
            tracing::warn!(
                connection = %conn,
                repos = %names(shared),
                "forgejo hook move: these repositories' hooks still post to /webhooks/forgejo, \
                 which closed on {closes_on} and answers 410, so their events start no Runs. \
                 {fix}"
            );
        } else {
            tracing::warn!(
                connection = %conn,
                repos = %names(shared),
                "forgejo hook move: these repositories' hooks still post to /webhooks/forgejo, \
                 which refuses every delivery while SCARAB_FORGEJO_WEBHOOK_SECRET is unset, so \
                 their events start no Runs. {fix}"
            );
        }
    }

    /// Move `conn`'s hooks; `false` when the lease was lost.
    /// Read the forge id of each repository of config-declared GitHub
    /// connection `conn` that has none recorded (flow audit B11): nothing
    /// else reads them, as no enable, re-sync or hook registration reaches
    /// such a repository. An id that cannot be read (no adapter, or in App
    /// mode no installation token for the repository) stays empty and is
    /// read again at the next start; until then the repository takes
    /// deliveries as before. `false` when the lease was lost.
    async fn read_github_ids(&self, conn: &ForgeConnection) -> bool {
        let repos = match self.connections.repos_of(&conn.id).await {
            Ok(repos) => repos,
            Err(e) => {
                tracing::warn!(connection = %conn.id, error = %e, "start: the connection's repositories could not be read, so their forge ids are not read");
                return true;
            }
        };
        let mut unpinned = Vec::new();
        for repo in repos {
            if let Ok(Some(bound)) = self.connections.resolve(&repo).await {
                if bound.forge_repo_id.is_none() {
                    unpinned.push(repo);
                }
            }
        }
        if unpinned.is_empty() {
            return true;
        }
        let forge = match self.adapters.adapter_for_connection(conn).await {
            Ok(forge) => forge,
            Err(e) => {
                tracing::warn!(
                    connection = %conn.id,
                    error = %e,
                    repos = %names(&unpinned),
                    "start: no adapter for the connection, so these repositories' forge ids \
                     stay unread until the next start; a repository created again under one \
                     of these names is not told apart until then"
                );
                return true;
            }
        };
        for repo in unpinned {
            if !self.lead().await {
                tracing::warn!("forgejo hook move: the lease was lost; another replica goes on");
                return false;
            }
            pin_repo_identity(
                self.identity(),
                forge.as_ref(),
                conn,
                &repo,
                ForgeIdRead::AtStart,
            )
            .await;
        }
        true
    }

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
        let mut due = Vec::new();
        let mut recorded_own = Vec::new();
        for (repo, hook) in hooks {
            match hook {
                Some(RepoHook::Shared) => due.push(repo),
                None if config_owned => due.push(repo),
                Some(RepoHook::Own) if config_owned => recorded_own.push(repo),
                None | Some(RepoHook::Own) => {}
            }
        }
        if due.is_empty() && recorded_own.is_empty() {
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
        // A config-declared connection's repositories can be registered
        // again only here (pre-release review 0.14.0 C-6): one recorded on
        // its endpoint whose hook is not there any more (deleted in
        // Forgejo, or `SCARAB_PUBLIC_URL` changed) is registered again.
        // Their forge ids are read here too when none is recorded (flow
        // audit B11): no enable or re-sync reaches them.
        let callback = connection_webhook_url(&self.public_url, &conn.id);
        for repo in recorded_own {
            if !self.lead().await {
                tracing::warn!("forgejo hook move: the lease was lost; another replica goes on");
                return false;
            }
            let unpinned = self
                .connections
                .resolve(&repo)
                .await
                .is_ok_and(|r| r.is_some_and(|r| r.forge_repo_id.is_none()));
            if unpinned {
                pin_repo_identity(
                    self.identity(),
                    forge.as_ref(),
                    conn,
                    &repo,
                    ForgeIdRead::AtStart,
                )
                .await;
            }
            match forge.webhook_urls(&repo).await {
                Ok(urls) if !urls.contains(&callback) => due.push(repo),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    connection = %conn.id,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    error = %e,
                    "forgejo hook move: the repository's hooks could not be listed, so whether \
                     its hook is still there is not known; it is checked again at the next start"
                ),
            }
        }
        if due.is_empty() {
            return true;
        }
        tracing::info!(
            connection = %conn.id,
            repos = due.len(),
            "forgejo hook move: registering the connection's hooks on its own endpoint"
        );
        let ports = HookPorts {
            connections: self.connections.as_ref(),
            secrets: self.secrets.as_ref(),
            forge: forge.as_ref(),
            public_url: &self.public_url,
            read: ForgeIdRead::AtStart,
            // Only repositories with no id recorded are pinned here; the
            // repository check records what differs.
            diagnoses: None,
            clock: &crate::base::clock::SystemClock,
        };
        for repo in due {
            if !self.lead().await {
                tracing::warn!("forgejo hook move: the lease was lost; another replica goes on");
                return false;
            }
            match register_hook(&ports, conn, &repo, Vec::new())
                .await
                .failure()
            {
                None => tracing::info!(
                    connection = %conn.id,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    "forgejo hook move: the hook posts to the connection's endpoint now"
                ),
                Some(e) => tracing::warn!(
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

/// `owner/name, owner/name, ...` for a warning.
fn names(repos: &[RepoRef]) -> String {
    repos
        .iter()
        .map(|r| format!("{}/{}", r.owner, r.name))
        .collect::<Vec<_>>()
        .join(", ")
}
