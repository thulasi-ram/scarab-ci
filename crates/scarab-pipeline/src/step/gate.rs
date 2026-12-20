//! A gate Step's settings, the plugin gate a Step waits on and the
//! connections it uses, and the origin chain of a compiled Step.

use super::exact_input_name;
use crate::params::{Interface, OutputSpec};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// What a `gate: plugin` node waits on (ADR-0076 §7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginGateSpec {
    /// The installation, in the Run's org, whose plugin releases the gate.
    pub installation: String,
    /// The gate's name in the plugin's manifest.
    pub gate: String,
    /// What the plugin returns on a release, each value of its type. A
    /// release must hold exactly these
    /// ([`check_gate_outputs`](crate::check_gate_outputs)).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputSpec>,
    /// The connection the gate uses in each slot it names (ADR 0097 §2):
    /// slot to a connection name or exactly `${{ inputs.<name> }}`, which
    /// Run creation decides. A slot left out uses its connection `default`.
    /// Left out of the IR when empty, so a gate that names none is stored
    /// as before; one that names any raises the IR version to
    /// [`IR_VERSION_PLUGIN_CONNECTIONS`](crate::IR_VERSION_PLUGIN_CONNECTIONS).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub connections: BTreeMap<String, ConnectionChoice>,
}

impl PluginGateSpec {
    /// The Principal that may release the gate: `plugin:<installation>`.
    pub fn releaser(&self) -> String {
        format!("plugin:{}", self.installation)
    }
}

/// A gate a plugin installed in the caller's org declares (ADR-0076 §7), as
/// the caller hands it to the compiler: its interface, and the approved
/// manifest it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginGateDef {
    /// `inputs` are checked against the caller's `with:`; `outputs` are what
    /// the plugin returns.
    pub interface: Interface,
    /// SHA-256 of the installation's approved manifest, recorded as the
    /// gate's `origin` content hash.
    pub manifest_sha256: String,
    /// The connection slots the manifest declares, which an invoke's
    /// `connections:` may name (ADR 0097 §2). `None` for an offline
    /// stand-in ([`unresolved_plugin_gate_stubs`](crate::unresolved_plugin_gate_stubs)),
    /// which accepts any slot.
    pub connection_slots: Option<BTreeSet<String>>,
}

/// A gate Step's `gate:` (ADR-0091 §1): the gate's kind, and the settings
/// that kind takes. Written as the kind alone (`gate: manual`) or as a map
/// (`gate: { kind: timer, after: 600 }`), whose unknown keys are refused.
/// A stored IR holds the kind alone, its settings flat beside it (see
/// `StepSpec`'s `Serialize` in `ir.rs`), and reads either. Which setting
/// a kind takes is [`validate`](crate::validate)'s to check. The map form's
/// serde is derived with `remote = "Self"`; the impls below add the short
/// form.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Gate {
    /// `manual`, `timer`, `external` or `plugin`. Unset only on an `invoke:
    /// plugin:…` Step: its plugin sets it, and it compiles to `plugin`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// `timer` only, required there: seconds to wait, from when its `needs`
    /// finished, before the gate releases itself (ADR-0008).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<u32>,
    /// Opt-in expiry (ADR-0047), in seconds: the gate (and the Run) fails if
    /// still unreleased this long after its `needs` finished, on its own
    /// clock. Unset, it may wait forever; a plugin gate must set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_after: Option<u32>,
    /// `manual` only (ADR-0091 §2): a CEL condition decided once when the
    /// gate is reached. Only `true` approves it (**approved by
    /// condition**); anything else leaves it waiting for a person.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve_when: Option<String>,
}

impl Gate {
    /// A gate of `kind` with no settings, as `gate: <kind>` is written.
    pub fn of_kind(kind: &str) -> Self {
        Gate {
            kind: Some(kind.to_string()),
            ..Gate::default()
        }
    }

    /// The gate's kind; `None` on an `invoke: plugin:` Step before it
    /// compiles.
    pub fn kind(&self) -> Option<&str> {
        self.kind.as_deref()
    }
}

impl Serialize for Gate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.kind() {
            Some(kind) if *self == Gate::of_kind(kind) => serializer.serialize_str(kind),
            _ => Gate::serialize(self, serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Gate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GateVisitor;
        impl<'de> Visitor<'de> for GateVisitor {
            type Value = Gate;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a gate kind, or a map of `kind` and the gate's settings")
            }

            fn visit_str<E: de::Error>(self, kind: &str) -> Result<Gate, E> {
                Ok(Gate::of_kind(kind))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Gate, A::Error> {
                Gate::deserialize(de::value::MapAccessDeserializer::new(map))
            }
        }
        deserializer.deserialize_any(GateVisitor)
    }
}

/// The longest `gate.expires_after` a plugin gate may set: 30 days, in
/// seconds. A plugin gate must end (ADR-0076 §7); without a cap, the largest
/// value (about 136 years) would make its expiry optional in practice.
pub const MAX_PLUGIN_GATE_EXPIRES_AFTER_SECS: u32 = 30 * 24 * 60 * 60;

/// The kind of one link in an invoke chain (ADR-0076). The compiler writes
/// [`File`](OriginKind::File) for `invoke: file:` and
/// [`Library`](OriginKind::Library) for `invoke: lib:`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OriginKind {
    /// A library file in the same repository (`.scarab/lib/…`).
    File,
    /// An installed library (ADR-0076).
    Library,
    /// A plugin's gate (ADR-0076).
    Plugin,
    /// The Environment approval gate an Environment added to the Run
    /// (ADR-0078 §2): `name` is the Environment, `content_hash` is empty.
    Environment,
    /// The Run-start approval gate the org's Fork Run approval setting adds
    /// in front of every root Step of a Run of fork code (ADR-0086 §9): a
    /// `manual` gate, `name` is the setting that applied, `content_hash` is
    /// empty. It is never an Environment approval gate
    /// ([`StepSpec::counts_as_environment_approval_gate`](super::StepSpec::counts_as_environment_approval_gate)). This release
    /// only reads it, so that it can load and hold such a Run created by a
    /// later release; nothing here writes it.
    ForkRunApprovalGate,
}

/// The wire name of [`OriginKind::ForkRunApprovalGate`], for code that reads
/// a stored IR as JSON.
pub const FORK_RUN_APPROVAL_GATE_KIND: &str = "fork_run_approval_gate";

/// One link of a compiled Step's [`origin`](super::StepSpec::origin).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginEntry {
    pub kind: OriginKind,
    /// For a `file` link, the repo-relative library path; for a `library`
    /// link, the installed library name.
    pub name: String,
    /// Where an installed library comes from (its git source and commit);
    /// `None` for a `file` link. Policies match a library by this, since the
    /// name is chosen at install (ADR-0076 §1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// SHA-256 of the library source, lowercase hex.
    pub content_hash: String,
}

/// SHA-256 of `bytes`, lowercase hex.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The connection a plugin gate uses in one of its slots (ADR 0097 §2),
/// stored in the IR ([`PluginGateSpec::connections`](crate::PluginGateSpec::connections)).
/// Written, and serialized, as the plain string either way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionChoice {
    /// A connection name: a DNS-1123 label.
    Name(String),
    /// Exactly `${{ inputs.<name> }}`, as written: a `string` or `choice`
    /// input of the library, or a launch parameter of the Pipeline file.
    /// Decided when the Run is created.
    Input(String),
}

impl ConnectionChoice {
    /// A connection name, or exactly one `inputs` read; `None` for any
    /// other text.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if is_connection_name(text) {
            Some(ConnectionChoice::Name(text.to_string()))
        } else {
            exact_input_name(text).map(|_| ConnectionChoice::Input(text.to_string()))
        }
    }

    /// The input the choice reads, when it is one.
    pub fn input_name(&self) -> Option<String> {
        match self {
            ConnectionChoice::Name(_) => None,
            ConnectionChoice::Input(text) => exact_input_name(text),
        }
    }

    /// The text as written.
    pub fn as_str(&self) -> &str {
        match self {
            ConnectionChoice::Name(t) | ConnectionChoice::Input(t) => t,
        }
    }
}

impl Serialize for ConnectionChoice {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_str().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ConnectionChoice {
    /// What the compiler stored: a connection name or exactly one input
    /// read. Any other text is an error, so a stored IR cannot carry a name
    /// the compiler would refuse.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        ConnectionChoice::parse(&text).ok_or_else(|| {
            serde::de::Error::custom(format!(
                "`{text}` is neither a connection name nor exactly `${{{{ inputs.<name> }}}}`"
            ))
        })
    }
}

/// Whether `name` is a connection name: a DNS-1123 label (lowercase letters,
/// digits and `-`, 1 to 63 characters, starting and ending with a letter or
/// digit), the rule the plugin store and the broker path apply.
pub(crate) fn is_connection_name(name: &str) -> bool {
    let b = name.as_bytes();
    let edge = |c: &u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    (1..=63).contains(&b.len())
        && b.first().is_some_and(edge)
        && b.last().is_some_and(edge)
        && b.iter().all(|c| edge(c) || *c == b'-')
}
