//! How long a new credential lasts at most (ADR-0111 §6).

use scarab_identity::MAX_API_TOKEN_DAYS;

use crate::base::config::ConfigError;

/// The longest a login session can last: what it was before there was a limit
/// to set.
const MAX_SESSION_HOURS: u32 = 24;

const MS_PER_HOUR: i64 = 60 * 60 * 1000;

/// The limits an operator sets. Credentials that exist keep their expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialLimits {
    /// The most days an API token, agent token, service account token or
    /// connected app is made for.
    pub token_days: u32,
    /// How many hours a session lasts.
    pub session_hours: u32,
}

impl Default for CredentialLimits {
    fn default() -> Self {
        Self {
            token_days: MAX_API_TOKEN_DAYS,
            session_hours: MAX_SESSION_HOURS,
        }
    }
}

impl CredentialLimits {
    /// Read both: unset or blank is the most there can be, and anything but a
    /// number in range refuses the boot.
    pub(in crate::base::config) fn from_env(
        env: &impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let limit = |name: &'static str, chart, unit, max: u32| {
            let raw = env(name).unwrap_or_default();
            match raw.trim() {
                "" => Ok(max),
                text => match text.parse::<u32>() {
                    Ok(n) if (1..=max).contains(&n) => Ok(n),
                    _ => Err(ConfigError::InvalidCredentialLimit {
                        env: name,
                        chart,
                        unit,
                        max,
                        got: text.to_string(),
                    }),
                },
            }
        };
        Ok(Self {
            token_days: limit(
                "SCARAB_MAX_TOKEN_DAYS",
                "scarab.tokens.maxDays",
                "days",
                MAX_API_TOKEN_DAYS,
            )?,
            session_hours: limit(
                "SCARAB_MAX_SESSION_HOURS",
                "scarab.sessions.maxHours",
                "hours",
                MAX_SESSION_HOURS,
            )?,
        })
    }

    pub(crate) fn session_ms(self) -> i64 {
        i64::from(self.session_hours) * MS_PER_HOUR
    }

    pub(crate) fn token_ms(self) -> i64 {
        i64::from(self.token_days) * 24 * MS_PER_HOUR
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a typo or a zero that lifts the limit, or makes credentials that
    /// end at once; and a limit above what a token could ever last.
    #[test]
    fn a_limit_out_of_range_refuses_the_boot_and_names_the_chart_value() {
        let with = |name: &str, value: &str| {
            let (name, value) = (name.to_string(), value.to_string());
            CredentialLimits::from_env(&move |asked: &str| (asked == name).then(|| value.clone()))
        };
        assert_eq!(
            CredentialLimits::from_env(&|_: &str| None).unwrap(),
            CredentialLimits {
                token_days: 365,
                session_hours: 24
            }
        );
        for (name, chart, max) in [
            ("SCARAB_MAX_TOKEN_DAYS", "scarab.tokens.maxDays", 365),
            ("SCARAB_MAX_SESSION_HOURS", "scarab.sessions.maxHours", 24),
        ] {
            for good in ["1".to_string(), " 7 ".into(), max.to_string(), "".into()] {
                with(name, &good).unwrap_or_else(|e| panic!("{name}={good}: {e}"));
            }
            for bad in [
                "0".to_string(),
                (max + 1).to_string(),
                "-1".into(),
                "7d".into(),
            ] {
                let said = with(name, &bad).unwrap_err().to_string();
                assert!(
                    said.contains(chart) && said.contains(&max.to_string()),
                    "{said}"
                );
            }
        }
    }
}
