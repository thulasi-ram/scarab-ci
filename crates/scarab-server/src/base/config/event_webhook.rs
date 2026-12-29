//! The one address Scarab sends events to, set by the operator. No API sets or
//! shows it, and nobody else can choose where events go.

use base64::Engine;

use crate::base::config::error::ConfigError;
use crate::base::config::Redacted;

const URL: &str = "SCARAB_EVENTS_WEBHOOK_URL";
const SECRET: &str = "SCARAB_EVENTS_WEBHOOK_SECRET";
const NAME: &str = "SCARAB_EVENTS_WEBHOOK_NAME";
const START_FROM: &str = "SCARAB_EVENTS_WEBHOOK_START_FROM";

/// Where events go, and the keys that sign them. `Debug` prints neither a key
/// nor the path of the address, which can hold a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventWebhook {
    /// What its place in the logs is kept under. A new name starts again.
    pub name: String,
    /// Where a new name starts: with the first event stored, or with the next
    /// one.
    pub from_beginning: bool,
    /// The address's host, which log lines may show.
    pub host: String,
    pub url: Redacted,
    /// One key, or two while one replaces the other.
    pub keys: Vec<SigningKey>,
}

/// The bytes after `whsec_`, decoded.
#[derive(Clone, PartialEq, Eq)]
pub struct SigningKey(Vec<u8>);

impl SigningKey {
    /// `None` unless `text` is `whsec_` and 24 to 64 bytes in base64, as
    /// Standard Webhooks asks.
    pub fn parse(text: &str) -> Option<Self> {
        let encoded = text.strip_prefix("whsec_")?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .ok()?;
        (24..=64).contains(&bytes.len()).then_some(Self(bytes))
    }

    /// The key itself. Named so every read site can be found.
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

impl EventWebhook {
    /// `None` without an address: nothing is sent. A key alone is no mistake,
    /// as an operator turns the webhook off by removing the address.
    pub fn from_env(env: &impl Fn(&str) -> Option<String>) -> Result<Option<Self>, ConfigError> {
        let set = |name: &str| {
            env(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let Some(address) = set(URL) else {
            return Ok(None);
        };
        // No message holds the value: the address can have a token in it.
        let refused = |why: &str| Err(ConfigError::InvalidEventWebhook(why.to_string()));
        let Ok(url) = reqwest::Url::parse(&address) else {
            return refused(&format!("{URL} is not a URL"));
        };
        let host = url.host_str().unwrap_or_default().to_string();
        if !url.username().is_empty() || url.password().is_some() {
            return refused(&format!(
                "{URL} holds a user name or a password; the signature is what tells the receiver \
                 who sends"
            ));
        }
        let http_inside = url.scheme() == "http" && stays_inside(&host);
        if url.scheme() != "https" && !http_inside {
            return refused(&format!(
                "{URL} must be https. http is taken only for a Kubernetes Service (a host that \
                 ends in .svc or .svc.cluster.local) and for this machine"
            ));
        }
        let keys = set(SECRET).unwrap_or_default();
        let keys: Vec<&str> = keys.split(',').map(str::trim).collect();
        let parsed: Option<Vec<SigningKey>> = keys.iter().map(|k| SigningKey::parse(k)).collect();
        let Some(keys) = parsed.filter(|keys| keys.len() <= 2) else {
            return refused(&format!(
                "{SECRET} must hold the key that signs the events: `whsec_` and 24 to 64 random \
                 bytes in base64, such as the output of `echo \"whsec_$(openssl rand -base64 32)\"`. \
                 While you change it: the new key, a comma, the old key"
            ));
        };
        let name = set(NAME).unwrap_or_else(|| "webhook".to_string());
        let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if name.len() > 64 || !name.chars().all(plain) {
            return refused(&format!(
                "{NAME} must be at most 64 letters, digits, `-` and `_`"
            ));
        }
        let from_beginning = match set(START_FROM).as_deref() {
            None | Some("now") => false,
            Some("beginning") => true,
            Some(_) => return refused(&format!("{START_FROM} must be `now` or `beginning`")),
        };
        Ok(Some(Self {
            name,
            from_beginning,
            host,
            url: Redacted::new(url.as_str()),
            keys,
        }))
    }

    /// The startup report's line.
    pub fn report(webhook: Option<&Self>) -> String {
        match webhook {
            None => format!("event webhook: off ({URL})"),
            Some(w) => format!(
                "event webhook: {} (name {}, signed with {} key(s); a new name starts from {})",
                w.host,
                w.name,
                w.keys.len(),
                if w.from_beginning { "beginning" } else { "now" },
            ),
        }
    }
}

/// Is `host` this machine, or a Service in the cluster by its cluster name?
/// Such a name is never one that the internet's DNS can answer for.
fn stays_inside(host: &str) -> bool {
    let address = host.trim_start_matches('[').trim_end_matches(']');
    let loopback = address
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    let host = host.trim_end_matches('.');
    loopback
        || host == "localhost"
        || host.ends_with(".svc")
        || host.ends_with(".svc.cluster.local")
}
