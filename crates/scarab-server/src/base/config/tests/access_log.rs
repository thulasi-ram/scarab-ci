//! `SCARAB_ACCESS_LOG`.

use super::{cli, dev_env};
use crate::base::config::{AccessLog, Config, ConfigError};

/// Kills: a word the server does not know taken for one of the two, which
/// leaves an admin sure of a record that is not written; an unset or blank
/// setting that turns the record off.
#[test]
fn the_access_log_is_on_unless_it_is_set_to_off() {
    let mode = |vars: &'static [(&'static str, &'static str)]| {
        Config::resolve_from(&cli(Some("postgres://x")), dev_env(vars)).map(|c| c.access_log)
    };
    assert_eq!(mode(&[]), Ok(AccessLog::Sensitive));
    assert_eq!(
        mode(&[("SCARAB_ACCESS_LOG", " ")]),
        Ok(AccessLog::Sensitive)
    );
    assert_eq!(
        mode(&[("SCARAB_ACCESS_LOG", "sensitive")]),
        Ok(AccessLog::Sensitive)
    );
    assert_eq!(mode(&[("SCARAB_ACCESS_LOG", "off")]), Ok(AccessLog::Off));
    assert_eq!(
        mode(&[("SCARAB_ACCESS_LOG", "all")]),
        Err(ConfigError::InvalidAccessLog("all".into()))
    );
}
