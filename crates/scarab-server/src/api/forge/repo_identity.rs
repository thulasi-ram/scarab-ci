//! The `AppState` side of repository identity (git-bug 38f1443): the
//! ports a handler reads it with, closing Diagnoses after a write, and what
//! a refused delivery does. The check itself is
//! [`crate::launch::repo_identity`].

use scarab_engine::stores::LeaseStore;
use scarab_forge::RepoRef;

use crate::launch::repo_identity::{compare_repo_identity, IdentityPorts};
use crate::state::AppState;

/// The ports a handler of `st` reads and records repository identity with,
/// through `connections` (the state's store, already unwrapped).
pub(crate) fn identity_ports<'a>(
    st: &'a AppState,
    connections: &'a dyn scarab_forge::ForgeConnectionStore,
) -> IdentityPorts<'a> {
    IdentityPorts {
        connections,
        diagnoses: st.diagnoses.as_deref(),
        clock: st.clock.as_ref(),
    }
}

/// The Diagnosis store of `st`, when it keeps Diagnoses.
pub(crate) fn diagnoses(
    st: &AppState,
) -> Option<std::sync::Arc<dyn scarab_project::repair::DiagnosisStore>> {
    st.diagnoses.clone()
}

/// Close the open Diagnoses whose Project was disabled, moved or records
/// another id now: after a write that may have done so. A failure is
/// logged; the repository check closes them within the hour.
pub(crate) async fn sweep_diagnoses(st: &AppState) {
    let Some(store) = st.diagnoses.as_deref() else {
        return;
    };
    match store.sweep(st.clock.now().await.0).await {
        Ok(cleared) => {
            for (id, why) in cleared {
                tracing::info!(diagnosis = %id, why = why.as_str(), "a Diagnosis was closed: its Project changed");
            }
        }
        Err(e) => tracing::warn!(error = %e, "the open Diagnoses could not be checked"),
    }
}

/// The repository id a delivery carries (`repository.id`, sent by GitHub
/// and Forgejo on every repository event), read from the verified body.
/// Only compared with the recorded id, never recorded.
pub(crate) fn delivered_repo_id(payload: &serde_json::Value) -> Option<u64> {
    payload
        .pointer("/repository/id")
        .and_then(serde_json::Value::as_u64)
}

/// How long after a refused delivery of a repository another one reads the
/// forge again, when no Diagnosis is open for it.
const DELIVERY_READ_EVERY_MS: i64 = 10 * 60 * 1000;

/// A delivery naming `repo` with another id than the one `bound` records
/// was refused. Returns the open Diagnosis's id, for the answer and the
/// log. With none open, and the delivery carrying an id, the forge is read
/// in the background, at most once per [`DELIVERY_READ_EVERY_MS`] per
/// connection and repository across every replica (a periodic claim on the
/// lease port), so the refusal does not wait on the forge: the facts come
/// from the forge, never from the delivery.
pub(crate) async fn after_refused_delivery(
    st: &AppState,
    bound: &scarab_forge::ResolvedRepo,
    repo: &RepoRef,
    delivered_id: Option<u64>,
) -> Option<String> {
    let store = st.diagnoses.clone()?;
    match store.open_for_repository(repo).await {
        Ok(Some(d)) => return Some(d.id),
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(error = %e, "the open Diagnoses could not be read");
            return None;
        }
    }
    delivered_id?;
    let (Some(connections), Some(forge)) = (st.connections.clone(), st.forge.clone()) else {
        return None;
    };
    let claim = format!(
        "delivery-read:{}:{}/{}",
        bound.connection.id, repo.owner, repo.name
    );
    let now = st.clock.now().await.0;
    match st
        .db
        .claim_periodic(&claim, DELIVERY_READ_EVERY_MS, now)
        .await
    {
        Ok(true) => {}
        Ok(false) => return None,
        Err(e) => {
            tracing::warn!(error = %e, "a refused delivery's forge read could not be claimed");
            return None;
        }
    }
    let (bound, repo, clock) = (bound.clone(), repo.clone(), st.clock.clone());
    tokio::spawn(async move {
        let ports = IdentityPorts {
            connections: connections.as_ref(),
            diagnoses: Some(store.as_ref()),
            clock: clock.as_ref(),
        };
        compare_repo_identity(ports, forge.as_ref(), &bound, &repo).await;
    });
    None
}
