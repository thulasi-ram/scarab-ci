//! Role names as the API reads and writes them.

use crate::base::error::ApiError;

pub(crate) fn parse_role(s: &str) -> Result<scarab_identity::Role, ApiError> {
    Ok(match s {
        "viewer" => scarab_identity::Role::Viewer,
        "member" => scarab_identity::Role::Member,
        "admin" => scarab_identity::Role::Admin,
        "owner" => scarab_identity::Role::Owner,
        other => {
            return Err(ApiError::BadRequest(format!(
                "unknown role `{other}` (want viewer|member|admin|owner)"
            )))
        }
    })
}

pub(crate) fn role_name(r: scarab_identity::Role) -> &'static str {
    match r {
        scarab_identity::Role::Viewer => "viewer",
        scarab_identity::Role::Member => "member",
        scarab_identity::Role::Admin => "admin",
        scarab_identity::Role::Owner => "owner",
    }
}
