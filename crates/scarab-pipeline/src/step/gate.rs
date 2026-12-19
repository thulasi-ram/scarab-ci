//! A gate Step's settings (ADR-0091 §1), and what a plugin gate waits on
//! and returns (ADR-0076 §7).

use crate::params::{Interface, OutputSpec, ParamType};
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
    /// release must hold exactly these ([`check_gate_outputs`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputSpec>,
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

/// The most bytes of output one plugin gate release may carry, as JSON: the
/// cap on a Step's results (ADR-0041).
pub const MAX_GATE_OUTPUT_BYTES: usize = 64 * 1024;

/// Check a plugin's outputs against what its gate declares (ADR-0076 §7):
/// exactly the declared names, each of its declared type (`string`,
/// `boolean` or `number`; nothing is converted), at most
/// [`MAX_GATE_OUTPUT_BYTES`] in all. What is returned is stored as the
/// gate's results; a downstream Step reads it as `${{ outputs.<gate>.<name>
/// }}`, a value from outside the Pipeline ([`ValueSource::Outside`](crate::ValueSource::Outside)).
pub fn check_gate_outputs(
    declared: &[OutputSpec],
    got: &serde_json::Map<String, serde_json::Value>,
) -> Result<BTreeMap<String, serde_json::Value>, String> {
    let size = serde_json::to_vec(got)
        .map(|v| v.len())
        .unwrap_or(usize::MAX);
    if size > MAX_GATE_OUTPUT_BYTES {
        return Err(format!(
            "the outputs are {size} bytes; at most {MAX_GATE_OUTPUT_BYTES} are kept"
        ));
    }
    // Postgres `jsonb` cannot hold U+0000; refuse it here as a bad output
    // rather than fail the write.
    if let Some(k) = got.keys().find(|k| k.contains('\0')) {
        return Err(format!(
            "output name `{}` contains a NUL character",
            k.escape_debug()
        ));
    }
    let names = || {
        declared
            .iter()
            .map(|o| o.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if let Some(extra) = got.keys().find(|k| !declared.iter().any(|o| &o.name == *k)) {
        return Err(format!(
            "output `{}` is not one the gate declares (it declares: [{}])",
            extra.escape_debug(),
            names()
        ));
    }
    let mut out = BTreeMap::new();
    for o in declared {
        let Some(v) = got.get(&o.name) else {
            return Err(format!(
                "output `{}` is missing; a release returns every output the gate declares \
                 ([{}])",
                o.name,
                names()
            ));
        };
        let ok = match o.r#type {
            ParamType::String => v.is_string(),
            ParamType::Boolean => v.is_boolean(),
            ParamType::Number => v.is_number(),
            ParamType::Choice => false,
        };
        if !ok {
            return Err(format!(
                "output `{}` must be a {}, got `{}`",
                o.name,
                param_type_name(o.r#type),
                json_kind(v)
            ));
        }
        if v.as_str().is_some_and(|s| s.contains('\0')) {
            return Err(format!("output `{}` contains a NUL character", o.name));
        }
        out.insert(o.name.clone(), v.clone());
    }
    Ok(out)
}

/// The wire name of a [`ParamType`].
fn param_type_name(t: ParamType) -> &'static str {
    match t {
        ParamType::String => "string",
        ParamType::Boolean => "boolean",
        ParamType::Number => "number",
        ParamType::Choice => "choice",
    }
}

/// The JSON kind of `v`, for a message.
fn json_kind(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// Check a plugin gate's declared [`Interface`] (ADR-0076 §7): its inputs as
/// any launch parameter's ([`params::validate_param_specs`]); its outputs
/// named as a result is (`[A-Za-z0-9_-]`, 1-64), distinct, and of a type
/// a release can be checked against (`string`, `boolean`, `number`).
/// Each problem is pushed onto `diagnostics`, prefixed with `what`.
pub fn validate_gate_interface(iface: &Interface, what: &str, diagnostics: &mut Vec<String>) {
    params::validate_param_specs(&iface.inputs, what, diagnostics);
    for p in &iface.inputs {
        if p.default
            .as_ref()
            .is_some_and(|d| d.to_string().contains("${{"))
        {
            diagnostics.push(format!(
                "{what}: input `{}` has a default holding `${{{{ … }}}}`; a default is a plain \
                 value",
                p.name
            ));
        }
    }
    let mut seen = BTreeSet::new();
    for o in &iface.outputs {
        let name_ok = !o.name.is_empty()
            && o.name.len() <= 64
            && o.name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !name_ok {
            diagnostics.push(format!(
                "{what}: output `{}` must be 1-64 of `A-Z`, `a-z`, `0-9`, `_`, `-`",
                o.name.escape_debug()
            ));
        }
        if !seen.insert(o.name.as_str()) {
            diagnostics.push(format!("{what}: output `{}` is declared twice", o.name));
        }
        if o.r#type == ParamType::Choice {
            diagnostics.push(format!(
                "{what}: output `{}` is a `choice`; an output is a `string`, `boolean` or \
                 `number`",
                o.name
            ));
        }
    }
}
