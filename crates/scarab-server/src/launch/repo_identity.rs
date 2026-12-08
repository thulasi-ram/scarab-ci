//! Which repository on the forge a Project is (flow audit B11), and the
//! Diagnosis of a repository created again under its name (git-bug 38f1443).
//!
//! A Project is a binding of `owner/name`. A repository deleted on the forge
//! and created again under the same name has the same `owner/name`, and
//! took the Project's secrets, grants, overlays and role bindings with its
//! first push. Each binding records the forge's own id of the repository,
//! read from the forge with the connection's credential when it is enabled,
//! re-synced or its hook registered, and for a connection declared in
//! configuration at the server's start (never from a delivery), and a
//! delivery, dispatch or cron slot naming the repository with another id is
//! refused. A repository renamed on the forge keeps its id: its deliveries
//! name the new name, which no Project has, and the server says so in its
//! log; it does not follow the rename.
//!
//! A forge answer of another id opens a Diagnosis
//! ([`scarab_project::repair`]): an org admin (in Organization settings ›
//! Repairs) or an operator (`scarab-server admin repair apply`) makes the
//! new repository the Project with its Repair. Every refusal names it. The
//! refusal does not depend on the Diagnosis: a forge read that fails, or a
//! Diagnosis that could not be stored, still refuses.
//!
//! The check sits below the handlers: dispatch and hook registration (in
//! `api`), the cron trigger and the hourly repository check all call it,
//! and it reads no `AppState`.

use scarab_engine::Clock;
use scarab_forge::{
    ForgeConnection, ForgeConnectionStore, ForgeError, ForgeIdRead, ForgePort, RepoRef,
};
use scarab_project::repair::{
    DiagnosisFacts, DiagnosisStore, Noted, Observation, RepositoryRecreated,
};

/// What the forge and the binding say of a repository's id.
#[derive(Debug)]
pub(crate) enum RepoIdentity {
    /// The binding records the id the forge answers now.
    Same,
    /// The forge answers another id for the name than the one recorded:
    /// the repository was deleted and created again (or another one renamed
    /// onto the name). `diagnosis` is the open Diagnosis's id, when one is
    /// stored.
    Recreated {
        recorded: u64,
        now: u64,
        diagnosis: Option<String>,
    },
    /// The forge has no repository of that name for the connection.
    Gone,
    /// Nothing to compare: no id is recorded, the adapter cannot read ids,
    /// or the repository is not bound through the connection.
    NotCompared,
    /// The forge could not be read: nothing is known of the name.
    Unread(ForgeError),
}

/// What reading and comparing a repository's id writes to.
#[derive(Clone, Copy)]
pub(crate) struct IdentityPorts<'a> {
    pub connections: &'a dyn ForgeConnectionStore,
    /// `None` (a hand-built state): nothing is stored, the refusals say
    /// where Repairs are without an id.
    pub diagnoses: Option<&'a dyn DiagnosisStore>,
    /// The time a Diagnosis is noted or closed at.
    pub clock: &'a dyn Clock,
}

impl IdentityPorts<'_> {
    async fn now(&self) -> i64 {
        self.clock.now().await.0
    }
}

/// Read `repo`'s id from the forge with `conn`'s adapter (`forge`), record
/// it on the binding when none is recorded, and say what holds. `read`
/// says whether an admin is acting on the repository now
/// ([`ForgeIdRead`]). Another id opens (or refreshes) the Diagnosis; the
/// recorded id, or no repository, clears an open one. A failure is logged
/// and changes nothing: the id is read again at the next enable, re-sync,
/// hook registration, repository check or start.
pub(crate) async fn pin_repo_identity(
    ports: IdentityPorts<'_>,
    forge: &dyn ForgePort,
    conn: &ForgeConnection,
    repo: &RepoRef,
    read: ForgeIdRead,
) -> RepoIdentity {
    let label = format!("{}/{}", repo.owner, repo.name);
    let identity = match forge.repository_identity(repo).await {
        Ok(identity) => identity,
        Err(ForgeError::Unsupported(_)) => return RepoIdentity::NotCompared,
        Err(ForgeError::NotFound(_)) => {
            observe(ports, &Observation::RepositoryGone { repo: repo.clone() }).await;
            return RepoIdentity::Gone;
        }
        Err(e) => {
            tracing::warn!(
                connection = %conn.id,
                repo = %label,
                error = %e,
                "the repository's id could not be read from the forge; it is read again at the \
                 next enable, re-sync, webhook registration or repository check"
            );
            return RepoIdentity::Unread(e);
        }
    };
    match ports
        .connections
        .record_repo_forge_id(&conn.id, repo, identity.id, read)
        .await
    {
        Ok(Some(recorded)) if recorded == identity.id => {
            observe(
                ports,
                &Observation::RepositoryId {
                    repo: repo.clone(),
                    id: recorded,
                },
            )
            .await;
            RepoIdentity::Same
        }
        Ok(Some(recorded)) => recreated(ports, &conn.id, repo, recorded, identity).await,
        Ok(None) => RepoIdentity::NotCompared,
        Err(e) => {
            tracing::warn!(connection = %conn.id, repo = %label, error = %e, "the repository's id could not be recorded");
            RepoIdentity::NotCompared
        }
    }
}

/// Compare the id the binding `bound` records for `repo` with the one the
/// forge answers now, through `forge` (which routes `repo` to its
/// connection), recording nothing on the binding. Another id opens (or
/// refreshes) the Diagnosis. Clears nothing: a dispatch or cron check reads
/// on the hot path, and the repository check closes what is gone.
pub(crate) async fn compare_repo_identity(
    ports: IdentityPorts<'_>,
    forge: &dyn ForgePort,
    bound: &scarab_forge::ResolvedRepo,
    repo: &RepoRef,
) -> RepoIdentity {
    let Some(recorded) = bound.forge_repo_id else {
        return RepoIdentity::NotCompared;
    };
    match forge.repository_identity(repo).await {
        Ok(identity) if identity.id == recorded => RepoIdentity::Same,
        Ok(identity) => recreated(ports, &bound.connection.id, repo, recorded, identity).await,
        Err(ForgeError::Unsupported(_)) => RepoIdentity::NotCompared,
        Err(ForgeError::NotFound(_)) => RepoIdentity::Gone,
        Err(e) => RepoIdentity::Unread(e),
    }
}

/// The name answers another id than `recorded`: open or refresh the
/// Diagnosis, warn when it is new, and say so.
async fn recreated(
    ports: IdentityPorts<'_>,
    connection_id: &str,
    repo: &RepoRef,
    recorded: u64,
    identity: scarab_forge::RepoIdentityRead,
) -> RepoIdentity {
    let now = identity.id;
    let facts = DiagnosisFacts::RepositoryRecreated(RepositoryRecreated {
        connection_id: connection_id.to_string(),
        owner: repo.owner.clone(),
        name: repo.name.clone(),
        recorded_id: recorded,
        new_id: now,
        new_owner_id: identity.owner_id,
        new_owner_login: identity.owner_login,
        new_created_at: identity.created_at,
    });
    let diagnosis = match ports.diagnoses {
        None => None,
        Some(store) => match store.note(&facts, ports.now().await).await {
            Ok(Noted::Opened(id)) => {
                tracing::warn!(
                    connection = %connection_id,
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    recorded,
                    now,
                    diagnosis = %id,
                    "the repository was deleted and created again on the forge: its events, \
                     dispatches and cron slots are refused. {}",
                    repair_hint(Some(&id))
                );
                Some(id)
            }
            Ok(Noted::Seen(id)) => Some(id),
            Ok(Noted::NotHeld) => None,
            Err(e) => {
                tracing::warn!(connection = %connection_id, error = %e, "the Diagnosis of a repository created again could not be stored; its Runs stay refused");
                None
            }
        },
    };
    RepoIdentity::Recreated {
        recorded,
        now,
        diagnosis,
    }
}

async fn observe(ports: IdentityPorts<'_>, observation: &Observation) {
    let Some(store) = ports.diagnoses else {
        return;
    };
    match store.observe(observation, ports.now().await).await {
        Ok(Some(id)) => {
            tracing::info!(diagnosis = %id, "the Diagnosis's problem is gone; it is closed")
        }
        Ok(None) => {}
        Err(e) => tracing::warn!(error = %e, "an open Diagnosis could not be checked"),
    }
}

/// Where the Repair of a recreated repository is, for a refusal.
pub(crate) fn repair_hint(diagnosis: Option<&str>) -> String {
    match diagnosis {
        Some(id) => format!(
            "An org admin can make the new repository this Project in Organization settings › \
             Repairs, or an operator with `scarab-server admin repair apply {id}`"
        ),
        None => "An org admin can make the new repository this Project in Organization \
                 settings › Repairs, or an operator with `scarab-server admin repair list`"
            .to_string(),
    }
}

/// The refusal of anything of `repo` (a dispatch, a webhook registration,
/// a cron slot) for a repository created again on the forge: `what` says
/// what was refused.
pub(crate) fn recreated_refusal(
    repo: &RepoRef,
    recorded: u64,
    now: u64,
    diagnosis: Option<&str>,
    what: &str,
) -> String {
    format!(
        "{}/{} was deleted and created again on the forge, or another repository was renamed \
         onto its name (id {recorded} when it was enabled, {now} now), so {what}. {}",
        repo.owner,
        repo.name,
        repair_hint(diagnosis)
    )
}
