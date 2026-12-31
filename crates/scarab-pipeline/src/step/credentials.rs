//! The credentials a Step is handed: the registry credential, the forge
//! token, cloud identities and secrets, and where each is mounted.

use super::exact_input_name;
use serde::{Deserialize, Serialize};

/// A Step's `registry_auth`: `true`, `false`, or, in a library only, exactly
/// `${{ inputs.<name> }}` for one of its `boolean` inputs, so a build with
/// `push: false` does not ask for the registry credential. Run creation
/// decides an input's value in the library's scope, as it decides the
/// library's `when:`s ([`decide_registry_auth`](crate::decide_registry_auth)),
/// and the Run stores [`Fixed`](Self::Fixed). An IR stored before the input
/// form existed holds a bool, which reads unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryAuth {
    /// Written `true` or `false`, or decided at Run creation.
    Fixed(bool),
    /// The text written in place of a bool. Valid only when it is exactly
    /// `${{ inputs.<name> }}` in a library and the input is a `boolean`;
    /// the compiler refuses it anywhere else.
    Input(String),
}

impl Default for RegistryAuth {
    fn default() -> Self {
        RegistryAuth::Fixed(false)
    }
}

impl From<bool> for RegistryAuth {
    fn from(b: bool) -> Self {
        RegistryAuth::Fixed(b)
    }
}

impl RegistryAuth {
    /// Whether the Step asks for the registry credential. A Step whose
    /// value is an input not decided yet asks: a check made before Run
    /// creation decides it treats the Step as one that may hold the
    /// credential.
    pub fn asks(&self) -> bool {
        !matches!(self, RegistryAuth::Fixed(false))
    }

    /// `false` as written or as decided: the field is left out of the IR.
    pub(crate) fn is_unset(&self) -> bool {
        !self.asks()
    }

    /// The input the value is taken from, when it is written as exactly
    /// `${{ inputs.<name> }}`.
    pub(crate) fn input_name(&self) -> Option<String> {
        match self {
            RegistryAuth::Fixed(_) => None,
            RegistryAuth::Input(text) => exact_input_name(text),
        }
    }
}

impl Serialize for RegistryAuth {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            RegistryAuth::Fixed(b) => b.serialize(serializer),
            RegistryAuth::Input(t) => t.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RegistryAuth {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = RegistryAuth;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "`true`, `false`, or (in a library) `${{ inputs.<name> }}` for a `boolean` \
                     input",
                )
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<RegistryAuth, E> {
                Ok(RegistryAuth::Fixed(v))
            }
            // Any text is kept, so the compiler's refusal can name the Step.
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<RegistryAuth, E> {
                Ok(RegistryAuth::Input(v.to_string()))
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
}

/// The forge credential a Step asks for (ADR-0076 §9): `forge_token: read`
/// or `forge_token: write`. Core mints it when each Attempt launches and
/// mounts it as two files, `/scarab/secrets/forge-token` and
/// `/scarab/secrets/forge-username`, never as an environment variable.
/// Run creation decides whether the Step may have it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForgeToken {
    /// Read the Run's repository. A fork pull request always gets this.
    Read,
    /// Push to the Run's repository. Only a forge that mints short-lived
    /// tokens (GitHub App mode) can give it.
    Write,
}

impl ForgeToken {
    pub fn as_str(self) -> &'static str {
        match self {
            ForgeToken::Read => "read",
            ForgeToken::Write => "write",
        }
    }
}

/// The longest cloud identity name, in characters (ADR-0090).
pub const MAX_CLOUD_IDENTITY_NAME_CHARS: usize = 63;

/// The most cloud identities one Step may ask for.
pub const MAX_STEP_IDENTITIES: usize = 8;

/// Whether `name` is a cloud identity name (ADR-0090):
/// `[a-z0-9][a-z0-9-]{0,62}`. The rule lives where a Step names an identity,
/// and the cloud identity record checks its own name with it, so the two
/// never disagree.
pub fn is_cloud_identity_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && name.len() <= MAX_CLOUD_IDENTITY_NAME_CHARS
}

/// Whether `name` is the name of a cloud identity target (ADR 0105): the rule
/// of an identity's name ([`is_cloud_identity_name`]). Credentials carry it,
/// and an AWS account's 12 digits are one.
pub fn is_cloud_identity_target_name(name: &str) -> bool {
    is_cloud_identity_name(name)
}

/// One entry of a Step's `identities:`. In a Pipeline file it is the name of
/// a cloud identity, or `{ name: aws, target: data }` for one that has
/// targets (ADR 0105), where the target may be `${{ matrix.<dim> }}`. In a
/// library it names an entry of the library's
/// `cloud_identities`, and may be written `{ name: registry, if: "${{
/// inputs.push }}" }`: the Step asks for it only when that `boolean` input of
/// the library is true (ADR 0099 §1). A compiled Step holds identity names
/// and targets as text, and no `if`.
///
/// Serialized as the bare name when it has no `if` and no target, the shape
/// stored before the map form existed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentityRef {
    pub name: String,
    pub only_if: Option<String>,
    /// Which of the identity's targets the Step gets credentials for.
    pub target: Option<String>,
}

impl IdentityRef {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            only_if: None,
            target: None,
        }
    }

    /// The input the `if` reads, when it is written as exactly
    /// `${{ inputs.<name> }}`.
    pub(crate) fn input_name(&self) -> Option<String> {
        exact_input_name(self.only_if.as_deref()?)
    }
}

impl From<&str> for IdentityRef {
    fn from(name: &str) -> Self {
        Self::named(name)
    }
}

impl Serialize for IdentityRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.only_if.is_none() && self.target.is_none() {
            return s.serialize_str(&self.name);
        }
        use serde::ser::SerializeMap;
        let mut map = s.serialize_map(None)?;
        map.serialize_entry("name", &self.name)?;
        if let Some(only_if) = &self.only_if {
            map.serialize_entry("if", only_if)?;
        }
        if let Some(target) = &self.target {
            map.serialize_entry("target", target)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for IdentityRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Entry {
            name: String,
            #[serde(default, rename = "if")]
            only_if: Option<String>,
            #[serde(default)]
            target: Option<String>,
        }
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = IdentityRef;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "a cloud identity name, `{ name: NAME, target: TARGET }`, or (in a library) \
                     `{ name: ENTRY, if: \"${{ inputs.<name> }}\" }`",
                )
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<IdentityRef, E> {
                Ok(IdentityRef::named(v))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<IdentityRef, A::Error> {
                let e = Entry::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(IdentityRef {
                    name: e.name,
                    only_if: e.only_if,
                    target: e.target,
                })
            }
        }
        d.deserialize_any(Visitor)
    }
}

/// The directory a Step's cloud identity tokens are mounted in (ADR-0090):
/// one directory per identity, holding its token as the file `token`.
pub const CLOUD_IDENTITY_DIR: &str = "/scarab/identity";

/// The prefix of the env names that point a Step at its cloud identity
/// tokens, one per identity ([`cloud_identity_token_env`]).
pub const CLOUD_IDENTITY_ENV_PREFIX: &str = "SCARAB_IDENTITY_";

/// The file a Step reads the token of its cloud identity `name` from:
/// `/scarab/identity/<name>/token`. Scarab replaces it at half its life.
pub fn cloud_identity_token_file(name: &str) -> String {
    format!("{CLOUD_IDENTITY_DIR}/{name}/token")
}

/// The file a Step's SDK reads the credential document of its `certificate`
/// cloud identity `name` from, through the credential server:
/// `/scarab/identity/<name>/credentials.json`. The plugin that serves the
/// identity made the document; Scarab replaces it before it expires.
pub fn cloud_identity_credentials_file(name: &str) -> String {
    format!("{CLOUD_IDENTITY_DIR}/{name}/credentials.json")
}

/// The port the credential server listens on inside a Step's Pod, on
/// `127.0.0.1` only. It starts before any service container, so none can
/// take the port first. Chosen below the Linux ephemeral range
/// (32768-60999) and away from the ports common services use.
pub const CLOUD_IDENTITY_CREDENTIAL_SERVER_PORT: u16 = 29090;

/// The file the credential server's token is in, mounted in the Step
/// container only: a process asking the credential server for a
/// credential document presents it. The name starts with `.`, so no
/// identity directory (`[a-z0-9]…`) is ever this path.
pub const CLOUD_IDENTITY_SERVER_TOKEN_FILE: &str = "/scarab/identity/.server-token";

/// The address the credential server serves the credential document of the
/// `certificate` cloud identity `name` at:
/// `http://127.0.0.1:<port>/<name>`.
pub fn cloud_identity_credential_server_url(name: &str) -> String {
    format!("http://127.0.0.1:{CLOUD_IDENTITY_CREDENTIAL_SERVER_PORT}/{name}")
}

/// The env name that holds [`cloud_identity_token_file`] for the cloud
/// identity `name`: `SCARAB_IDENTITY_<NAME>_TOKEN_FILE`, the name upper-cased
/// with `-` as `_`. A name has no `_`, so two names never share one.
pub fn cloud_identity_token_env(name: &str) -> String {
    format!(
        "{CLOUD_IDENTITY_ENV_PREFIX}{}_TOKEN_FILE",
        name.to_ascii_uppercase().replace('-', "_")
    )
}

/// The directory a Step's secrets are mounted in, one file per secret
/// (ADR-0014): `/scarab/secrets/<name>`. The forge credential's two files
/// live there too.
pub const SECRETS_DIR: &str = "/scarab/secrets";

/// The file the forge credential's token is mounted as, in [`SECRETS_DIR`].
pub const FORGE_TOKEN_FILE: &str = "forge-token";

/// The file the forge credential's username is mounted as, in [`SECRETS_DIR`].
pub const FORGE_USERNAME_FILE: &str = "forge-username";

/// File names in [`SECRETS_DIR`] that Scarab writes itself. A secret with
/// one of these names would replace Scarab's file, so the Pipeline check
/// refuses it.
pub const RESERVED_SECRET_FILES: [&str; 2] = [FORGE_TOKEN_FILE, FORGE_USERNAME_FILE];

/// One entry of a Step's `secrets:` list. Written as a bare name (`TOKEN`),
/// the secret is a file only, `/scarab/secrets/TOKEN`. Written as
/// `{ name: TOKEN, env: true }`, it is also the environment variable
/// `TOKEN`, which the k8s executor fills from the Pod's Secret
/// (`valueFrom.secretKeyRef`), never as a value in the Pod spec.
///
/// `{ input: new_password }` names one of the Pipeline's `type: secret`
/// inputs instead of a stored secret (ADR 0108). The compiler moves such an
/// entry to [`StepSpec::secret_inputs`](crate::StepSpec::secret_inputs), so a
/// compiled Step's `secrets` name stored secrets only.
///
/// Serialized as the bare name when `env` is false, so an IR stored before
/// the map form existed reads the same, and reads as file-only.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SecretRef {
    pub name: String,
    /// Also set the environment variable `name` to the value.
    pub env: bool,
    /// The secret input the value comes from. `None` in a compiled Step.
    pub input: Option<String>,
}

/// A secret input a Step gets (ADR 0108): the file
/// `/scarab/secrets/<name>` and, with `env`, the environment variable `name`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretInputRef {
    pub input: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub env: bool,
}

impl SecretRef {
    /// A secret delivered as a file only.
    pub fn file(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            env: false,
            input: None,
        }
    }

    /// A secret delivered as a file and as the environment variable `name`.
    pub fn file_and_env(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            env: true,
            input: None,
        }
    }
}

impl From<&str> for SecretRef {
    fn from(name: &str) -> Self {
        Self::file(name)
    }
}

impl From<String> for SecretRef {
    fn from(name: String) -> Self {
        Self::file(name)
    }
}

impl Serialize for SecretRef {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        if self.env || self.input.is_some() {
            use serde::ser::SerializeMap;
            let mut map = s.serialize_map(None)?;
            map.serialize_entry("name", &self.name)?;
            if self.env {
                map.serialize_entry("env", &self.env)?;
            }
            if let Some(input) = &self.input {
                map.serialize_entry("input", input)?;
            }
            map.end()
        } else {
            s.serialize_str(&self.name)
        }
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Entry {
            #[serde(default)]
            name: Option<String>,
            #[serde(default)]
            env: bool,
            #[serde(default)]
            input: Option<String>,
        }
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = SecretRef;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "a secret name, `{ name: NAME, env: true }`, or `{ input: INPUT }` for a \
                     secret input",
                )
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<SecretRef, E> {
                Ok(SecretRef::file(v))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<SecretRef, A::Error> {
                let e = Entry::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                let name = e
                    .name
                    .or_else(|| e.input.clone())
                    .ok_or_else(|| serde::de::Error::missing_field("name"))?;
                Ok(SecretRef {
                    name,
                    env: e.env,
                    input: e.input,
                })
            }
        }
        d.deserialize_any(Visitor)
    }
}

/// Whether `name` can be a secret's file name in [`SECRETS_DIR`] and a key
/// of the Kubernetes Secret that holds it: letters, digits, `-`, `_` and
/// `.`, not starting with `.` (the kubelet keeps its own `..data` entries
/// there), at most 253 bytes.
pub fn is_secret_file_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Whether `name` is an environment variable name a shell can read as
/// `$name`: letters, digits and `_`, not starting with a digit.
pub fn is_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}
