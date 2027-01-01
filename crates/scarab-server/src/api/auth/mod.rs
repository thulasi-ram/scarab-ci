//! Sign-in, identities, roles and API tokens.

pub mod access_review;
pub mod all_orgs;
pub mod end_sessions;
pub mod identities;
pub mod login;
pub mod me;
pub mod members;
pub(crate) mod org_people;
pub mod person_access;
pub mod rbac;
pub mod service_accounts;
pub mod session;
pub mod sign_ins;
pub mod tokens;
pub mod visitors;

/// A role named in a request body, or 400 naming the four.
pub(crate) fn parse_role_name(
    name: &str,
) -> Result<scarab_identity::Role, crate::base::error::ApiError> {
    scarab_identity::Role::parse(name).ok_or_else(|| {
        crate::base::error::ApiError::BadRequest(format!(
            "unknown role `{name}` (want viewer|member|admin|owner)"
        ))
    })
}
