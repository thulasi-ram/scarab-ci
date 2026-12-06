//! Which repository on the forge a Project is (flow audit B11).
//!
//! A Project is a binding of `owner/name`. A repository deleted on the
//! forge and created again under the same name has the same `owner/name`,
//! and took the Project's secrets, grants, overlays and role bindings with
//! its first push. Each binding records the forge's own id of the
//! repository, read from the forge with the connection's credential when
//! it is enabled, re-synced or its hook registered, and for a connection
//! declared in configuration at the server's start (never from a
//! delivery), and a delivery naming the repository with another id is
//! refused. A repository renamed on the forge keeps its id: its deliveries
//! name the new name, which no Project has, and the server says so in its
//! log; it does not follow the rename. An admin who wants the new
//! repository to be the Project disables and enables it.

use scarab_forge::{
    ForgeConnection, ForgeConnectionStore, ForgeError, ForgeIdRead, ForgePort, RepoRef,
};

/// What the forge and the binding say of a repository's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepoIdentity {
    /// The binding records this id, the one the forge answers now.
    Same(u64),
    /// The forge answers another id for the name than the one recorded:
    /// the repository was deleted and created again.
    Recreated { recorded: u64, now: u64 },
    /// Nothing was learned: the forge could not be read, or the repository
    /// is not bound through the connection.
    Unknown,
}

/// Read `repo`'s id from the forge with `conn`'s adapter (`forge`), record
/// it on the binding when none is recorded, and say what holds. `read`
/// says whether an admin is acting on the repository now
/// ([`ForgeIdRead`]). A failure
/// is logged and changes nothing: the id is read again at the next enable,
/// re-sync or hook registration, or the server's next start for a
/// connection declared in configuration.
pub(crate) async fn pin_repo_identity(
    connections: &dyn ForgeConnectionStore,
    forge: &dyn ForgePort,
    conn: &ForgeConnection,
    repo: &RepoRef,
    read: ForgeIdRead,
) -> RepoIdentity {
    let label = format!("{}/{}", repo.owner, repo.name);
    let now = match forge.repository_id(repo).await {
        Ok(id) => id,
        Err(ForgeError::Unsupported(_)) => return RepoIdentity::Unknown,
        Err(e) => {
            tracing::warn!(
                connection = %conn.id,
                repo = %label,
                error = %e,
                "the repository's id could not be read from the forge; it is read again at the \
                 next enable, re-sync or webhook registration (for a connection declared in \
                 configuration, at the next start)"
            );
            return RepoIdentity::Unknown;
        }
    };
    match connections
        .record_repo_forge_id(&conn.id, repo, now, read)
        .await
    {
        Ok(Some(recorded)) if recorded == now => RepoIdentity::Same(now),
        Ok(Some(recorded)) => {
            tracing::warn!(
                connection = %conn.id,
                repo = %label,
                recorded,
                now,
                "the repository was deleted and created again on the forge: its events are \
                 refused. Disable and enable it to make the new repository this Project"
            );
            RepoIdentity::Recreated { recorded, now }
        }
        Ok(None) => RepoIdentity::Unknown,
        Err(e) => {
            tracing::warn!(connection = %conn.id, repo = %label, error = %e, "the repository's id could not be recorded");
            RepoIdentity::Unknown
        }
    }
}

/// The refusal of a hook registration for a repository created again on
/// the forge under a Project's name: the hook would send its events here,
/// where they are refused.
pub(crate) fn recreated_refusal(repo: &RepoRef, recorded: u64, now: u64) -> String {
    format!(
        "{}/{} was deleted and created again on the forge (id {recorded} when it was enabled, \
         {now} now), so its events are refused and no webhook was registered. Disable and \
         enable it to make the new repository this Project",
        repo.owner, repo.name
    )
}

/// The repository id a delivery carries (`repository.id`, sent by GitHub
/// and Forgejo on every repository event), read from the verified body.
/// Only compared with the recorded id, never recorded.
pub(crate) fn delivered_repo_id(payload: &serde_json::Value) -> Option<u64> {
    payload
        .pointer("/repository/id")
        .and_then(serde_json::Value::as_u64)
}
