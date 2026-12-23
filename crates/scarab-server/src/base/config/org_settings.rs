//! The Environments and Policies the Helm chart owns (ADR-0101), read from
//! `SCARAB_ORG_SETTINGS` or its file. `scarab-server config check` reads
//! them with the same function as the server's start.

use scarab_org_settings::OrgSettings;

use crate::base::config::error::ConfigError;
use crate::base::orgs::org_name_problem;

/// The chart's org settings; `None` when neither variable is set, which
/// changes nothing: only a list that is there and empty releases what the
/// chart owned.
pub fn org_settings_from_env(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<OrgSettings>, ConfigError> {
    let (raw, source) = match env("SCARAB_ORG_SETTINGS").filter(|v| !v.trim().is_empty()) {
        Some(inline) => (inline, "SCARAB_ORG_SETTINGS".to_string()),
        None => match env("SCARAB_ORG_SETTINGS_FILE").filter(|v| !v.is_empty()) {
            Some(path) => {
                let raw = std::fs::read_to_string(&path).map_err(|e| {
                    ConfigError::InvalidOrgSettings(format!(
                        "cannot read SCARAB_ORG_SETTINGS_FILE {path}: {e}"
                    ))
                })?;
                (raw, format!("SCARAB_ORG_SETTINGS_FILE {path}"))
            }
            None => return Ok(None),
        },
    };
    let invalid = |why: String| ConfigError::InvalidOrgSettings(format!("{source}: {why}"));
    let settings = OrgSettings::parse(&raw).map_err(|e| invalid(e.to_string()))?;
    for (i, org) in settings.orgs.iter().enumerate() {
        if let Some(problem) = org_name_problem(org) {
            return Err(invalid(format!("org_settings[{i}]: {problem}")));
        }
    }
    Ok(Some(settings))
}
