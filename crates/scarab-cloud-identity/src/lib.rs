//! # scarab-cloud-identity — cloud identities (ADR-0090)
//!
//! A [`CloudIdentity`] is an org-defined, named right to
//! act as one role in an outside cloud, defined at a secret scope
//! ([`SecretScope`]) and resolved most specific first, as a secret is. This
//! crate holds the record, the rules its parts follow and the
//! [`CloudIdentityStore`] port; Postgres implements the port.
//!
//! Every part is checked when it is made ([`CloudIdentityId::parse`],
//! [`CloudIdentityName::parse`], [`CloudIdentityService::new`]), so a
//! [`CloudIdentity`] that exists follows the rules.
//!
//! [`signing`] signs an identity's credential for one Step: an RS256 token
//! or an X.509 client certificate. A certificate is signed during a
//! [`StepCredentialExchange`], whose [`StepCredentialExchangeStore`] port
//! Postgres implements too. It names crypto crates but, like the
//! rest, does no I/O and reads no clock.

mod exchange;
pub mod signing;

pub use exchange::{
    exchange_token_sha256, CarriedStrings, CloudRefusal, ExchangeAnswers, StepCredentialExchange,
    StepCredentialExchangeStore, ANSWERED_WITH_SUCCESS, MAX_CLOUD_ERROR_TYPE_CHARS,
    MAX_EXCHANGE_CALLS, MAX_EXCHANGE_RESPONSE_STRINGS, STEP_CREDENTIAL_EXCHANGE_TTL_MS,
};

use async_trait::async_trait;
use scarab_secrets::SecretScope;
use serde_json::{Map, Value};

/// What an identity id starts with.
pub const CLOUD_IDENTITY_ID_PREFIX: &str = "ci";

/// How many random characters follow [`CLOUD_IDENTITY_ID_PREFIX`]: 24
/// characters of lowercase base32, 120 random bits.
pub const CLOUD_IDENTITY_ID_RANDOM_CHARS: usize = 24;

/// The longest identity name, in characters: the Pipeline's rule.
pub const MAX_CLOUD_IDENTITY_NAME_CHARS: usize = scarab_pipeline::MAX_CLOUD_IDENTITY_NAME_CHARS;

/// The longest token audience, in characters.
pub const MAX_CLOUD_IDENTITY_AUDIENCE_CHARS: usize = 512;

/// The most bytes a certificate identity's plugin settings take as JSON.
pub const MAX_CLOUD_IDENTITY_SETTINGS_BYTES: usize = 16 * 1024;

/// Why a part of a cloud identity was refused, or why the store failed.
#[derive(Debug, thiserror::Error)]
pub enum CloudIdentityError {
    /// A part breaks its rule; the message says which and why.
    #[error("{0}")]
    Invalid(String),
    #[error("cloud identity store error: {0}")]
    Backend(String),
}

/// An identity's opaque id: [`CLOUD_IDENTITY_ID_PREFIX`] and
/// [`CLOUD_IDENTITY_ID_RANDOM_CHARS`] random characters of lowercase base32
/// (`ci` + `[a-z2-7]{24}`, 26 ASCII characters).
///
/// The id is the subject of every credential Scarab signs for the identity
/// (a token's `sub`, a certificate's CN), and a cloud's trust rule pins it.
/// It names no repository or ref and cannot be guessed. A new identity gets
/// a new id, so moving one to another scope changes the subject on purpose.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CloudIdentityId(String);

impl CloudIdentityId {
    /// The id for 24 random bytes: each byte's low 5 bits pick one
    /// character of the step key's alphabet. The caller draws the bytes
    /// from a CSPRNG (this crate does no I/O); 256 is a multiple of 32, so a
    /// uniform byte gives a uniform character.
    pub fn from_random_bytes(bytes: [u8; CLOUD_IDENTITY_ID_RANDOM_CHARS]) -> Self {
        let random: String = bytes
            .iter()
            .map(|b| scarab_engine::STEP_KEY_ALPHABET[usize::from(b & 31)] as char)
            .collect();
        Self(format!("{CLOUD_IDENTITY_ID_PREFIX}{random}"))
    }

    /// `s` as an id, when it has an id's shape.
    pub fn parse(s: &str) -> Result<Self, CloudIdentityError> {
        let shaped = s
            .strip_prefix(CLOUD_IDENTITY_ID_PREFIX)
            .is_some_and(|random| {
                random.len() == CLOUD_IDENTITY_ID_RANDOM_CHARS
                    && random
                        .bytes()
                        .all(|b| scarab_engine::STEP_KEY_ALPHABET.contains(&b))
            });
        if shaped {
            Ok(Self(s.to_string()))
        } else {
            Err(CloudIdentityError::Invalid(format!(
                "`{}` is not a cloud identity id: `{CLOUD_IDENTITY_ID_PREFIX}` and \
                 {CLOUD_IDENTITY_ID_RANDOM_CHARS} characters of `a-z` and `2-7`",
                s.escape_debug()
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CloudIdentityId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The name a Step asks for an identity by (`identities: [deploy-aws]`):
/// `[a-z0-9][a-z0-9-]{0,62}`, the rule the Pipeline check applies
/// ([`scarab_pipeline::is_cloud_identity_name`]). Unique within its scope.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CloudIdentityName(String);

impl CloudIdentityName {
    pub fn parse(s: &str) -> Result<Self, CloudIdentityError> {
        if scarab_pipeline::is_cloud_identity_name(s) {
            Ok(Self(s.to_string()))
        } else {
            Err(CloudIdentityError::Invalid(format!(
                "cloud identity name `{}` must be 1-{MAX_CLOUD_IDENTITY_NAME_CHARS} characters \
                 of `a-z`, `0-9` and `-`, starting with a letter or digit",
                s.escape_debug()
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for CloudIdentityName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// How a Step receives the credential of an identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CloudIdentityForm {
    /// A token core signs and writes into the Step's Pod.
    Token,
    /// A certificate core signs and hands to a plugin, which exchanges it
    /// with the cloud.
    Certificate,
}

impl CloudIdentityForm {
    /// `token` or `certificate`, as the API and the store spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            CloudIdentityForm::Token => "token",
            CloudIdentityForm::Certificate => "certificate",
        }
    }

    pub fn parse(s: &str) -> Result<Self, CloudIdentityError> {
        match s {
            "token" => Ok(CloudIdentityForm::Token),
            "certificate" => Ok(CloudIdentityForm::Certificate),
            other => Err(CloudIdentityError::Invalid(format!(
                "cloud identity form `{}` is neither `token` nor `certificate`",
                other.escape_debug()
            ))),
        }
    }
}

/// What serves an identity: for a token, the audience it carries; for a
/// certificate, the PluginInstallation that exchanges it and that plugin's
/// settings. The parts an identity's PUT may change.
#[derive(Debug, Clone, PartialEq)]
pub struct CloudIdentityService(Service);

#[derive(Debug, Clone, PartialEq)]
enum Service {
    Token {
        audience: String,
    },
    Certificate {
        plugin: String,
        settings: Map<String, Value>,
    },
}

impl CloudIdentityService {
    /// The service of a `form` identity from its parts as given. A token
    /// needs an audience and takes no plugin and no settings (an empty
    /// object counts as none); a certificate needs a plugin (the name of
    /// the org's PluginInstallation that serves it) and takes no audience.
    /// Settings are a JSON object, opaque to core; an absent one is empty.
    pub fn new(
        form: CloudIdentityForm,
        audience: Option<String>,
        plugin: Option<String>,
        settings: Option<Value>,
    ) -> Result<Self, CloudIdentityError> {
        let invalid = |m: String| Err(CloudIdentityError::Invalid(m));
        let settings = match settings {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map,
            Some(_) => return invalid("settings must be a JSON object".into()),
        };
        match form {
            CloudIdentityForm::Token => {
                if plugin.is_some() {
                    return invalid(
                        "a token identity is served by core and takes no plugin; \
                         use form `certificate` for a plugin"
                            .into(),
                    );
                }
                if !settings.is_empty() {
                    return invalid("a token identity takes no plugin settings".into());
                }
                let Some(audience) = audience else {
                    return invalid("a token identity needs an audience".into());
                };
                let printable = audience.bytes().all(|b| b.is_ascii_graphic());
                if audience.is_empty()
                    || !printable
                    || audience.len() > MAX_CLOUD_IDENTITY_AUDIENCE_CHARS
                {
                    return invalid(format!(
                        "audience must be 1-{MAX_CLOUD_IDENTITY_AUDIENCE_CHARS} printable ASCII \
                         characters, without spaces"
                    ));
                }
                Ok(Self(Service::Token { audience }))
            }
            CloudIdentityForm::Certificate => {
                if audience.is_some() {
                    return invalid(
                        "a certificate identity takes no audience; its plugin's settings \
                         say what the cloud needs"
                            .into(),
                    );
                }
                let Some(plugin) = plugin else {
                    return invalid(
                        "a certificate identity needs a plugin: the name of the org's \
                         plugin installation that serves it"
                            .into(),
                    );
                };
                if let Err(e) = scarab_plugin::validate_installation_name(&plugin) {
                    return invalid(format!("plugin: {e}"));
                }
                let bytes = Value::Object(settings.clone()).to_string().len();
                if bytes > MAX_CLOUD_IDENTITY_SETTINGS_BYTES {
                    return invalid(format!(
                        "settings take {bytes} bytes as JSON; at most \
                         {MAX_CLOUD_IDENTITY_SETTINGS_BYTES}"
                    ));
                }
                Ok(Self(Service::Certificate { plugin, settings }))
            }
        }
    }

    pub fn form(&self) -> CloudIdentityForm {
        match &self.0 {
            Service::Token { .. } => CloudIdentityForm::Token,
            Service::Certificate { .. } => CloudIdentityForm::Certificate,
        }
    }

    /// A token identity's audience.
    pub fn audience(&self) -> Option<&str> {
        match &self.0 {
            Service::Token { audience } => Some(audience),
            Service::Certificate { .. } => None,
        }
    }

    /// The PluginInstallation that serves a certificate identity.
    pub fn plugin(&self) -> Option<&str> {
        match &self.0 {
            Service::Certificate { plugin, .. } => Some(plugin),
            Service::Token { .. } => None,
        }
    }

    /// A certificate identity's plugin settings; empty for a token one.
    pub fn settings(&self) -> Value {
        match &self.0 {
            Service::Certificate { settings, .. } => Value::Object(settings.clone()),
            Service::Token { .. } => Value::Object(Map::new()),
        }
    }
}

/// The one library whose Steps may have an identity (git-bug 488444c).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryLimit {
    /// The library's source without its commit,
    /// `<host>/<owner>/<repo>//<path>`.
    pub source: String,
    /// The forge's id of its repository: another repository can take the name.
    pub repository_id: u64,
}

/// A cloud identity (ADR-0090). Its scope, name and form never change once
/// it is made: an identity elsewhere is a new identity with a new id, and
/// the cloud's trust rule has to be changed to trust it.
#[derive(Debug, Clone, PartialEq)]
pub struct CloudIdentity {
    pub id: CloudIdentityId,
    /// Where it is defined. Its Project, if any, is spelled as the Project
    /// was when the identity was made, and matched ignoring ASCII case.
    pub scope: SecretScope,
    pub name: CloudIdentityName,
    pub service: CloudIdentityService,
    /// `Some`: only Steps written by this library may have it. A rule of the
    /// identity: resolution picks the identity first, and one whose limit
    /// refuses a Step gives way to no other of its name.
    pub only_library: Option<LibraryLimit>,
    /// Unix ms.
    pub created_at: i64,
    /// Unix ms; `created_at` until the first change.
    pub updated_at: i64,
    /// The Principal subject that made it.
    pub created_by: String,
}

impl CloudIdentity {
    pub fn form(&self) -> CloudIdentityForm {
        self.service.form()
    }

    /// The Project whose Administer may change or delete this identity: its
    /// own, at Project scope. `None`, the Org's, at every other scope: a
    /// scope that names an Environment is the org admin's, as the
    /// Environment is.
    pub fn written_in_project(&self) -> Option<&str> {
        match self.scope.environment() {
            Some(_) => None,
            None => self.scope.project(),
        }
    }
}

/// Where cloud identities are kept.
///
/// A Project in a scope is matched ignoring ASCII case
/// ([`SecretScope::project_folded`]), as a secret's is: `web-api` and
/// `Web-API` are one scope, which holds one identity of each name.
#[async_trait]
pub trait CloudIdentityStore: Send + Sync {
    /// Insert `identity`. `Ok(false)` when its scope holds an identity of
    /// its name already: nothing changes.
    async fn insert_cloud_identity(
        &self,
        identity: &CloudIdentity,
    ) -> Result<bool, CloudIdentityError>;

    /// The identity of `org` with id `id`.
    async fn cloud_identity(
        &self,
        org: &str,
        id: &CloudIdentityId,
    ) -> Result<Option<CloudIdentity>, CloudIdentityError>;

    /// The identity named `name` at exactly `scope` (no fallback).
    async fn cloud_identity_at(
        &self,
        scope: &SecretScope,
        name: &CloudIdentityName,
    ) -> Result<Option<CloudIdentity>, CloudIdentityError>;

    /// Every identity of `org`, by scope key and then name.
    async fn cloud_identities_of(
        &self,
        org: &str,
    ) -> Result<Vec<CloudIdentity>, CloudIdentityError>;

    /// The identities at exactly `scope`, by name.
    async fn cloud_identities_at(
        &self,
        scope: &SecretScope,
    ) -> Result<Vec<CloudIdentity>, CloudIdentityError>;

    /// Store the service, the library limit and `updated_at` of `changed`
    /// over the identity with its org, id and form. `false`, and nothing
    /// changed, when there is none now, or its limit is no longer `was`: a
    /// limit set since is never written over by a change that did not see it.
    async fn update_cloud_identity(
        &self,
        changed: &CloudIdentity,
        was: Option<&LibraryLimit>,
    ) -> Result<bool, CloudIdentityError>;

    /// Delete identity `id` of `org`. `Ok(false)` when there is none.
    async fn delete_cloud_identity(
        &self,
        org: &str,
        id: &CloudIdentityId,
    ) -> Result<bool, CloudIdentityError>;

    /// The identity a Step of `project` asks for by `name`, in
    /// `environment` when its Run has one: the first defined along
    /// [`SecretScope::resolution_chain`], most specific first
    /// (Environment+Project, Environment, Project, Org).
    async fn resolve_cloud_identity(
        &self,
        org: &str,
        project: &str,
        environment: Option<&str>,
        name: &CloudIdentityName,
    ) -> Result<Option<CloudIdentity>, CloudIdentityError> {
        let scope = match environment {
            Some(environment) => SecretScope::EnvironmentProject {
                org: org.to_string(),
                project: project.to_string(),
                environment: environment.to_string(),
            },
            None => SecretScope::Repo {
                org: org.to_string(),
                repo: project.to_string(),
            },
        };
        for scope in scope.resolution_chain() {
            if let Some(identity) = self.cloud_identity_at(&scope, name).await? {
                return Ok(Some(identity));
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_id_is_the_prefix_and_24_base32_characters() {
        let id = CloudIdentityId::from_random_bytes([255; 24]);
        assert_eq!(id.as_str(), format!("ci{}", "7".repeat(24)));
        assert_eq!(CloudIdentityId::parse(id.as_str()).unwrap(), id);
        for bad in [
            "",
            "ci",
            &format!("ci{}", "a".repeat(23)),
            &format!("ci{}", "a".repeat(25)),
            &format!("cx{}", "a".repeat(24)),
            // 0, 1, 8 and 9 are not base32.
            &format!("ci{}1", "a".repeat(23)),
            &format!("ci{}A", "a".repeat(23)),
        ] {
            assert!(CloudIdentityId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_name_is_lowercase_letters_digits_and_dashes() {
        for good in ["a", "0", "deploy-aws", "a-", &"a".repeat(63)] {
            assert!(CloudIdentityName::parse(good).is_ok(), "{good}");
        }
        for bad in ["", "-a", "Deploy", "a_b", "a.b", &"a".repeat(64)] {
            assert!(CloudIdentityName::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn each_form_takes_only_its_own_parts() {
        let token = |a: Option<&str>, p: Option<&str>, s: Option<Value>| {
            CloudIdentityService::new(
                CloudIdentityForm::Token,
                a.map(str::to_string),
                p.map(str::to_string),
                s,
            )
        };
        let cert = |a: Option<&str>, p: Option<&str>, s: Option<Value>| {
            CloudIdentityService::new(
                CloudIdentityForm::Certificate,
                a.map(str::to_string),
                p.map(str::to_string),
                s,
            )
        };
        assert!(token(Some("sts.example"), None, None).is_ok());
        assert!(token(Some("sts.example"), None, Some(json!({}))).is_ok());
        assert!(token(None, None, None).is_err());
        assert!(token(Some(""), None, None).is_err());
        assert!(token(Some("a b"), None, None).is_err());
        assert!(token(Some("sts.example"), Some("aws"), None).is_err());
        assert!(token(Some("sts.example"), None, Some(json!({"role": "x"}))).is_err());

        let s = cert(None, Some("aws"), Some(json!({"role": "arn"}))).unwrap();
        assert_eq!(s.plugin(), Some("aws"));
        assert_eq!(s.settings(), json!({"role": "arn"}));
        assert!(cert(None, Some("aws"), None).is_ok());
        assert!(cert(None, None, None).is_err());
        assert!(cert(Some("x"), Some("aws"), None).is_err());
        assert!(cert(None, Some("Not A Label"), None).is_err());
        assert!(cert(None, Some("aws"), Some(json!(["x"]))).is_err());
        let big = json!({"k": "x".repeat(MAX_CLOUD_IDENTITY_SETTINGS_BYTES)});
        assert!(cert(None, Some("aws"), Some(big)).is_err());
    }
}
