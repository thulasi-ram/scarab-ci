//! The repository check (git-bug 38f1443, b8000e9): once an hour across
//! every replica, read the forge id of each bound repository and keep the
//! Diagnoses of repositories created again on the forge up to date. It
//! opens one when the forge answers another id than the one recorded,
//! closes one when the forge answers the recorded id again or has no
//! repository of the name, and closes those whose Project was disabled or
//! moved.
//!
//! The same pass proves the reach of each binding an operator moved to
//! another connection without reading the forge (`--forge-unchecked`,
//! git-bug ea2fa30), and clears its mark when the forge confirms it: a
//! token GitHub mints for the repository's id, or the new connection's
//! webhook put on a Forgejo repository. A read of the id is no such proof.
//!
//! The same pass records the Forgejo account of each connection declared in
//! configuration while it is unknown
//! ([`AccountProof::DeclaredInConfiguration`]). That step also runs at each
//! replica's start, so a new connection does not wait for the hour.
//!
//! One pass per hour in all: a replica claims the pass on the lease port
//! ([`LeaseStore::claim_periodic`]), so neither several replicas nor a
//! restart run another. Reads go 5 at a time per connection, and a
//! connection the forge rate-limits is left until the next pass.

use std::sync::Arc;
use std::time::Duration;

use scarab_engine::stores::LeaseStore;
use scarab_engine::Clock;
use scarab_forge::{
    ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeIdRead, ForgeKind,
    RepoRef,
};
use scarab_project::repair::DiagnosisStore;

use crate::base::forge::connection_move::{prove_moved_reach, MovePorts};
use crate::base::oauth::forge_account::{prove_unproven_ids, record_forgejo_account, AccountProof};
use crate::launch::repo_identity::{pin_repo_identity, IdentityPorts, RepoIdentity};

/// The name the pass is claimed under.
pub const REPOSITORY_CHECK: &str = "repository-check";

/// How long after one pass the next one runs.
pub const REPOSITORY_CHECK_EVERY_MS: i64 = 60 * 60 * 1000;

/// How often a replica asks whether a pass is due.
const TICK: Duration = Duration::from_secs(5 * 60);

/// How many repositories of one connection are read at once.
const READS_AT_ONCE: usize = 5;

/// What one call of [`RepositoryCheck::pass`] did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RepositoryCheckReport {
    /// Whether this replica claimed and ran the hourly pass (the account
    /// step alone runs at a start without it).
    pub ran: bool,
    /// How many repository ids were read from the forge.
    pub read: usize,
    /// The Diagnoses open after the reads, of repositories created again.
    pub recreated: Vec<String>,
    /// The connections whose reads stopped on the forge's rate limit.
    pub rate_limited: Vec<String>,
    /// The connections whose Forgejo account id was recorded.
    pub accounts_recorded: Vec<String>,
    /// The Diagnoses closed because their Project was disabled or moved, or
    /// records another id now.
    pub swept: Vec<String>,
    /// The moved Projects (`owner/name`) whose reach through their new
    /// connection was proven, and their mark cleared.
    pub reach_proven: Vec<String>,
}

/// What proving a moved binding's reach needs beside the registry: where a
/// Forgejo connection's webhook secret is, and where its hooks post.
pub struct MoveProof {
    pub secrets: Arc<dyn scarab_secrets::SecretProvider>,
    pub public_url: String,
}

/// What the repository check reads and writes.
pub struct RepositoryCheck {
    pub connections: Arc<dyn ForgeConnectionStore>,
    pub diagnoses: Arc<dyn DiagnosisStore>,
    /// Where the hourly pass is claimed, once across every replica.
    pub leases: Arc<dyn LeaseStore>,
    pub adapters: Arc<dyn ForgeAdapters>,
    pub clock: Arc<dyn Clock>,
    /// `None`: moved bindings' reach is not proven by this check.
    pub moves: Option<MoveProof>,
}

impl RepositoryCheck {
    /// Run the check in a task of its own: a pass at the start (the account
    /// step always, the repositories when the hour is up), then one every
    /// [`TICK`] that runs when it is due.
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            self.pass(true).await;
            loop {
                tokio::time::sleep(TICK).await;
                self.pass(false).await;
            }
        })
    }

    /// One pass. `at_start`: this replica has just started, so the account
    /// step runs whether or not the hourly pass is due.
    pub async fn pass(&self, at_start: bool) -> RepositoryCheckReport {
        let mut report = RepositoryCheckReport::default();
        let at = self.clock.now().await.0;
        let claimed = match self
            .leases
            .claim_periodic(REPOSITORY_CHECK, REPOSITORY_CHECK_EVERY_MS, at)
            .await
        {
            Ok(claimed) => claimed,
            Err(e) => {
                tracing::warn!(error = %e, "repository check: could not claim the pass");
                false
            }
        };
        if !(claimed || at_start) {
            return report;
        }
        let connections = match self.connections.list_connections().await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(error = %e, "repository check: the connections could not be read");
                return report;
            }
        };
        let config_owned = self
            .connections
            .config_owned_connection_ids()
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "repository check: config-owned connections unknown");
                Vec::new()
            });
        for conn in connections.iter().filter(|c| {
            c.kind == ForgeKind::Forgejo
                && c.org.is_some()
                && c.account_id.is_none()
                && config_owned.contains(&c.id)
        }) {
            if self.record_account(conn).await {
                report.accounts_recorded.push(conn.id.clone());
            }
        }
        if !claimed {
            return report;
        }
        report.ran = true;
        for conn in &connections {
            self.check_connection(conn, &mut report).await;
        }
        self.prove_moves(&mut report).await;
        match self.diagnoses.sweep(at).await {
            Ok(swept) => report.swept = swept.into_iter().map(|(id, _)| id).collect(),
            Err(e) => {
                tracing::warn!(error = %e, "repository check: the open Diagnoses could not be checked")
            }
        }
        report
    }

    /// Prove the reach of each binding moved without the forge, through its
    /// new connection.
    async fn prove_moves(&self, report: &mut RepositoryCheckReport) {
        let Some(proof) = &self.moves else {
            return;
        };
        let unproven = match self.connections.repos_with_unproven_reach().await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(error = %e, "repository check: the moved repositories could not be read");
                return;
            }
        };
        let ports = MovePorts {
            connections: self.connections.as_ref(),
            github_apps: None,
            forge: None,
            adapters: Some(self.adapters.as_ref()),
            secrets: Some(proof.secrets.as_ref()),
            public_url: &proof.public_url,
        };
        for u in unproven {
            let label = format!("{}/{}", u.repo.owner, u.repo.name);
            match prove_moved_reach(ports, &u).await {
                Ok(true) => {
                    tracing::info!(repo = %label, connection = %u.connection_id, "repository check: the moved Project's reach through its connection is proven");
                    report.reach_proven.push(label);
                }
                Ok(false) => {
                    tracing::warn!(repo = %label, connection = %u.connection_id, "repository check: the forge refused the moved Project's connection; its reach stays unproven")
                }
                Err(e) => {
                    tracing::warn!(repo = %label, connection = %u.connection_id, error = %e, "repository check: the moved Project's reach could not be proven; tried again within the hour")
                }
            }
        }
    }

    /// Record the Forgejo account config-declared connection `conn` serves.
    async fn record_account(&self, conn: &ForgeConnection) -> bool {
        let adapter = match self.adapters.adapter_for_connection(conn).await {
            Ok(adapter) => adapter,
            Err(e) => {
                tracing::warn!(connection = %conn.id, error = %e, "could not record the connection's Forgejo account: no adapter; the repository check tries again within the hour");
                return false;
            }
        };
        match record_forgejo_account(
            self.connections.as_ref(),
            adapter.as_ref(),
            conn,
            AccountProof::DeclaredInConfiguration,
        )
        .await
        {
            // record_forgejo_account logs the account it recorded.
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(why) => {
                tracing::warn!(
                    connection = %conn.id,
                    org = ?conn.org,
                    error = %why,
                    "could not record the connection's Forgejo account; the repository check \
                     tries again within the hour, and nobody leaving the org is offboarded \
                     through this connection until then"
                );
                false
            }
        }
    }

    /// Read the id of each repository bound through `conn` that has one
    /// recorded and that the connection reaches.
    async fn check_connection(&self, conn: &ForgeConnection, report: &mut RepositoryCheckReport) {
        let repos = match self.connections.repos_of(&conn.id).await {
            Ok(repos) => repos,
            Err(e) => {
                tracing::warn!(connection = %conn.id, error = %e, "repository check: the connection's repositories could not be read");
                return;
            }
        };
        let mut pinned: Vec<RepoRef> = Vec::new();
        for repo in repos {
            let Ok(Some(bound)) = self.connections.resolve(&repo).await else {
                continue;
            };
            if bound.connection.id != conn.id || bound.forge_repo_id.is_none() {
                continue;
            }
            // A repository the connection no longer reaches is read only
            // while a Diagnosis of it is open: the forge's NotFound closes
            // it, and nothing else is learnt from it.
            if bound.unreachable_since.is_some()
                && !matches!(self.diagnoses.open_for_repository(&repo).await, Ok(Some(_)))
            {
                continue;
            }
            pinned.push(repo);
        }
        if pinned.is_empty() {
            return;
        }
        let forge = match self.adapters.adapter_for_connection(conn).await {
            Ok(forge) => forge,
            Err(e) => {
                tracing::warn!(connection = %conn.id, error = %e, "repository check: no adapter for the connection");
                return;
            }
        };
        // A Repair that could not compare the owner left its id unproven;
        // with the account known, the forge can settle it now.
        if let (ForgeKind::Forgejo, Some(account)) = (conn.kind, conn.account_id) {
            prove_unproven_ids(self.connections.as_ref(), forge.as_ref(), &conn.id, account).await;
        }
        let ports = IdentityPorts {
            connections: self.connections.as_ref(),
            diagnoses: Some(self.diagnoses.as_ref()),
            clock: self.clock.as_ref(),
        };
        for round in pinned.chunks(READS_AT_ONCE) {
            let answers = futures::future::join_all(round.iter().map(|repo| {
                pin_repo_identity(ports, forge.as_ref(), conn, repo, ForgeIdRead::AtStart)
            }))
            .await;
            report.read += round.len();
            let mut limited = false;
            for answer in answers {
                match answer {
                    RepoIdentity::Recreated {
                        diagnosis: Some(id),
                        ..
                    } => report.recreated.push(id),
                    RepoIdentity::Unread(ForgeError::RateLimited { .. }) => limited = true,
                    _ => {}
                }
            }
            if limited {
                tracing::warn!(connection = %conn.id, "repository check: the forge rate-limits the connection; its other repositories are read at the next pass");
                report.rate_limited.push(conn.id.clone());
                return;
            }
        }
    }
}
