//! `SCARAB_ACCESS_LOG`.

use super::{cli, dev_env};
use crate::base::config::{AccessLog, Config, ConfigError};

/// Kills: a word the server does not know taken for one of the two, which
/// leaves an admin sure of a record that is not written.
#[test]
fn the_access_log_takes_two_words_and_no_other() {
    let mode = |vars: &'static [(&'static str, &'static str)]| {
        Config::resolve_from(&cli(Some("postgres://x")), dev_env(vars)).map(|c| c.access_log)
    };
    assert_eq!(mode(&[]), Ok(AccessLog::default()));
    assert_eq!(
        mode(&[("SCARAB_ACCESS_LOG", " ")]),
        Ok(AccessLog::default())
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
