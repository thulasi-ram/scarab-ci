//! Where a step credential exchange's requests go (ADR-0090, git-bug
//! b4f62b0). The broker, which sends them, and the exchanger, which tells
//! the plugin the host its signature must cover, both ask
//! [`resolve_exchange_destination`], so they cannot disagree on a host.

use scarab_plugin::StepCredentialRegistration;

/// The resolved destination of one exchange.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExchangeDestination {
    /// `https://host[:port]`: the bound base URL, its placeholder filled in
    /// when it is the manifest's host template.
    pub base_url: String,
    /// `host[:port]`, as the `Host` header of a request there has it (the
    /// scheme's own port left out).
    pub authority: String,
}

/// The destination of the exchange requests for an identity with
/// `settings`, when the exchange's connection is bound to `bound`
/// ([`StepCredentialRegistration::exchange_base_url`]), or why there is
/// none; the message names no setting's value.
///
/// A filled-in template is parsed as the HTTP client parses it, and the host
/// must come back as assembled: a label the parser would read as something else (an
/// `xn--` label that is not valid) has no destination.
pub(crate) fn resolve_exchange_destination(
    registration: &StepCredentialRegistration,
    bound: &str,
    settings: &serde_json::Map<String, serde_json::Value>,
) -> Result<ExchangeDestination, String> {
    let base_url = registration
        .exchange_base_url(bound, settings)
        .map_err(|e| e.to_string())?;
    let url = reqwest::Url::parse(&base_url)
        .map_err(|_| "the exchange's destination is not a URL".to_string())?;
    let host = url
        .host_str()
        .ok_or("the exchange's destination has no host")?;
    let authority = match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    if base_url != bound && base_url != format!("https://{host}") {
        return Err("the exchange's destination does not read back as the host it names".into());
    }
    Ok(ExchangeDestination {
        base_url,
        authority,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The base URL requests go to and the `Host` a plugin signs, for a
    /// template, a fixed host and a fixed host with a port. A label that is
    /// one to DNS and to the manifest, and that the URL parser cannot read
    /// back (`xn--` and no punycode), has no destination; the message does
    /// not hold it.
    ///
    /// Kills: a port left out of the signed host; a filled-in host that is
    /// not read back, so the client asks for another one than was signed.
    #[test]
    fn the_signed_host_is_the_one_requests_go_to() {
        let registration: StepCredentialRegistration = serde_json::from_value(json!({
            "settings": {"region": {"pattern": "[a-z0-9-]+"}},
            "exchange": {
                "connection": "sessions",
                "host": "sessions.{region}.vendor.example",
                "requests": {"create_session": {"method": "POST", "path": "/sessions"}}
            }
        }))
        .unwrap();
        let template = "https://sessions.{region}.vendor.example";
        for (bound, region, expected) in [
            (
                template,
                "eu-west-1",
                Some((
                    "https://sessions.eu-west-1.vendor.example",
                    "sessions.eu-west-1.vendor.example",
                )),
            ),
            (
                "https://proxy.example",
                "eu-west-1",
                Some(("https://proxy.example", "proxy.example")),
            ),
            (
                "https://proxy.example:8443",
                "eu-west-1",
                Some(("https://proxy.example:8443", "proxy.example:8443")),
            ),
            (template, "xn--99999999", None),
        ] {
            let settings = json!({ "region": region });
            let resolved =
                resolve_exchange_destination(&registration, bound, settings.as_object().unwrap());
            match (resolved, expected) {
                (Ok(d), Some((base_url, authority))) => {
                    assert_eq!(
                        (d.base_url.as_str(), d.authority.as_str()),
                        (base_url, authority)
                    );
                }
                (Err(why), None) => assert!(!why.contains(region), "{why}"),
                (got, want) => panic!("{bound} for {region}: {got:?}, not {want:?}"),
            }
        }
    }
}
