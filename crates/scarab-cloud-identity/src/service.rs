//! What serves a cloud identity, and its targets (ADR 0105): the named
//! destinations of one identity, each a full set of what a plain identity has
//! once. All of them share the identity's id, scope and approval; the Step
//! names the one it gets credentials for, and there is no default.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::{CloudIdentityError, CloudIdentityForm, MAX_CLOUD_IDENTITY_NAME_CHARS};

/// The longest token audience, in characters.
pub const MAX_CLOUD_IDENTITY_AUDIENCE_CHARS: usize = 512;

/// The most bytes a certificate identity's plugin settings take as JSON, and
/// the most all the targets of an identity take together.
pub const MAX_CLOUD_IDENTITY_SETTINGS_BYTES: usize = 16 * 1024;

/// The most targets one identity has.
pub const MAX_CLOUD_IDENTITY_TARGETS: usize = 32;

/// The name of one target of an identity: the rule of an identity's name
/// ([`scarab_pipeline::is_cloud_identity_target_name`]). Credentials carry it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CloudIdentityTargetName(String);

impl CloudIdentityTargetName {
    pub fn parse(s: &str) -> Result<Self, CloudIdentityError> {
        if scarab_pipeline::is_cloud_identity_target_name(s) {
            Ok(Self(s.to_string()))
        } else {
            Err(CloudIdentityError::Invalid(format!(
                "target name `{}` must be 1-{MAX_CLOUD_IDENTITY_NAME_CHARS} characters of `a-z`, \
                 `0-9` and `-`, starting with a letter or digit",
                s.escape_debug()
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CloudIdentityTargetName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why an identity gives a Step no destination for the target it names, or
/// for naming none. Said as the end of a sentence whose subject is the
/// identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetRefusal {
    /// It has targets, and the Step names none.
    NeedsTarget { valid: Vec<String> },
    /// It has none, and the Step names one.
    NoTargets,
    /// It has no target of that name.
    Unknown { target: String, valid: Vec<String> },
}

impl std::fmt::Display for TargetRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |valid: &[String]| {
            let quoted: Vec<String> = valid.iter().map(|t| format!("`{t}`")).collect();
            quoted.join(", ")
        };
        match self {
            Self::NeedsTarget { valid } => {
                write!(f, "needs a target; it has {}", list(valid))
            }
            Self::NoTargets => f.write_str("has no targets"),
            Self::Unknown { target, valid } => write!(
                f,
                "has no target `{}`; it has {}",
                target.escape_debug(),
                list(valid)
            ),
        }
    }
}

/// What serves an identity: for a token, the audience it carries; for a
/// certificate, the PluginInstallation that exchanges it and that plugin's
/// settings. An identity with targets has the audience or the settings once
/// for each of them. The parts an identity's PUT may change.
///
/// A credential is made from a service with one destination
/// ([`for_target`](Self::for_target)). One whose target is not chosen has no
/// audience and empty settings, so a path that does not choose issues nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct CloudIdentityService(Service);

#[derive(Debug, Clone, PartialEq)]
enum Service {
    Token(Destinations<String>),
    Certificate {
        plugin: String,
        settings: Destinations<Map<String, Value>>,
    },
}

/// Where the credentials of an identity are for: `T` is a token's audience or
/// a certificate's plugin settings.
#[derive(Debug, Clone, PartialEq)]
enum Destinations<T> {
    /// An identity with no targets.
    Plain(T),
    /// The target a Step named.
    Chosen(CloudIdentityTargetName, T),
    /// Every target of an identity that has them. Never empty.
    Targets(BTreeMap<CloudIdentityTargetName, T>),
}

impl<T: Clone> Destinations<T> {
    fn one(&self) -> Option<&T> {
        match self {
            Self::Plain(one) | Self::Chosen(_, one) => Some(one),
            Self::Targets(_) => None,
        }
    }

    fn target(&self) -> Option<&CloudIdentityTargetName> {
        match self {
            Self::Chosen(target, _) => Some(target),
            Self::Plain(_) | Self::Targets(_) => None,
        }
    }

    fn all(&self) -> Option<&BTreeMap<CloudIdentityTargetName, T>> {
        match self {
            Self::Targets(all) => Some(all),
            Self::Plain(_) | Self::Chosen(..) => None,
        }
    }

    fn choose(&self, target: Option<&str>) -> Result<Self, TargetRefusal> {
        match (self, target) {
            (Self::Plain(_), None) => Ok(self.clone()),
            (Self::Plain(_), Some(_)) => Err(TargetRefusal::NoTargets),
            (Self::Chosen(chosen, _), Some(asked)) if chosen.as_str() == asked => Ok(self.clone()),
            (Self::Chosen(chosen, _), asked) => Err(TargetRefusal::of(asked, [chosen])),
            (Self::Targets(all), asked) => asked
                .and_then(|asked| all.iter().find(|(name, _)| name.as_str() == asked))
                .map(|(name, one)| Self::Chosen(name.clone(), one.clone()))
                .ok_or_else(|| TargetRefusal::of(asked, all.keys())),
        }
    }
}

impl TargetRefusal {
    fn of<'a>(
        asked: Option<&str>,
        valid: impl IntoIterator<Item = &'a CloudIdentityTargetName>,
    ) -> Self {
        let valid = valid.into_iter().map(|t| t.to_string()).collect();
        match asked {
            None => Self::NeedsTarget { valid },
            Some(target) => Self::Unknown {
                target: target.to_string(),
                valid,
            },
        }
    }
}

fn invalid<T>(message: impl Into<String>) -> Result<T, CloudIdentityError> {
    Err(CloudIdentityError::Invalid(message.into()))
}

fn check_audience(audience: &str) -> Result<(), CloudIdentityError> {
    let printable = audience.bytes().all(|b| b.is_ascii_graphic());
    if audience.is_empty() || !printable || audience.len() > MAX_CLOUD_IDENTITY_AUDIENCE_CHARS {
        return invalid(format!(
            "audience must be 1-{MAX_CLOUD_IDENTITY_AUDIENCE_CHARS} printable ASCII characters, \
             without spaces"
        ));
    }
    Ok(())
}

/// The parts of a `form` identity that are not where its credentials are for:
/// a token takes no plugin, and a certificate needs one.
fn check_plugin(
    form: CloudIdentityForm,
    plugin: Option<String>,
) -> Result<Option<String>, CloudIdentityError> {
    match (form, plugin) {
        (CloudIdentityForm::Token, None) => Ok(None),
        (CloudIdentityForm::Token, Some(_)) => invalid(
            "a token identity is served by core and takes no plugin; use form `certificate` for \
             a plugin",
        ),
        (CloudIdentityForm::Certificate, None) => invalid(
            "a certificate identity needs a plugin: the name of the org's plugin installation \
             that serves it",
        ),
        (CloudIdentityForm::Certificate, Some(plugin)) => {
            if let Err(e) = scarab_plugin::validate_installation_name(&plugin) {
                return invalid(format!("plugin: {e}"));
            }
            Ok(Some(plugin))
        }
    }
}

/// `targets`, an object of name to `T`, each value read by `read`. Two targets
/// may not be alike in `what`: credentials for them would differ in the
/// target's name only, so a rule that refuses one would not keep a Step out of
/// it.
fn read_targets<T: PartialEq>(
    targets: Value,
    what: &str,
    read: impl Fn(Value) -> Result<T, CloudIdentityError>,
) -> Result<Destinations<T>, CloudIdentityError> {
    let bytes = targets.to_string().len();
    let Value::Object(targets) = targets else {
        return invalid("targets must be a JSON object, from a target's name to what it has");
    };
    if targets.is_empty() || targets.len() > MAX_CLOUD_IDENTITY_TARGETS {
        return invalid(format!(
            "targets must hold 1-{MAX_CLOUD_IDENTITY_TARGETS} targets; an identity with none \
             leaves `targets` out"
        ));
    }
    if bytes > MAX_CLOUD_IDENTITY_SETTINGS_BYTES {
        return invalid(format!(
            "targets take {bytes} bytes as JSON; at most {MAX_CLOUD_IDENTITY_SETTINGS_BYTES} \
             together"
        ));
    }
    let mut all: BTreeMap<CloudIdentityTargetName, T> = BTreeMap::new();
    for (name, value) in targets {
        let name = CloudIdentityTargetName::parse(&name)?;
        let value = read(value).map_err(|e| match e {
            CloudIdentityError::Invalid(why) => {
                CloudIdentityError::Invalid(format!("target `{name}`: {why}"))
            }
            other => other,
        })?;
        if let Some((twin, _)) = all.iter().find(|(_, other)| **other == value) {
            return invalid(format!(
                "targets `{twin}` and `{name}` have the same {what}; keep one of them"
            ));
        }
        all.insert(name, value);
    }
    Ok(Destinations::Targets(all))
}

/// A token target: `{"audience": "..."}` and nothing else.
fn read_token_target(value: Value) -> Result<String, CloudIdentityError> {
    match value {
        Value::Object(mut parts) => match (parts.remove("audience"), parts.is_empty()) {
            (Some(Value::String(audience)), true) => {
                check_audience(&audience)?;
                Ok(audience)
            }
            _ => invalid("a token identity's target is `{\"audience\": \"...\"}`"),
        },
        _ => invalid("a token identity's target is `{\"audience\": \"...\"}`"),
    }
}

impl CloudIdentityService {
    /// The service of a `form` identity with no targets, from its parts as
    /// given. A token needs an audience and takes no plugin and no settings
    /// (an empty object counts as none); a certificate needs a plugin (the
    /// name of the org's PluginInstallation that serves it) and takes no
    /// audience. Settings are a JSON object, opaque to core; an absent one is
    /// empty.
    pub fn new(
        form: CloudIdentityForm,
        audience: Option<String>,
        plugin: Option<String>,
        settings: Option<Value>,
    ) -> Result<Self, CloudIdentityError> {
        let settings = match settings {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map,
            Some(_) => return invalid("settings must be a JSON object"),
        };
        match (form, check_plugin(form, plugin)?) {
            (CloudIdentityForm::Certificate, Some(plugin)) => {
                if audience.is_some() {
                    return invalid(
                        "a certificate identity takes no audience; its plugin's settings say \
                         what the cloud needs",
                    );
                }
                let bytes = Value::Object(settings.clone()).to_string().len();
                if bytes > MAX_CLOUD_IDENTITY_SETTINGS_BYTES {
                    return invalid(format!(
                        "settings take {bytes} bytes as JSON; at most \
                         {MAX_CLOUD_IDENTITY_SETTINGS_BYTES}"
                    ));
                }
                Ok(Self(Service::Certificate {
                    plugin,
                    settings: Destinations::Plain(settings),
                }))
            }
            _ => {
                if !settings.is_empty() {
                    return invalid("a token identity takes no plugin settings");
                }
                let Some(audience) = audience else {
                    return invalid("a token identity needs an audience");
                };
                check_audience(&audience)?;
                Ok(Self(Service::Token(Destinations::Plain(audience))))
            }
        }
    }

    /// The service of a `form` identity with targets. `targets` is an object
    /// of a target's name to its plugin settings (a certificate) or to
    /// `{"audience": "..."}` (a token): what [`targets`](Self::targets) gives.
    pub fn with_targets(
        form: CloudIdentityForm,
        plugin: Option<String>,
        targets: Value,
    ) -> Result<Self, CloudIdentityError> {
        Ok(Self(match (form, check_plugin(form, plugin)?) {
            (CloudIdentityForm::Certificate, Some(plugin)) => Service::Certificate {
                plugin,
                settings: read_targets(targets, "settings", |value| match value {
                    Value::Object(settings) => Ok(settings),
                    _ => invalid("settings must be a JSON object"),
                })?,
            },
            _ => Service::Token(read_targets(targets, "audience", read_token_target)?),
        }))
    }

    pub fn form(&self) -> CloudIdentityForm {
        match &self.0 {
            Service::Token(_) => CloudIdentityForm::Token,
            Service::Certificate { .. } => CloudIdentityForm::Certificate,
        }
    }

    /// A token identity's audience. `None` while its target is not chosen.
    pub fn audience(&self) -> Option<&str> {
        match &self.0 {
            Service::Token(audience) => audience.one().map(String::as_str),
            Service::Certificate { .. } => None,
        }
    }

    /// The PluginInstallation that serves a certificate identity.
    pub fn plugin(&self) -> Option<&str> {
        match &self.0 {
            Service::Certificate { plugin, .. } => Some(plugin),
            Service::Token(_) => None,
        }
    }

    /// A certificate identity's plugin settings; empty for a token one, and
    /// while the target is not chosen.
    pub fn settings(&self) -> Value {
        match &self.0 {
            Service::Certificate { settings, .. } => {
                Value::Object(settings.one().cloned().unwrap_or_default())
            }
            Service::Token(_) => Value::Object(Map::new()),
        }
    }

    /// Every target and what it has, as [`with_targets`](Self::with_targets)
    /// reads it. `None` for an identity with no targets, and once one is
    /// chosen.
    pub fn targets(&self) -> Option<Value> {
        let map: Map<String, Value> = match &self.0 {
            Service::Certificate { settings, .. } => settings
                .all()?
                .iter()
                .map(|(name, settings)| (name.to_string(), Value::Object(settings.clone())))
                .collect(),
            Service::Token(audience) => audience
                .all()?
                .iter()
                .map(|(name, audience)| (name.to_string(), json!({ "audience": audience })))
                .collect(),
        };
        Some(Value::Object(map))
    }

    /// The names of the targets to choose from; none for an identity with no
    /// targets, and once one is chosen.
    pub fn target_names(&self) -> Vec<&CloudIdentityTargetName> {
        match &self.0 {
            Service::Certificate { settings, .. } => settings
                .all()
                .into_iter()
                .flat_map(|all| all.keys())
                .collect(),
            Service::Token(audience) => audience
                .all()
                .into_iter()
                .flat_map(|all| all.keys())
                .collect(),
        }
    }

    /// The target this service was chosen for ([`for_target`](Self::for_target)),
    /// which the credential names.
    pub fn target(&self) -> Option<&CloudIdentityTargetName> {
        match &self.0 {
            Service::Certificate { settings, .. } => settings.target(),
            Service::Token(audience) => audience.target(),
        }
    }

    /// The service for the target a Step names, or for a Step that names
    /// none. Never another target, and never a default one.
    pub fn for_target(&self, target: Option<&str>) -> Result<Self, TargetRefusal> {
        Ok(Self(match &self.0 {
            Service::Token(audience) => Service::Token(audience.choose(target)?),
            Service::Certificate { plugin, settings } => Service::Certificate {
                plugin: plugin.clone(),
                settings: settings.choose(target)?,
            },
        }))
    }
}

/// What a change does to an identity's targets, by name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetChanges {
    pub added: Vec<String>,
    /// Of another audience or other settings than before.
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

/// The targets a change from `was` to `now` adds, changes and removes. `None`
/// stands for no identity: before it is created, and after it is deleted.
pub fn target_changes(
    was: Option<&CloudIdentityService>,
    now: Option<&CloudIdentityService>,
) -> TargetChanges {
    let all = |service: Option<&CloudIdentityService>| match service.and_then(|s| s.targets()) {
        Some(Value::Object(targets)) => targets,
        _ => Map::new(),
    };
    let (was, now) = (all(was), all(now));
    let names = |of: &Map<String, Value>, keep: &dyn Fn(&str, &Value) -> bool| -> Vec<String> {
        of.iter()
            .filter(|(name, value)| keep(name, value))
            .map(|(name, _)| name.clone())
            .collect()
    };
    TargetChanges {
        added: names(&now, &|name, _| !was.contains_key(name)),
        changed: names(&now, &|name, value| {
            was.get(name).is_some_and(|before| before != value)
        }),
        removed: names(&was, &|name, _| !now.contains_key(name)),
    }
}
