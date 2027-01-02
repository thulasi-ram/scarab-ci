//! `SCARAB_PRIVACY_NOTICE_URL`: the company's own privacy notice, which the
//! sign-in page links to.

use crate::base::config::error::ConfigError;

/// `None` when it is unset or blank: the sign-in page then shows nothing.
/// Anything but an `https` address refuses the boot. It becomes a link on a page
/// anybody can open, so `javascript:` must not get there.
pub(in crate::base::config) fn from_env(
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Option<String>, ConfigError> {
    let set = env("SCARAB_PRIVACY_NOTICE_URL").map(|url| url.trim().to_string());
    let Some(raw) = set.filter(|url| !url.is_empty()) else {
        return Ok(None);
    };
    let refused = |why: &str| Err(ConfigError::InvalidPrivacyNoticeUrl(why.to_string()));
    let Ok(url) = reqwest::Url::parse(&raw) else {
        return refused("it is not a URL");
    };
    if url.scheme() != "https" {
        return refused("it does not start with https://");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return refused("it holds a user name or a password, and everybody can read it");
    }
    Ok(Some(url.to_string()))
}
