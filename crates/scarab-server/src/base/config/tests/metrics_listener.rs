//! `SCARAB_METRICS_ADDR`.

use super::{cli, dev_env};
use crate::base::config::{Config, ConfigError};

fn metrics(vars: &'static [(&'static str, &'static str)]) -> Result<Option<String>, ConfigError> {
    Config::resolve_from(&cli(Some("postgres://x")), dev_env(vars)).map(|c| c.metrics_addr)
}

/// Kills: a listener nobody asked for; an address that cannot work found only
/// when it is bound, by an error that does not name the setting; the broker's
/// default address refused on an install without plugins.
#[test]
fn the_metrics_address_is_opt_in_and_no_other_listeners() {
    assert_eq!(metrics(&[]), Ok(None));
    assert_eq!(metrics(&[("SCARAB_METRICS_ADDR", " ")]), Ok(None));
    for addr in ["0.0.0.0:9090", "0.0.0.0:8090"] {
        let vars = Box::leak(Box::new([("SCARAB_METRICS_ADDR", addr)]));
        assert_eq!(metrics(vars), Ok(Some(addr.to_string())));
    }
    for (vars, names) in [
        (&[("SCARAB_METRICS_ADDR", "9090")][..], "ip:port"),
        (&[("SCARAB_METRICS_ADDR", "127.0.0.1:8080")], "SCARAB_ADDR"),
        (
            &[
                ("SCARAB_PLUGINS", "on"),
                ("SCARAB_METRICS_ADDR", "[::]:8090"),
            ],
            "SCARAB_BROKER_ADDR",
        ),
    ] {
        let refused = metrics(vars).expect_err(names);
        assert!(
            matches!(&refused, ConfigError::InvalidMetricsAddr(why) if why.contains(names)),
            "{refused:?}"
        );
    }
}
