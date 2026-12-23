//! The review and Repair of a `repository_recreated` Diagnosis: a
//! repository created again on the forge takes over the Project. Before the
//! Repair the forge is read again: the name must still answer the new id,
//! the repository the Project recorded must not exist under another name,
//! and the new repository's owner must be the connection's account when
//! both are known.

use scarab_forge::{ForgeError, RepoRef};
use scarab_project::repair::{
    DiagnosisFacts, DiagnosisStore, Noted, Observation, RepairHow, RepositoryRecreated,
};

use super::{conflict, refusal, store_err, DiagnosisReviewDto, Repairing};
use crate::base::error::ApiError;
use crate::base::forge::connections_config::connection_adapter;
use crate::base::forge::logged_words;
use crate::state::AppState;

/// What the forge says now of `f`, for its review.
pub(super) async fn review(st: &AppState, f: &RepositoryRecreated) -> DiagnosisReviewDto {
    let live = live_check(st, f).await;
    DiagnosisReviewDto {
        forge_answers_id: live.answer.as_ref().ok().map(|a| a.id),
        recorded_repository_now: live
            .renamed_to
            .as_ref()
            .map(|r| format!("{}/{}", r.owner, r.name)),
        blocked: live.refusal(f).map(|(_, why)| why),
        notes: Vec::new(),
    }
}

/// The record's target: the Project and its ids.
pub(super) fn target(f: &RepositoryRecreated) -> String {
    format!(
        "{}/{} id {} -> {}",
        f.owner, f.name, f.recorded_id, f.new_id
    )
}

/// Repair `f`: confirm it on the forge, apply it, register the webhook on
/// the new repository. What is left for a person.
pub(super) async fn repair(
    r: Repairing<'_>,
    f: &RepositoryRecreated,
) -> Result<(scarab_project::repair::Diagnosis, Vec<String>), ApiError> {
    let live = live_check(r.st, f).await;
    if let Some((code, message)) = live.refusal(f) {
        settle_stale(r.store, f, &live, r.now).await;
        return Err(conflict(code, message));
    }
    let owner_unchecked = owner_check(r.st, r.id, f).await?;
    let how = RepairHow {
        by: r.by.clone(),
        confirmed_on_forge: true,
        owner_unchecked,
        hook_ready: false,
    };
    let repaired = match r
        .store
        .apply(r.id, &how, &r.event, r.now)
        .await
        .map_err(store_err)?
    {
        Ok(d) => d,
        Err(refused) => return Err(refusal(refused)),
    };
    tracing::info!(
        diagnosis = %r.id,
        org = %r.org,
        repo = %format!("{}/{}", f.owner, f.name),
        recorded = f.recorded_id,
        new = f.new_id,
        "repair: the new repository is the Project now"
    );
    let follow_up = register_new_hook(r.st, f).await.into_iter().collect();
    Ok((repaired, follow_up))
}

/// What the forge says now of a recreated repository's Diagnosis.
struct LiveCheck {
    /// The forge's answer for the name.
    answer: Result<scarab_forge::RepoIdentityRead, Unread>,
    /// The name the recorded repository has now, when it still exists.
    renamed_to: Option<RepoRef>,
    /// The recorded repository's lookup failed for another reason than
    /// "no such id" or "this adapter cannot look".
    rename_unread: Option<String>,
}

/// Why the name has no answer.
enum Unread {
    /// The forge has no repository of the name.
    NoSuchRepository,
    /// It was not read; the reason is for a person.
    Because(String),
}

impl LiveCheck {
    /// Why a Repair would be refused now, with its code; `None` when the
    /// forge confirms the facts.
    fn refusal(&self, f: &RepositoryRecreated) -> Option<(&'static str, String)> {
        let label = format!("{}/{}", f.owner, f.name);
        match &self.answer {
            Err(Unread::NoSuchRepository) => {
                return Some((
                    "diagnosis_stale",
                    format!("the forge has no repository {label} any more; nothing was changed"),
                ))
            }
            Err(Unread::Because(why)) => {
                return Some((
                    "forge_unread",
                    format!("it is not known which repository {label} is now: {why}"),
                ))
            }
            Ok(a) if a.id == f.recorded_id => {
                return Some((
                    "diagnosis_stale",
                    format!(
                        "the forge answers id {} for {label} again, the one the Project records: \
                         there is nothing to repair",
                        a.id
                    ),
                ))
            }
            Ok(a) if a.id != f.new_id => {
                return Some((
                    "diagnosis_stale",
                    format!(
                        "the forge answers id {} for {label} now, not {}: the repository was \
                         created again once more; review the new Diagnosis",
                        a.id, f.new_id
                    ),
                ))
            }
            Ok(a) if owner_changed(f, a.owner_id) => {
                return Some((
                    "diagnosis_stale",
                    format!(
                        "the new {label} has another owner on the forge since it was \
                         diagnosed; review the new Diagnosis"
                    ),
                ))
            }
            Ok(_) => {}
        }
        if let Some(now) = &self.renamed_to {
            return Some((
                "repair_blocked",
                format!(
                    "repository id {} is not deleted: it is {}/{} on the forge now, renamed \
                     away from {label}. The new {label} is another repository. Rename it back on \
                     the forge, or enable {}/{} as its own Project; disable {label} if it should \
                     not run",
                    f.recorded_id, now.owner, now.name, now.owner, now.name
                ),
            ));
        }
        if let Some(why) = &self.rename_unread {
            return Some((
                "forge_unread",
                format!(
                    "it is not known whether repository id {} still exists under another name: {why}",
                    f.recorded_id
                ),
            ));
        }
        None
    }
}

/// Read the forge for `f`: the name's answer, and what became of the
/// recorded repository.
async fn live_check(st: &AppState, f: &RepositoryRecreated) -> LiveCheck {
    let repo = f.repo();
    let conn = match st.connections.as_ref() {
        Some(c) => c.get_connection(&f.connection_id).await.ok().flatten(),
        None => None,
    };
    let Some(conn) = conn else {
        let why = format!("connection `{}` is gone", f.connection_id);
        return LiveCheck {
            answer: Err(Unread::Because(why)),
            renamed_to: None,
            rename_unread: None,
        };
    };
    let forge =
        match connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), &conn).await {
            Ok(forge) => forge,
            Err(_) => {
                return LiveCheck {
                    answer: Err(Unread::Because(format!(
                        "no forge adapter for connection `{}`",
                        conn.id
                    ))),
                    renamed_to: None,
                    rename_unread: None,
                }
            }
        };
    let answer = forge.repository_identity(&repo).await.map_err(|e| match e {
        ForgeError::NotFound(_) => Unread::NoSuchRepository,
        e => Unread::Because(logged_words(&e)),
    });
    let (renamed_to, rename_unread) = match forge.repository_named_by_id(&repo, f.recorded_id).await
    {
        Ok(now) if now != repo => (Some(now), None),
        Ok(_) | Err(ForgeError::NotFound(_)) | Err(ForgeError::Unsupported(_)) => (None, None),
        Err(e) => (None, Some(logged_words(&e))),
    };
    LiveCheck {
        answer,
        renamed_to,
        rename_unread,
    }
}

/// Whether the forge names another owner for the diagnosed new repository
/// than the Diagnosis recorded (both known).
fn owner_changed(f: &RepositoryRecreated, now: Option<u64>) -> bool {
    now.is_some() && f.new_owner_id.is_some() && now != f.new_owner_id
}

/// After a live check refused the Repair, bring the Diagnosis in line with
/// what the forge said: close it, or open the one that replaces it.
async fn settle_stale(
    store: &dyn DiagnosisStore,
    f: &RepositoryRecreated,
    live: &LiveCheck,
    at: i64,
) {
    let repo = f.repo();
    let result = match &live.answer {
        Err(Unread::NoSuchRepository) => store
            .observe(&Observation::RepositoryGone { repo }, at)
            .await
            .map(|_| ()),
        Ok(a) if a.id == f.recorded_id => store
            .observe(&Observation::RepositoryId { repo, id: a.id }, at)
            .await
            .map(|_| ()),
        // Created again once more, or the same new repository under
        // another owner: the new facts replace the Diagnosis.
        Ok(a) if a.id != f.new_id || owner_changed(f, a.owner_id) => {
            let facts = DiagnosisFacts::RepositoryRecreated(RepositoryRecreated {
                new_id: a.id,
                new_owner_id: a.owner_id,
                new_owner_login: a.owner_login.clone(),
                new_created_at: a.created_at.clone(),
                ..f.clone()
            });
            store.note(&facts, at).await.map(|n| {
                if let Noted::Opened(id) = n {
                    tracing::warn!(diagnosis = %id, "the repository changed on the forge since it was diagnosed; a new Diagnosis replaces the old one");
                }
            })
        }
        _ => Ok(()),
    };
    if let Err(e) = result {
        tracing::warn!(error = %e, "the Diagnosis could not be brought up to date");
    }
}

/// Whether the Repair must go ahead without comparing the new repository's
/// owner with the connection's account (red team B1). A Forgejo
/// connection whose account is unknown tries to record it first. When the
/// owner still cannot be compared and the connection has other
/// repositories an admin's read ties to its account, the Repair is
/// refused: the new id would otherwise stand beside them unchecked. The
/// refusal names what helps: a re-sync records a Forgejo account, GitHub
/// reports its own with a delivery, and an owner the forge did not report
/// leaves only the operator's `--owner-unchecked`. Otherwise it goes ahead,
/// and the store marks the new id unproven.
async fn owner_check(st: &AppState, id: &str, f: &RepositoryRecreated) -> Result<bool, ApiError> {
    let Some(connections) = st.connections.as_deref() else {
        return Ok(true);
    };
    let Some(mut conn) = connections
        .get_connection(&f.connection_id)
        .await
        .map_err(|e| ApiError::Db(scarab_engine::DbError::Other(e.to_string())))?
    else {
        return Ok(true);
    };
    if conn.kind == scarab_forge::ForgeKind::Forgejo && conn.account_id.is_none() {
        if let Ok(adapter) =
            connection_adapter(st.forge.as_ref(), st.forge_adapters.as_deref(), &conn).await
        {
            if let Ok(Some(id)) = crate::base::oauth::forge_account::record_forgejo_account(
                connections,
                adapter.as_ref(),
                &conn,
                crate::base::oauth::forge_account::AccountProof::OwnsABoundRepository,
            )
            .await
            {
                conn.account_id = Some(id);
            }
        }
    }
    if f.new_owner_id.is_some() && conn.account_id.is_some() {
        return Ok(false);
    }
    let others = connections
        .admin_read_repo_ids(&conn.id, 50)
        .await
        .map_err(|e| ApiError::Db(scarab_engine::DbError::Other(e.to_string())))?
        .into_iter()
        .filter(|(r, _)| r.owner != f.owner || r.name != f.name)
        .count();
    if others > 0 {
        let operator = format!(
            "an operator can apply it with `scarab-server admin repair apply {id} \
             --owner-unchecked`"
        );
        let why = match (f.new_owner_id, conn.kind) {
            (None, _) => format!(
                "the forge did not report who owns the new {}/{}, so it cannot be compared with \
                 the account connection `{}` serves, and reading again will not change that; \
                 {operator}",
                f.owner, f.name, conn.id
            ),
            (Some(_), scarab_forge::ForgeKind::Forgejo) => format!(
                "the account connection `{}` serves is not known, so the owner of the new {}/{} \
                 cannot be compared with it. Re-sync the connection so its account is \
                 recorded, then repair again",
                conn.id, f.owner, f.name
            ),
            (Some(_), _) => format!(
                "the account connection `{}` serves is not known yet (GitHub reports it with the \
                 installation's next delivery), so the owner of the new {}/{} cannot be \
                 compared with it. Repair again once it is recorded, or {operator}",
                conn.id, f.owner, f.name
            ),
        };
        return Err(conflict(
            "repair_blocked",
            format!("{why}; nothing was changed"),
        ));
    }
    Ok(true)
}

/// Register the webhook on the new repository, for a Forgejo connection.
/// The line to show when it failed.
async fn register_new_hook(st: &AppState, f: &RepositoryRecreated) -> Option<String> {
    let conn = st
        .connections
        .as_ref()?
        .get_connection(&f.connection_id)
        .await
        .ok()
        .flatten()?;
    if conn.kind != scarab_forge::ForgeKind::Forgejo {
        return None;
    }
    let outcome =
        crate::api::forge::hooks::try_register_webhook(st, &conn, &f.repo(), Vec::new()).await;
    match outcome.failure() {
        None => None,
        Some(e) => Some(format!(
            "The webhook could not be registered on the new {}/{}: {e}. Press Register webhook \
             on its Settings tab (for a connection declared in configuration, the server's next \
             start registers it)",
            f.owner, f.name
        )),
    }
}
