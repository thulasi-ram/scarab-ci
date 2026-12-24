//! Which log lines the process writes.

/// kube's own line for each failed request: an ERROR that names no request.
/// What asked for the request logs or returns the failure itself.
const KUBE_REQUESTS_OFF: &str = "kube_client::client::builder=off";

/// The filter's directives: `rust_log`, or `info` without one, and
/// [`KUBE_REQUESTS_OFF`] unless `rust_log` names `kube_client` itself.
pub fn directives(rust_log: Option<&str>) -> String {
    let own = match rust_log.map(str::trim) {
        None => "info",
        // What an empty RUST_LOG means to the filter without the addition.
        Some("") => "error",
        Some(own) => own,
    };
    if own.contains("kube_client") {
        own.to_string()
    } else {
        format!("{own},{KUBE_REQUESTS_OFF}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: kube's line back at the chart's level or the default; an
    /// operator's own `kube_client` level overridden; an operator's filter
    /// lost.
    #[test]
    fn kubes_request_errors_are_off_unless_rust_log_names_kube() {
        for (rust_log, filter) in [
            (None, "info,kube_client::client::builder=off"),
            (Some("info"), "info,kube_client::client::builder=off"),
            (
                Some("warn,scarab=debug"),
                "warn,scarab=debug,kube_client::client::builder=off",
            ),
            (Some(""), "error,kube_client::client::builder=off"),
            (Some("info,kube_client=debug"), "info,kube_client=debug"),
        ] {
            assert_eq!(directives(rust_log), filter, "{rust_log:?}");
        }
    }
}
