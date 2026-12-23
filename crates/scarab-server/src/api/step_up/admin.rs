//! An Owner's passkey reset (ADR-0073 §10):
//! `POST /v1/orgs/{org}/members/{id}/passkeys/reset`, the always-ask crown
//! jewel `passkey.reset`. The caller must be Owner of the Org, the target a
//! member of it — and, because a passkey is not Org-scoped, the caller must
//! be Owner of EVERY Org the target belongs to (or a bootstrap owner). The
//! operator's break-glass and grant are [`crate::step_up::admin`].

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::{Extension, Json};

use scarab_identity::{security_event_kind as kind, Action, Role, Scope};

use crate::api::step_up::ceremony::service;
use crate::auth::{authenticate, AuthState};
use crate::base::error::ApiError;
use crate::step_up::admin::PasskeyResetDto;
use crate::step_up::state::StepUpState;
use crate::step_up::{event, store_err, GuardCtx};

/// Reset a member's passkeys (an Owner; always-ask).
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/members/{id}/passkeys/reset",
    params(
        ("org" = String, Path, description = "org"),
        ("id" = String, Path, description = "the member's Principal id (a handle is accepted too)")
    ),
    summary = "Reset a member's passkeys (Owner, always-ask step-up)",
    responses(
        (status = 200, body = PasskeyResetDto),
        (status = 403, description = "`step_up_required` (mode `action`); not an Owner of the Org; or the member also belongs to an Org you do not own (not named)"),
        (status = 404, description = "not a member of the Org, or step-up is off")
    )
)]
pub(crate) async fn reset_member_passkeys(
    State(st): State<StepUpState>,
    ctx: Option<Extension<GuardCtx>>,
    headers: HeaderMap,
    Path((org, subject)): Path<(String, String)>,
) -> Result<Json<PasskeyResetDto>, ApiError> {
    let svc = service(&st.step_up)?;
    let caller = authenticate(&st, &headers, Action::Administer).await?;
    let org_scope = Scope::Org(org.clone());
    if caller.role_in(&st, &org_scope).await? != Some(Role::Owner) {
        return Err(ApiError::Forbidden);
    }
    // The live Principal the path names — a merged (folded) id followed to
    // its target, exactly as the break-glass resolves it — used for every
    // check and every removal below: bindings, tokens and passkeys live
    // under it, not under an alias.
    let subject = live_subject(&st, &subject).await?;
    // Messages name the person by handle (ADR-0080 §3).
    let handle = crate::base::people::People::lookup(st.identities.as_deref(), [subject.as_str()])
        .await
        .handle(&subject);
    let rbac = st.rbac.as_ref().ok_or(ApiError::NotFound)?;
    let orgs = rbac.orgs_of(&subject).await.map_err(store_err)?;
    if !orgs.iter().any(|o| o == &org) {
        return Err(ApiError::NotFound);
    }
    // Owner of every Org the target is in, or a bootstrap owner (a human —
    // never a token, whose authority is one scope).
    let bootstrap = caller.grant.is_none()
        && crate::auth::tokens::token_owner_roles(&st, &caller.principal.subject)
            .await
            .contains(&Role::Owner);
    // An install-wide owner's passkeys are reset only by a bootstrap owner:
    // binding them into a small Org must not hand that Org's Owner the
    // power to reopen their first-passkey path.
    if !bootstrap && is_install_owner(&st, &subject).await? {
        return Err(ApiError::Denied(format!(
            "`{handle}` is an install-wide owner: only a bootstrap owner can reset their \
             passkeys"
        )));
    }
    if !bootstrap {
        for o in &orgs {
            if caller.role_in(&st, &Scope::Org(o.clone())).await? != Some(Role::Owner) {
                // Which other Orgs the member is in is those Orgs' business:
                // the refusal does not name them.
                return Err(ApiError::Denied(format!(
                    "`{handle}` also belongs to an Org you do not own: a passkey is not \
                     Org-scoped, so only an Owner of every Org they belong to (or a bootstrap \
                     owner) can reset theirs"
                )));
            }
        }
    }
    let now = st.clock.now().await.0;
    let mut ev = event(
        kind::PASSKEY_RESET,
        &subject,
        caller.event_label(),
        Some(org.clone()),
        now,
    );
    ev.op = Some("passkey.reset".into());
    ev.target = Some(format!("{org}/{subject}"));
    ev.confirmation_id = ctx.and_then(|Extension(c)| c.confirmation_id());
    ev.session_hash = caller.session.as_ref().map(|s| s.id_hash.clone());
    // The event lands in this Org's log: it names no other Org the member
    // belongs to.
    ev.detail = serde_json::json!({ "reset_by": caller.principal.subject });
    let reset = svc.reset_passkeys(&subject, ev).await?;
    Ok(Json(PasskeyResetDto {
        subject,
        handle,
        removed: reset.removed,
        windows_revoked: reset.windows_revoked,
    }))
}

/// `subject` followed through merges to the live Principal
/// ([`scarab_identity::resolve_principal`]). An id no Principal was ever
/// minted for (a binding made before anyone signed in) is kept as is; with
/// no identity store there is nothing to follow. Fails closed: a store
/// error refuses.
async fn live_subject(st: &StepUpState, subject: &str) -> Result<String, ApiError> {
    let Some(store) = st.identities.as_ref() else {
        return Ok(subject.to_string());
    };
    Ok(scarab_identity::resolve_principal(store.as_ref(), subject)
        .await
        .map_err(|e| {
            tracing::error!(%subject, error = %e, "a passkey reset could not read its Principal");
            ApiError::Unavailable(format!(
                "could not resolve `{subject}` to its Principal, so nothing was reset. An \
                 operator finds the error in the server's log"
            ))
        })?
        .unwrap_or_else(|| subject.to_string()))
}

/// Is `subject` an install-wide (bootstrap) owner — by id (aliases
/// included), or by a verified email of one of its linked identities under
/// that provider's owners rules? Fails closed: an identity store error
/// refuses rather than answering "no".
async fn is_install_owner(st: &StepUpState, subject: &str) -> Result<bool, ApiError> {
    if !crate::auth::tokens::token_owner_roles(st, subject)
        .await
        .is_empty()
    {
        return Ok(true);
    }
    let Some(store) = st.identities.as_ref() else {
        return Ok(false);
    };
    let identities = store.identities_of(subject).await.map_err(|e| {
        tracing::error!(%subject, error = %e, "a passkey reset could not read the person's identities");
        ApiError::Unavailable(format!(
            "could not read `{subject}`'s identities to tell whether they are an install-wide \
             owner, so nothing was reset. An operator finds the error in the server's log"
        ))
    })?;
    let mut names = vec![subject.to_string()];
    if let Ok(Some(p)) = store.principal(subject).await {
        names.push(p.handle);
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    Ok(identities.iter().any(|i| {
        let email = i.email.as_deref().filter(|_| i.email_verified);
        email.is_some()
            && st
                .auth_ports()
                .oauth_providers
                .iter()
                .filter(|p| p.provider_id() == i.provider)
                .any(|p| p.matches_owner(&names, email))
    }))
}
