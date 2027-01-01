//! `SCARAB_ACCESS_LOG`: whether the server writes down who read a log, a file or
//! a security record.

use crate::base::config::error::ConfigError;

/// Which reads get a line in the server's own log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AccessLog {
    /// Each read of an operation the catalog calls sensitive.
    Sensitive,
    /// None. This is the one place that says what an unset setting means; the
    /// chart passes nothing on when `scarab.accessLog` is empty.
    #[default]
    Off,
}

impl AccessLog {
    pub(in crate::base::config) fn from_env(
        env: &impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        match env("SCARAB_ACCESS_LOG").as_deref().map(str::trim) {
            None | Some("") => Ok(Self::default()),
            Some("sensitive") => Ok(Self::Sensitive),
            Some("off") => Ok(Self::Off),
            Some(other) => Err(ConfigError::InvalidAccessLog(other.to_string())),
        }
    }

    pub fn is_on(self) -> bool {
        self == Self::Sensitive
    }

    /// The startup report's line.
    pub(in crate::base::config) fn report(self) -> String {
        match self {
            Self::Sensitive => "access log: a line for each read of a log, a file or a security \
                                record"
                .to_string(),
            Self::Off => "access log: off, nothing says who read a log or a file".to_string(),
        }
    }
}
