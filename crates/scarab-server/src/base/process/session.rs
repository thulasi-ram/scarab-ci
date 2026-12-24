//! The name this process's Postgres sessions carry (`application_name`), so
//! that an operator, and `depot repair-records`, can tell which version each server
//! that is connected runs.

/// `scarab-server/` and the version.
pub const NAME: &str = concat!("scarab-server/", env!("CARGO_PKG_VERSION"));

/// What [`NAME`] starts with in every version that sets one.
const PREFIX: &str = "scarab-server/";

/// The version in a session's name, unless it is no Scarab's.
pub(crate) fn version_in(name: &str) -> Option<&str> {
    name.strip_prefix(PREFIX)?.split_whitespace().next()
}

/// Whether `version` is older than this one, or cannot be read.
pub(crate) fn is_older(version: &str) -> bool {
    let numbers = |version: &str| -> Option<Vec<u64>> {
        let release = version.split(['-', '+']).next()?;
        release.split('.').map(|n| n.parse().ok()).collect()
    };
    match (numbers(version), numbers(env!("CARGO_PKG_VERSION"))) {
        (Some(theirs), Some(ours)) => theirs < ours,
        _ => true,
    }
}

/// Name every session this process opens from now on: [`NAME`], and after it
/// the operator's own `PGAPPNAME`. An `application_name` in the database URL
/// wins over both. Call it before the process starts a second thread: the
/// environment is not safe to write after that.
pub fn name_sessions() {
    let own = std::env::var("PGAPPNAME").unwrap_or_default();
    std::env::set_var("PGAPPNAME", format!("{NAME} {own}").trim_end());
}
