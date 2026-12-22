//! The **host template** of an exchange (ADR-0090, git-bug b4f62b0): the
//! manifest's `exchange.host`, such as `sessions.{region}.example.com`.
//!
//! The destination is part of a PluginConnection's authority, so an org
//! admin approves the template with the manifest and binds it to the
//! connection. One DNS label of it varies. Its value is a setting of the
//! identity the exchange is for, so one installation serves every region of
//! a cloud, and the Plugin still chooses no part of the destination.
//!
//! [`StepCredentialRegistration::exchange_base_url`] is the only place a
//! template is filled in: the broker and the exchanger, which tells the
//! Plugin the host to sign, both ask it.

use serde_json::{Map, Value};

use super::{
    compile_pattern, exchange_pattern_refusal, ExchangeDeclaration, StepCredentialRegistration,
};
use crate::{is_dns1123_label, PluginError};

/// The longest host name DNS has, in characters.
const MAX_HOST_CHARS: usize = 253;
/// The longest DNS label.
const MAX_LABEL_CHARS: usize = 63;

/// Why an exchange has no destination for one identity. A message names a
/// setting, never its value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExchangeDestinationRefusal {
    /// The connection is bound to a host template that is not the one the
    /// manifest declares now: an upgrade changed or dropped it.
    #[error(
        "the connection is bound to a host template the plugin's manifest does not declare; an \
         org admin must bind it again"
    )]
    TemplateChanged,
    #[error("the exchange's host cannot be filled in: {0}")]
    Setting(String),
}

/// An `exchange.host`, split at its one placeholder.
struct HostTemplate<'a> {
    before: &'a str,
    /// The setting the placeholder names.
    setting: &'a str,
    after: &'a str,
}

impl<'a> HostTemplate<'a> {
    /// `host` read as a template, or what is wrong with it: lowercase DNS
    /// labels, exactly one of them a whole-label `{setting}` with at least
    /// two literal labels after it, short enough for any label in its
    /// place. The last label starts with a letter, so the result never
    /// reads as an IP address.
    fn parse(host: &'a str) -> Result<Self, String> {
        let labels: Vec<&str> = host.split('.').collect();
        let placeholder = |l: &&str| l.starts_with('{') && l.ends_with('}') && l.len() > 2;
        if let Some(bad) = labels
            .iter()
            .find(|l| !placeholder(l) && !is_dns1123_label(l))
        {
            return Err(format!(
                "`{}` is neither a DNS label (1-{MAX_LABEL_CHARS} of `a-z`, `0-9` and `-`) nor a \
                 `{{setting}}` that is a whole label; a host has no scheme, port or path",
                bad.escape_debug()
            ));
        }
        let mut at = labels.iter().enumerate().filter(|(_, l)| placeholder(l));
        let (Some((index, found)), None) = (at.next(), at.next()) else {
            return Err("it needs exactly one `{setting}`".into());
        };
        if labels.len() - index - 1 < 2 {
            return Err("at least two literal labels follow the `{setting}`".into());
        }
        if !labels
            .last()
            .is_some_and(|l| l.starts_with(|c: char| c.is_ascii_lowercase()))
        {
            return Err("its last label starts with a letter".into());
        }
        if host.len() - found.len() + MAX_LABEL_CHARS > MAX_HOST_CHARS {
            return Err(format!(
                "with a {MAX_LABEL_CHARS}-character label in place of `{found}` it is longer than \
                 {MAX_HOST_CHARS} characters"
            ));
        }
        let start: usize = labels[..index].iter().map(|l| l.len() + 1).sum();
        Ok(Self {
            before: &host[..start],
            setting: &found[1..found.len() - 1],
            after: &host[start + found.len()..],
        })
    }
}

/// Why `value` cannot stand in a host template's placeholder, or `None`: it
/// is one DNS label, so it holds no dot, port, path or userinfo and cannot
/// leave the approved suffix.
pub(super) fn host_label_refusal(value: &str) -> Option<String> {
    (!is_dns1123_label(value)).then(|| {
        format!(
            "must be one DNS label, since it is part of the host the plugin's exchange requests \
             go to: 1-{MAX_LABEL_CHARS} of `a-z`, `0-9` and `-`, starting and ending with a \
             letter or digit"
        )
    })
}

/// Whether `base_url` is a host template rather than a fixed destination.
/// Neither brace appears in a host name, so a fixed one holds none.
fn is_template(base_url: &str) -> bool {
    base_url.contains(['{', '}'])
}

impl ExchangeDeclaration {
    /// The base URL an org admin binds to accept the manifest's host
    /// template: `https://sessions.{region}.example.com`. `None` when the
    /// manifest declares no `host`; the admin then binds a fixed
    /// destination.
    pub fn base_url_template(&self) -> Option<String> {
        self.host.as_ref().map(|host| format!("https://{host}"))
    }

    /// Whether a connection bound to `base_url` has a destination under
    /// this declaration: a fixed one, or the template declared now.
    pub fn admits_base_url(&self, base_url: &str) -> bool {
        !is_template(base_url) || self.base_url_template().as_deref() == Some(base_url)
    }

    /// The setting the host template's placeholder names.
    pub(super) fn host_setting(&self) -> Option<&str> {
        let template = HostTemplate::parse(self.host.as_deref()?).ok()?;
        Some(template.setting)
    }
}

impl StepCredentialRegistration {
    /// Where the exchange requests for an identity with `settings` go, when
    /// the exchange's connection is bound to `bound`: `bound` itself when it
    /// is a fixed destination, else the manifest's host template with its
    /// placeholder filled in. `settings` are the identity's, frozen when the
    /// exchange started; nothing the Plugin sends is read.
    ///
    /// The setting is checked here again, against the manifest as it is
    /// now: one DNS label that its pattern matches whole.
    pub fn exchange_base_url(
        &self,
        bound: &str,
        settings: &Map<String, Value>,
    ) -> Result<String, ExchangeDestinationRefusal> {
        if !is_template(bound) {
            return Ok(bound.to_string());
        }
        let host = self
            .exchange
            .host
            .as_deref()
            .filter(|_| self.exchange.admits_base_url(bound))
            .ok_or(ExchangeDestinationRefusal::TemplateChanged)?;
        let refused = ExchangeDestinationRefusal::Setting;
        let template = HostTemplate::parse(host).map_err(refused)?;
        let name = template.setting;
        let rule = self
            .settings
            .get(name)
            .ok_or_else(|| refused(format!("setting `{name}` is not declared")))?;
        let value = settings
            .get(name)
            .ok_or_else(|| refused(format!("setting `{name}` is not set")))?;
        let value = rule.check(name, value).map_err(refused)?;
        if let Some(why) = host_label_refusal(value) {
            return Err(refused(format!("setting `{name}` {why}")));
        }
        Ok(format!(
            "https://{}{value}{}",
            template.before, template.after
        ))
    }

    /// Check the manifest's `exchange.host`: a template ([`HostTemplate`])
    /// whose placeholder names a declared setting that is not optional, with
    /// a pattern that does not admit any value.
    pub(super) fn validate_host(&self) -> Result<(), PluginError> {
        let Some(host) = self.exchange.host.as_deref() else {
            return Ok(());
        };
        let invalid = |why: String| {
            Err(PluginError::InvalidManifest(format!(
                "step_credential: the exchange's host `{}`: {why}",
                host.escape_debug()
            )))
        };
        let name = match HostTemplate::parse(host) {
            Ok(template) => template.setting,
            Err(why) => return invalid(why),
        };
        let Some(rule) = self.settings.get(name) else {
            return invalid(format!(
                "names setting `{}`, which is not declared",
                name.escape_debug()
            ));
        };
        if rule.optional {
            return invalid(format!(
                "names setting `{name}`, which is optional; an identity without it would have no \
                 destination"
            ));
        }
        // On its own the pattern must compile too: `a)|(?:b` closes the
        // group core anchors it with, and would match a part of the value.
        if let Err(e) = regex::Regex::new(&rule.pattern) {
            return invalid(format!("setting `{name}`: pattern: {e}"));
        }
        if let Some(why) = exchange_pattern_refusal(&rule.pattern) {
            return invalid(format!("setting `{name}`: {why}"));
        }
        Ok(())
    }
}

impl super::SettingRule {
    /// `value` as the string setting `name` holds, when the rule admits it:
    /// one line of at most
    /// [`MAX_STEP_CREDENTIAL_SETTING_VALUE_CHARS`](super::MAX_STEP_CREDENTIAL_SETTING_VALUE_CHARS)
    /// characters that the pattern matches whole. The message names the
    /// setting, never its value.
    pub(super) fn check<'v>(&self, name: &str, value: &'v Value) -> Result<&'v str, String> {
        let Some(value) = value.as_str() else {
            return Err(format!("setting `{name}` must be a string"));
        };
        let most = super::MAX_STEP_CREDENTIAL_SETTING_VALUE_CHARS;
        if value.chars().count() > most || value.chars().any(char::is_control) {
            return Err(format!(
                "setting `{name}` must be one line of at most {most} characters"
            ));
        }
        let pattern =
            compile_pattern(&self.pattern).map_err(|e| format!("setting `{name}`: {e}"))?;
        if !pattern.is_match(value) {
            return Err(format!(
                "setting `{name}` does not match the plugin's pattern `{}`",
                self.pattern
            ));
        }
        Ok(value)
    }
}
