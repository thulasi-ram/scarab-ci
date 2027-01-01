//! A pipeline's interface (its typed inputs and its outputs) and
//! launch-parameter coercion + resolution (ADR-0043).
//!
//! A pipeline's [`Interface::inputs`](crate::Interface) declares typed launch
//! parameters ([`ParamSpec`]). A caller supplies raw values (a launch `params`
//! map, or an invoke `with:`); this module turns those into a validated,
//! fully-typed `name → value` map, applying defaults for absent optionals and
//! failing **closed** on anything wrong — an unknown param, a value that will
//! not coerce, a choice outside its options, a `validate:` predicate that does
//! not hold.
//!
//! Pure (ADR-0031): no I/O; the engine builds the supplied map at the edge and
//! calls in. Shared by the compile-time invoke path and the launch path so the
//! two agree byte-for-byte.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::cel;
use crate::diagnostic::PipelineError;

/// A pipeline's reuse / launch interface (ADR-0038, ADR-0043) — its explicit
/// contract with an `invoke:` caller *and* with a launch (`POST /v1/runs`,
/// manual dispatch). `inputs` are the **typed launch parameters** the caller
/// supplies (via `with:` for an invoke, or a launch `params` map); `outputs` are
/// the names the pipeline exposes, each of which must be one of its step ids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interface {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<ParamSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs: Vec<OutputSpec>,
}

impl Interface {
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty() && self.outputs.is_empty()
    }

    /// The declared output names, in order.
    pub fn output_names(&self) -> Vec<String> {
        self.outputs.iter().map(|o| o.name.clone()).collect()
    }

    /// This interface with each boolean input's default as the boolean a
    /// launch resolves it to: `"false"`, `"no"` (a bare YAML `no` is a
    /// string) and `"true"`, `"yes"` become `false` and `true`, as
    /// [`coerce`] reads them. A client that reads the compiled interface
    /// (the Run dialog) then sees the default the server applies. A default
    /// that does not coerce is left for [`validate_param_specs`] to report.
    pub(crate) fn with_typed_boolean_defaults(mut self) -> Self {
        for p in &mut self.inputs {
            if p.r#type != ParamType::Boolean {
                continue;
            }
            if let Some(typed) = p.default.as_ref().and_then(|d| coerce(d, p.r#type).ok()) {
                p.default = Some(typed);
            }
        }
        self
    }
}

/// One output an [`Interface`] declares (ADR-0076 §7). A library names one of
/// its Step ids, whose results a caller reads; a plugin gate names a value
/// its plugin returns when it releases the gate, of the declared `type`. A
/// bare string is `{ name, type: string }`, and is written back as one, so a
/// library's interface reads as it always did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSpec {
    pub name: String,
    /// The type a plugin gate's value must have: `string`, `boolean` or
    /// `number`. Only a plugin gate's outputs are typed; a library output
    /// is a Step's results and is always `string`.
    pub r#type: ParamType,
    pub description: Option<String>,
}

impl OutputSpec {
    /// A `string` output named `name`.
    pub fn named(name: impl Into<String>) -> Self {
        OutputSpec {
            name: name.into(),
            r#type: ParamType::String,
            description: None,
        }
    }
}

impl Serialize for OutputSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        if self.r#type == ParamType::String && self.description.is_none() {
            return serializer.serialize_str(&self.name);
        }
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("name", &self.name)?;
        map.serialize_entry("type", &self.r#type)?;
        if let Some(d) = &self.description {
            map.serialize_entry("description", d)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OutputSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Full {
            name: String,
            #[serde(rename = "type", default)]
            r#type: ParamType,
            #[serde(default)]
            description: Option<String>,
        }
        /// Dispatched on the shape, like [`ParamSpec`], so a misspelled key
        /// is named in the error.
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = OutputSpec;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an output name, or an output map with a `name`")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<OutputSpec, E> {
                Ok(OutputSpec::named(v))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<OutputSpec, A::Error> {
                let f = Full::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(OutputSpec {
                    name: f.name,
                    r#type: f.r#type,
                    description: f.description,
                })
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
}

/// The largest file a `type: file` input may take, in bytes (10 MiB). It is a
/// fixed ceiling: a `max_size:` above it is refused at compile, and the
/// server's own upload limit may only lower it, so a Pipeline that compiles
/// takes the same files on every server.
pub const FILE_PARAM_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// The most `type: file` inputs one Pipeline may declare. A `run.create`
/// Policy reads them as a list capped at this length (`file_inputs`).
pub const MAX_FILE_INPUTS: usize = 8;

/// The most places one Run stores its files at: each file input at its
/// declared path, and each library file input at the library's path
/// (ADR 0096 §4). Each is one Depot write when the Run is created.
pub const MAX_FILE_PLACEMENTS: usize = 16;

/// Whether `c` is a character a person cannot see in a name or a path, or
/// that changes how the text around it reads: a control character, a bidi
/// control (U+061C, U+200E, U+200F, U+202A-U+202E, U+2066-U+2069), a
/// zero-width or invisible character (U+00AD, U+115F, U+1160, U+180E,
/// U+200B-U+200D, U+2060-U+2064, U+3164, U+FEFF), a variation selector
/// (U+FE00-U+FE0F, U+E0100-U+E01EF), a tag character (U+E0000-U+E007F)
/// or a line or paragraph separator (U+2028, U+2029). A file input's path
/// refuses them, and an uploaded file's name drops them.
pub fn is_hidden_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{115F}'
                | '\u{1160}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{2069}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
                | '\u{E0100}'..='\u{E01EF}'
                | '\u{2028}'
                | '\u{2029}'
        )
}

/// Why `path` cannot be where a file input's file lands, if it cannot. The
/// path is relative to the Workspace root, names one literal file, and stays
/// out of source control state and the Pipeline's own files.
pub(crate) fn file_path_problem(path: &str) -> Option<String> {
    if path.is_empty() {
        return Some("is empty".into());
    }
    if path.starts_with('/') {
        return Some("must be relative to the Workspace root (no leading `/`)".into());
    }
    if path.chars().any(is_hidden_char) {
        return Some("must not contain a control, bidi or zero-width character".into());
    }
    if path.contains('*') {
        return Some("must not contain `*`".into());
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == "..")
    {
        return Some("must not contain an empty, `.` or `..` segment".into());
    }
    if segments.iter().any(|s| s.eq_ignore_ascii_case(".git")) {
        return Some("must not contain a `.git` segment".into());
    }
    if segments[0].eq_ignore_ascii_case(".scarab") {
        return Some("must not be under `.scarab`".into());
    }
    path_shell_rule(path)
}

/// The shell rule (ADR 0096 §1, owner decision 2026-12-20): a file
/// input's path is a fixed value a Step's `command` may hold, where a shell
/// reads spaces, `;`, `$`, quotes and backticks, and a program reads a
/// word starting with `-` as an option. So each segment holds only letters,
/// digits, `.`, `_`, `+` and `-`, and does not start with `-`.
fn path_shell_rule(path: &str) -> Option<String> {
    for segment in path.split('/') {
        if let Some(c) = segment
            .chars()
            .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '+' | '-')))
        {
            // Hidden characters were refused before this rule, so the text
            // shown is the text written.
            return Some(format!(
                "has `{c}` in `{segment}`: each part of the path may hold only letters, \
                 digits, `.`, `_`, `+` and `-`"
            ));
        }
        if segment.starts_with('-') {
            return Some(format!(
                "has a part that starts with `-` (`{segment}`), which a program reads as an \
                 option"
            ));
        }
    }
    None
}

/// The declared type of a launch parameter (ADR-0043) — a **closed vocabulary**
/// so a supplied value can be coerced to a known shape and validated
/// fail-closed. Serialized lowercase (`string`, `boolean`, `number`, `choice`,
/// `file`, `secret`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ParamType {
    /// A free-form string (the default, and what a bare-string input becomes).
    #[default]
    String,
    /// A boolean; `"true"`/`"false"`/`"yes"`/`"no"` string forms coerce.
    Boolean,
    /// A JSON number; numeric string forms coerce.
    Number,
    /// A string constrained to one of a fixed `options` list.
    Choice,
    /// A file the caller uploads, placed at the input's `path` in the
    /// Workspace. It takes no text value and has no default. One with
    /// `secret: true` is never placed there ([`ParamSpec::is_workspace_file`]).
    File,
}

/// What a text value must be (`format:`). It is checked and left unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamFormat {
    /// One JSON value.
    Json,
}

impl ParamFormat {
    /// Why `text` is not of this format. Names the place in the text and
    /// never quotes it: the text may be a secret.
    fn problem(self, text: &str) -> Option<String> {
        match self {
            ParamFormat::Json => serde_json::from_str::<serde::de::IgnoredAny>(text)
                .err()
                .map(|e| {
                    format!(
                        "is not valid JSON (line {}, column {})",
                        e.line(),
                        e.column()
                    )
                }),
        }
    }
}

/// The most secret inputs a Pipeline may declare.
pub const MAX_SECRET_INPUTS: usize = 8;

/// The largest value a secret input takes, in bytes: of its text, or of its file.
pub const SECRET_INPUT_MAX_BYTES: usize = 32 * 1024;

impl ParamType {
    /// The type as an author writes it in `type:`.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ParamType::String => "string",
            ParamType::Boolean => "boolean",
            ParamType::Number => "number",
            ParamType::Choice => "choice",
            ParamType::File => "file",
        }
    }
}

/// A single typed launch parameter (ADR-0043). Backward compatible with the
/// bare-name inputs of ADR-0038: a YAML/JSON **string** deserializes to
/// `ParamSpec { name, type: string, required: true, .. }`, while a **map**
/// deserializes to the full form. Serialization always emits the map form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParamSpec {
    /// The parameter name — must be env-safe (`SCARAB_PARAM_<NAME>`).
    pub name: String,
    /// The declared type. Defaults to [`ParamType::String`].
    #[serde(rename = "type")]
    pub r#type: ParamType,
    /// Whether the caller must supply a value. Defaults to `true`. An optional
    /// param (`required: false`) **must** carry a `default` — this makes the
    /// resolved parameter set *total* (ADR-0043).
    pub required: bool,
    /// A default value, used when an optional param is not supplied. Mandatory
    /// for `required: false`; nonsensical (and rejected) for `required: true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    /// For `type: choice`, the allowed values (non-empty). A supplied value must
    /// be a string in this list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
    /// An optional CEL predicate over the resolved value (bound as `value`),
    /// evaluated at resolve time; `false`/non-bool fails the launch fail-closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validate: Option<String>,
    /// Human-facing description (for a later describe/catalog surface).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// For `type: file`, where the file lands, relative to the Workspace
    /// root. Left out of the stored IR when absent, so an IR stored before
    /// file inputs existed serialises as it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// For `type: file`, the largest file the input takes, in bytes. Written
    /// as a number of bytes or as `<n>B`, `<n>KiB` or `<n>MiB`; stored as
    /// the number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<u64>,
    /// What the text of a `string` must be. Left out of the stored IR when
    /// absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ParamFormat>,
    /// Whether the value is a secret (ADR 0109), whatever its type. A secret
    /// is never one of the resolved parameters, so no expression and no
    /// `SCARAB_PARAM_*` can hold it: a Step gets it as a file by naming it in
    /// `secrets:`, and a library or a plugin gate through a secret input of
    /// its own. Left out of the stored IR when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secret: bool,
}

impl ParamSpec {
    /// Whether the input's file is uploaded and placed in the Workspace. Ask
    /// this, never the type alone: a secret file is neither.
    pub fn is_workspace_file(&self) -> bool {
        self.r#type == ParamType::File && !self.secret
    }
}

/// `type:` as written, and whether it is the `type: secret` of Scarab 0.35. A
/// Run stored then still reads, as the `string` with `secret: true` it is;
/// the compiler refuses one in a file (validate/secret_inputs.rs).
fn written_type<'de, D: serde::Deserializer<'de>>(d: D) -> Result<(ParamType, bool), D::Error> {
    use serde::de::IntoDeserializer;
    let text = std::borrow::Cow::<'de, str>::deserialize(d)?;
    if text == "secret" {
        return Ok((ParamType::String, true));
    }
    ParamType::deserialize(text.as_ref().into_deserializer()).map(|t| (t, false))
}

impl<'de> Deserialize<'de> for ParamSpec {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        /// The full map form; every field defaulted so a partial map fills in.
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Full {
            name: String,
            #[serde(rename = "type", default, deserialize_with = "written_type")]
            r#type: (ParamType, bool),
            #[serde(default = "default_true")]
            required: bool,
            #[serde(default)]
            default: Option<serde_json::Value>,
            #[serde(default)]
            options: Option<Vec<String>>,
            #[serde(default)]
            validate: Option<String>,
            #[serde(default)]
            description: Option<String>,
            #[serde(default)]
            path: Option<String>,
            #[serde(default, deserialize_with = "byte_size")]
            max_size: Option<u64>,
            #[serde(default)]
            format: Option<ParamFormat>,
            #[serde(default)]
            secret: bool,
        }

        /// Dispatched on the input's SHAPE rather than by `#[serde(untagged)]`,
        /// which is what the bare-string/map choice actually is. Untagged tries
        /// both arms and, on failure, reports only "data did not match any
        /// variant" — swallowing the `deny_unknown_fields` message that names
        /// the misspelled key, which is the whole point of denying. A string is
        /// a string and a map is a map; there is nothing to guess.
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = ParamSpec;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a parameter name, or a parameter map with a `name`")
            }
            /// Backward-compat with ADR-0038's bare-name inputs.
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<ParamSpec, E> {
                Ok(ParamSpec {
                    name: v.to_string(),
                    r#type: ParamType::String,
                    required: true,
                    default: None,
                    options: None,
                    validate: None,
                    description: None,
                    path: None,
                    max_size: None,
                    format: None,
                    secret: false,
                })
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<ParamSpec, A::Error> {
                let f = Full::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(ParamSpec {
                    name: f.name,
                    r#type: f.r#type.0,
                    required: f.required,
                    default: f.default,
                    options: f.options,
                    validate: f.validate,
                    description: f.description,
                    path: f.path,
                    max_size: f.max_size,
                    format: f.format,
                    secret: f.secret || f.r#type.1,
                })
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
}

fn default_true() -> bool {
    true
}

/// `max_size:` as written: a whole number of bytes, or a string `<n>B`,
/// `<n>KiB` or `<n>MiB`.
fn byte_size<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Bytes(u64),
        Text(String),
    }
    match Option::<Raw>::deserialize(d)? {
        None => Ok(None),
        Some(Raw::Bytes(n)) => Ok(Some(n)),
        Some(Raw::Text(t)) => parse_byte_size(&t)
            .map(Some)
            .map_err(serde::de::Error::custom),
    }
}

/// Parse a size written as `<n>B`, `<n>KiB` or `<n>MiB` (binary units only),
/// or a bare number of bytes, into bytes.
pub(crate) fn parse_byte_size(raw: &str) -> Result<u64, String> {
    let t = raw.trim();
    let digits = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(digits);
    let bad = || format!("`{raw}` is not a size; write bytes, or <n>B, <n>KiB or <n>MiB");
    let n: u64 = num.parse().map_err(|_| bad())?;
    let mult: u64 = match unit.trim() {
        "" | "B" => 1,
        "KiB" => 1024,
        "MiB" => 1024 * 1024,
        _ => return Err(bad()),
    };
    n.checked_mul(mult).ok_or_else(bad)
}

/// Is `s` a valid identifier (`[A-Za-z_][A-Za-z0-9_]*`)? Used to keep declared
/// input names env-var-safe.
pub(crate) fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn param_err(msg: impl Into<String>) -> PipelineError {
    PipelineError::Param(msg.into())
}

/// Coerce a raw JSON value to the shape of a declared [`ParamType`], fail-closed.
///
/// Already-typed values pass through; string forms are parsed
/// (`"3"` → number `3`, `"true"`/`"yes"` → `true`). `choice` only requires a
/// string here — membership in `options` is enforced by [`resolve_one`] /
/// [`resolve_params`]. Anything that does not fit is an error.
pub fn coerce(raw: &serde_json::Value, ty: ParamType) -> Result<serde_json::Value, PipelineError> {
    use serde_json::Value;
    match ty {
        ParamType::String => match raw {
            Value::String(s) => Ok(Value::String(s.clone())),
            Value::Number(n) => Ok(Value::String(n.to_string())),
            other => Err(param_err(format!("cannot coerce {other} to a string"))),
        },
        ParamType::Number => match raw {
            Value::Number(_) => Ok(raw.clone()),
            Value::String(s) => {
                let t = s.trim();
                if let Ok(i) = t.parse::<i64>() {
                    Ok(Value::Number(i.into()))
                } else if let Ok(f) = t.parse::<f64>() {
                    serde_json::Number::from_f64(f)
                        .map(Value::Number)
                        .ok_or_else(|| param_err(format!("`{s}` is not a finite number")))
                } else {
                    Err(param_err(format!("`{s}` is not a number")))
                }
            }
            other => Err(param_err(format!("cannot coerce {other} to a number"))),
        },
        ParamType::Boolean => match raw {
            Value::Bool(_) => Ok(raw.clone()),
            Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "true" | "yes" => Ok(Value::Bool(true)),
                "false" | "no" => Ok(Value::Bool(false)),
                _ => Err(param_err(format!("`{s}` is not a boolean"))),
            },
            other => Err(param_err(format!("cannot coerce {other} to a boolean"))),
        },
        // A choice is carried as its string label; the option set is enforced at
        // the resolve layer (it needs the spec, not just the type).
        ParamType::Choice => match raw {
            Value::String(s) => Ok(Value::String(s.clone())),
            other => Err(param_err(format!(
                "a choice value must be a string, got {other}"
            ))),
        },
        ParamType::File => Err(param_err("a file input takes an uploaded file, not text")),
    }
}

/// Resolve one supplied value against its spec: coerce to the declared type,
/// enforce `choice ∈ options` and `format:`, then evaluate the `validate:`
/// predicate (bound as `value`). Fail-closed on any step.
pub(crate) fn resolve_one(
    spec: &ParamSpec,
    raw: &serde_json::Value,
) -> Result<serde_json::Value, PipelineError> {
    let coerced = coerce(raw, spec.r#type)?;

    if spec.r#type == ParamType::Choice {
        let opts = spec.options.as_deref().unwrap_or(&[]);
        if let serde_json::Value::String(s) = &coerced {
            if !opts.iter().any(|o| o == s) {
                return Err(param_err(format!(
                    "`{s}` is not one of the allowed choices [{}]",
                    opts.join(", ")
                )));
            }
        }
    }

    if let Some(why) = format_problem(spec, &coerced) {
        return Err(param_err(why));
    }

    if let Some(expr) = &spec.validate {
        let ctx = serde_json::json!({ "value": coerced });
        // A non-bool / erroring predicate propagates as a hard failure.
        if !cel::eval_bool(expr, &ctx)? {
            return Err(param_err(format!("failed validation `{expr}`")));
        }
    }
    Ok(coerced)
}

/// Why the text `value` is not what `spec`'s `format:` asks for.
fn format_problem(spec: &ParamSpec, value: &serde_json::Value) -> Option<String> {
    spec.format?.problem(value.as_str()?)
}

/// The value a caller supplies for the secret input `spec`, as the bytes a
/// Step reads: out of `{"secret": "<text>"}`, or `{"secret_base64": "…"}`
/// for a `file`. A refusal never quotes what was sent.
pub fn secret_input_value(spec: &ParamSpec, raw: &serde_json::Value) -> Result<Vec<u8>, String> {
    let (key, shape) = match spec.r#type {
        ParamType::File => (
            SECRET_FILE_KEY,
            "`{\"secret_base64\": \"<the file, in base64>\"}`",
        ),
        _ => (SECRET_TEXT_KEY, "`{\"secret\": \"<text>\"}`"),
    };
    let sent = match raw.as_object() {
        Some(o) if o.len() == 1 => o.get(key).and_then(|v| v.as_str()),
        _ => None,
    }
    .ok_or_else(|| format!("a secret `{}` input takes {shape}", spec.r#type.as_str()))?;
    let value = match spec.r#type {
        ParamType::File => base64::engine::general_purpose::STANDARD
            .decode(sent)
            .map_err(|_| "the secret file is not valid base64")?,
        _ => sent.as_bytes().to_vec(),
    };
    if value.is_empty() {
        return Err("the secret is empty".into());
    }
    if value.len() > SECRET_INPUT_MAX_BYTES {
        return Err(format!(
            "the secret is {} bytes, over the {SECRET_INPUT_MAX_BYTES} a secret input takes",
            value.len()
        ));
    }
    if spec.r#type == ParamType::File {
        return Ok(value);
    }
    if sent.contains('\0') {
        return Err("the secret contains a NUL character".into());
    }
    if spec.r#type == ParamType::Number && coerce(&sent.into(), ParamType::Number).is_err() {
        return Err("the secret is not a number".into());
    }
    match spec.format.and_then(|f| f.problem(sent)) {
        Some(why) => Err(format!("the secret {why}")),
        None => Ok(value),
    }
}

/// The key a request sends a secret's text under, and a secret file's base64.
pub const SECRET_TEXT_KEY: &str = "secret";
pub const SECRET_FILE_KEY: &str = "secret_base64";

/// The secret `raw` holds as a request sends it, whatever input it is for.
pub fn sent_secret(raw: &serde_json::Value) -> Option<&serde_json::Value> {
    let sent = raw.as_object()?;
    sent.get(SECRET_TEXT_KEY)
        .or_else(|| sent.get(SECRET_FILE_KEY))
}

/// Resolve a caller's `supplied` values against an interface's declared params
/// (ADR-0043): apply defaults for absent optionals, error if a required param is
/// missing, coerce each value to its declared type, enforce `choice ∈ options`
/// and each `validate:` predicate, and reject unknown/extra params. Returns the
/// fully-typed `name → value` map.
///
/// A secret input is checked ([`secret_input_value`]) and is **not** in the
/// map: the caller takes its value from `supplied`.
///
/// All problems are aggregated into a single [`PipelineError::Validation`], one
/// line per offending parameter.
pub fn resolve_params(
    iface: &Interface,
    supplied: &BTreeMap<String, serde_json::Value>,
) -> Result<BTreeMap<String, serde_json::Value>, PipelineError> {
    let mut errors: Vec<String> = Vec::new();
    let mut resolved: BTreeMap<String, serde_json::Value> = BTreeMap::new();

    // Reject unknown/extra params up front (fail-closed — a typo must not be
    // silently dropped).
    for k in supplied.keys() {
        if !iface.inputs.iter().any(|p| &p.name == k) {
            errors.push(format!("`{k}`: unknown parameter"));
        }
    }

    for p in &iface.inputs {
        if p.is_workspace_file() {
            resolve_file_input(p, supplied.get(&p.name), &mut resolved, &mut errors);
            continue;
        }
        if p.secret {
            match supplied.get(&p.name) {
                None => errors.push(format!("`{}`: required parameter not supplied", p.name)),
                Some(raw) => {
                    if let Err(why) = secret_input_value(p, raw) {
                        errors.push(format!("`{}`: {why}", p.name));
                    }
                }
            }
            continue;
        }
        if supplied.get(&p.name).and_then(sent_secret).is_some() {
            errors.push(format!(
                "`{}`: is not a secret input and does not take a secret",
                p.name
            ));
            continue;
        }
        match supplied.get(&p.name) {
            Some(raw) => match resolve_one(p, raw) {
                Ok(v) => {
                    resolved.insert(p.name.clone(), v);
                }
                Err(e) => errors.push(format!("`{}`: {e}", p.name)),
            },
            None => {
                if let Some(def) = &p.default {
                    // A default is authored in the declared type but is coerced +
                    // checked all the same, so an ill-typed default fails loudly.
                    match resolve_one(p, def) {
                        Ok(v) => {
                            resolved.insert(p.name.clone(), v);
                        }
                        Err(e) => errors.push(format!("`{}` (default): {e}", p.name)),
                    }
                } else if p.required {
                    errors.push(format!("`{}`: required parameter not supplied", p.name));
                }
                // `!required` with no default is a spec error, caught by
                // `validate_param_specs` at compile — nothing to do here.
            }
        }
    }

    if errors.is_empty() {
        Ok(resolved)
    } else {
        Err(PipelineError::Validation(errors))
    }
}

/// The hint a file input's refusal names: how a caller gives a Run a file.
pub const FILE_INPUT_HINT: &str = "upload the file with `POST /v1/repos/{org}/{repo}/uploads`, \
     then pass `{\"upload\": \"<id>\"}`, or reuse a Run's file with \
     `{\"from_run\": \"<run id>\", \"param\": \"<input>\"}`";

/// Resolve a file input (ADR 0096 §1). The value a caller supplies is
/// an object naming the file (`{"upload": "<id>"}`); its shape is the
/// server's to check, since only the server can read an Upload. The input
/// resolves to its **text view**, the declared path ([`file_input_text`]),
/// so every reader of the resolved map (`when:`, the concurrency key,
/// render) sees the path and never the object.
fn resolve_file_input(
    p: &ParamSpec,
    raw: Option<&serde_json::Value>,
    resolved: &mut BTreeMap<String, serde_json::Value>,
    errors: &mut Vec<String>,
) {
    match raw {
        None => errors.push(format!("`{}`: required parameter not supplied", p.name)),
        Some(serde_json::Value::Object(_)) => match file_input_text(p) {
            Some(path) => {
                resolved.insert(p.name.clone(), serde_json::Value::String(path.to_owned()));
            }
            // A compiled file input always has a path (validate/file_inputs.rs).
            None => errors.push(format!("`{}`: the file input declares no `path:`", p.name)),
        },
        Some(_) => errors.push(format!(
            "`{}`: a file input takes an uploaded file, not text: {FILE_INPUT_HINT}",
            p.name
        )),
    }
}

/// A file input's text: its declared path (ADR 0096 §1). `SCARAB_PARAM_<NAME>`,
/// `${{ inputs.<name> }}`, `when:` and the concurrency key all read this,
/// never the stored filename. `None` for an input that places no file.
pub fn file_input_text(spec: &ParamSpec) -> Option<&str> {
    if !spec.is_workspace_file() {
        return None;
    }
    spec.path.as_deref()
}

/// `params` with each declared file input's value replaced by its path
/// ([`file_input_text`]). A Run stores a file input as the pinned object
/// `{filename, size, sha256}`; this is the map render and every
/// expression read. A secret input is never in it. Other values pass through
/// unchanged.
pub fn text_view(
    declared: &[ParamSpec],
    params: &BTreeMap<String, serde_json::Value>,
) -> BTreeMap<String, serde_json::Value> {
    let mut out = params.clone();
    for spec in declared {
        if spec.secret {
            out.remove(&spec.name);
            continue;
        }
        if let (Some(path), Some(v)) = (file_input_text(spec), out.get_mut(&spec.name)) {
            *v = serde_json::Value::String(path.to_owned());
        }
    }
    out
}

/// The launch parameters of a Run started with no values supplied: each
/// declared input's default, resolved as [`resolve_params`] resolves it. A
/// webhook Run takes these (flow audit 0.14.0 M4), so `inputs.<name>`
/// reads the same default on a push as on a dispatch or a cron Run. An
/// input with no default, or whose default does not resolve, is left out:
/// a Step that renders it then fails at launch, as before.
pub fn default_params(iface: &Interface) -> BTreeMap<String, serde_json::Value> {
    iface
        .inputs
        .iter()
        .filter_map(|p| {
            let def = p.default.as_ref()?;
            resolve_one(p, def).ok().map(|v| (p.name.clone(), v))
        })
        .collect()
}

/// The stringified form of a resolved param value, for a `SCARAB_PARAM_<NAME>`
/// env var (ADR-0008): a string verbatim, everything else its compact JSON.
pub fn stringify(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Compile-time structural validation of a list of declared param specs
/// (ADR-0043 §2). Pushes a diagnostic per problem onto `diagnostics`, prefixed
/// with `label` (e.g. `"interface"` or `` "library `x`" ``):
///
/// - names must be env-safe and unique;
/// - `required: true` with a `default` is nonsensical; `required: false` with no
///   `default` is rejected (optional ⇒ default mandatory, keeping params total);
/// - a `choice` needs a non-empty `options`, and any `default` must be within it;
/// - a non-choice `default` must coerce to the declared type;
/// - a `validate:` expression must parse.
pub fn validate_param_specs(specs: &[ParamSpec], label: &str, diagnostics: &mut Vec<String>) {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for p in specs {
        if !is_identifier(&p.name) {
            diagnostics.push(format!(
                "{label}: parameter `{}` is not a valid identifier (must be env-safe)",
                p.name
            ));
        }
        if !seen.insert(p.name.as_str()) {
            diagnostics.push(format!("{label}: duplicate parameter `{}`", p.name));
        }
        // A file or secret input's `required` and `default` rules have their
        // own wording (validate/file_inputs.rs, validate/secret_inputs.rs):
        // it has no default at all.
        let asked = p.secret || p.r#type == ParamType::File;
        if p.required && p.default.is_some() && !asked {
            diagnostics.push(format!(
                "{label}: parameter `{}` is `required` but also declares a `default` (remove one)",
                p.name
            ));
        }
        if !p.required && p.default.is_none() && !asked {
            diagnostics.push(format!(
                "{label}: optional parameter `{}` must declare a `default`",
                p.name
            ));
        }
        match p.r#type {
            _ if p.secret => {}
            ParamType::Choice => match p.options.as_deref() {
                None | Some([]) => diagnostics.push(format!(
                    "{label}: choice parameter `{}` must declare a non-empty `options` list",
                    p.name
                )),
                Some(opts) => {
                    if let Some(def) = &p.default {
                        match def.as_str() {
                                Some(s) if opts.iter().any(|o| o == s) => {}
                                Some(s) => diagnostics.push(format!(
                                    "{label}: parameter `{}` default `{s}` is not one of its options [{}]",
                                    p.name,
                                    opts.join(", ")
                                )),
                                None => diagnostics.push(format!(
                                    "{label}: choice parameter `{}` default must be a string",
                                    p.name
                                )),
                            }
                    }
                }
            },
            ParamType::File => {}
            _ => {
                if let Some(def) = &p.default {
                    match coerce(def, p.r#type) {
                        Err(e) => {
                            diagnostics.push(format!("{label}: parameter `{}` default {e}", p.name))
                        }
                        Ok(def) => diagnostics.extend(
                            format_problem(p, &def)
                                .map(|e| format!("{label}: parameter `{}` default {e}", p.name)),
                        ),
                    }
                }
            }
        }
        if let Some(expr) = &p.validate {
            if let Err(e) = cel::check(expr) {
                diagnostics.push(format!("{label}: parameter `{}` validate {e}", p.name));
            } else if let Some(Ok(def)) = p.default.as_ref().map(|d| coerce(d, p.r#type)) {
                // A default must pass its own `validate:`: a launch or an
                // invoke that omits the parameter would otherwise fail.
                let ctx = serde_json::json!({ "value": def });
                match cel::eval_bool(expr, &ctx) {
                    Ok(true) => {}
                    Ok(false) => diagnostics.push(format!(
                        "{label}: parameter `{}` default {def} fails its own validate `{expr}`",
                        p.name
                    )),
                    Err(e) => diagnostics.push(format!(
                        "{label}: parameter `{}` default {def}: validate {e}",
                        p.name
                    )),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn declared(inputs: serde_json::Value) -> Interface {
        serde_json::from_value(json!({ "inputs": inputs })).unwrap()
    }

    fn supplied(v: serde_json::Value) -> BTreeMap<String, serde_json::Value> {
        serde_json::from_value(v).unwrap()
    }

    /// Kills: a secret in the map every template, `SCARAB_PARAM_*` and the
    /// stored Run read from; a refusal that quotes the secret, sent in the
    /// wrong shape or to an input of another type.
    #[test]
    fn a_secret_is_checked_kept_out_of_the_parameters_and_never_quoted() {
        let i = declared(json!([
            // As a Run started on Scarab 0.35 stored it.
            { "name": "pw", "type": "secret" },
            { "name": "db", "secret": true, "format": "json" },
            { "name": "pin", "type": "number", "secret": true },
            { "name": "crt", "type": "file", "secret": true },
            "region",
        ]));
        let ok = supplied(json!({
            "pw": { "secret": "hunter2" }, "db": { "secret": "{\"a\": 1}" }, "region": "eu",
            "pin": { "secret": "0042" }, "crt": { "secret_base64": "/wAK" },
        }));
        assert_eq!(
            resolve_params(&i, &ok).unwrap(),
            supplied(json!({ "region": "eu" }))
        );
        for (name, sent) in [
            ("pw", json!("hunter2")),
            ("pw", json!({ "secret": "hunter2", "x": 1 })),
            ("pw", json!({ "secret": ["hunter2"] })),
            ("pw", json!({ "secret": "hunter2\u{0}" })),
            (
                "pw",
                json!({ "secret": "hunter2".repeat(SECRET_INPUT_MAX_BYTES) }),
            ),
            ("db", json!({ "secret": "{\"hunter2\": hunter2" })),
            ("region", json!({ "secret": "hunter2" })),
            ("region", json!({ "secret_base64": "aHVudGVyMg==" })),
            ("pin", json!({ "secret": "hunter2" })),
            ("pin", json!({ "secret_base64": "aHVudGVyMg==" })),
            ("crt", json!({ "secret": "hunter2" })),
            ("crt", json!({ "secret_base64": "hunter2!" })),
        ] {
            let mut bad = ok.clone();
            bad.insert(name.into(), sent);
            let e = resolve_params(&i, &bad).unwrap_err().to_string();
            assert!(e.contains(&format!("`{name}`")), "{e}");
            assert!(!e.contains("hunter2"), "{e}");
        }
        let e = resolve_params(&i, &supplied(json!({ "region": "eu" }))).unwrap_err();
        assert!(e.to_string().contains("`pw`: required"), "{e}");
        // What the Step gets is exactly what was sent.
        let bytes = |n: usize, name: &str| secret_input_value(&i.inputs[n], &ok[name]).unwrap();
        assert_eq!(bytes(2, "pin"), b"0042");
        assert_eq!(bytes(3, "crt"), [0xff, 0, b'\n']);
    }

    /// Kills: `format: json` that lets broken JSON reach a Step, or changes
    /// the text it checked.
    #[test]
    fn a_json_string_is_checked_and_left_as_written() {
        let i = declared(json!([{ "name": "cfg", "format": "json" }]));
        let text = "{ \"a\":  1.0 }";
        assert_eq!(
            resolve_params(&i, &supplied(json!({ "cfg": text }))).unwrap()["cfg"],
            json!(text)
        );
        let e = resolve_params(&i, &supplied(json!({ "cfg": "{\"a\": " }))).unwrap_err();
        assert!(
            e.to_string().contains("`cfg`: is not valid JSON (line 1"),
            "{e}"
        );
    }

    fn spec(name: &str, ty: ParamType) -> ParamSpec {
        ParamSpec {
            name: name.into(),
            r#type: ty,
            required: true,
            default: None,
            options: None,
            validate: None,
            description: None,
            path: None,
            max_size: None,
            format: None,
            secret: false,
        }
    }

    // --- coerce ---------------------------------------------------------------

    #[test]
    fn coerce_string_from_json_and_number() {
        assert_eq!(
            coerce(&json!("hi"), ParamType::String).unwrap(),
            json!("hi")
        );
        assert_eq!(coerce(&json!(3), ParamType::String).unwrap(), json!("3"));
        // A bool is not a string (fail-closed).
        assert!(coerce(&json!(true), ParamType::String).is_err());
    }

    #[test]
    fn coerce_number_from_typed_and_string() {
        assert_eq!(coerce(&json!(3), ParamType::Number).unwrap(), json!(3));
        assert_eq!(coerce(&json!("3"), ParamType::Number).unwrap(), json!(3));
        assert_eq!(
            coerce(&json!(" 42 "), ParamType::Number).unwrap(),
            json!(42)
        );
        assert!(coerce(&json!("3.5"), ParamType::Number)
            .unwrap()
            .is_number());
        assert!(coerce(&json!("three"), ParamType::Number).is_err());
    }

    #[test]
    fn coerce_boolean_from_typed_and_string_forms() {
        assert_eq!(
            coerce(&json!(true), ParamType::Boolean).unwrap(),
            json!(true)
        );
        assert_eq!(
            coerce(&json!("true"), ParamType::Boolean).unwrap(),
            json!(true)
        );
        assert_eq!(
            coerce(&json!("YES"), ParamType::Boolean).unwrap(),
            json!(true)
        );
        assert_eq!(
            coerce(&json!("no"), ParamType::Boolean).unwrap(),
            json!(false)
        );
        assert!(coerce(&json!("maybe"), ParamType::Boolean).is_err());
        assert!(coerce(&json!(1), ParamType::Boolean).is_err());
    }

    #[test]
    fn coerce_choice_requires_a_string() {
        assert_eq!(coerce(&json!("a"), ParamType::Choice).unwrap(), json!("a"));
        assert!(coerce(&json!(1), ParamType::Choice).is_err());
    }

    // --- resolve_params -------------------------------------------------------

    fn iface(inputs: Vec<ParamSpec>) -> Interface {
        Interface {
            inputs,
            outputs: vec![],
        }
    }

    #[test]
    fn resolve_applies_defaults_for_absent_optionals() {
        let mut replicas = spec("replicas", ParamType::Number);
        replicas.required = false;
        replicas.default = Some(json!(2));
        let i = iface(vec![spec("region", ParamType::String), replicas]);

        let supplied = BTreeMap::from([("region".to_string(), json!("us-east-1"))]);
        let out = resolve_params(&i, &supplied).unwrap();
        assert_eq!(out["region"], json!("us-east-1"));
        assert_eq!(out["replicas"], json!(2)); // default applied, typed as number
    }

    #[test]
    fn resolve_rejects_missing_required() {
        let i = iface(vec![spec("region", ParamType::String)]);
        let err = resolve_params(&i, &BTreeMap::new()).unwrap_err();
        assert!(
            err.to_string().contains("required parameter not supplied"),
            "{err}"
        );
    }

    #[test]
    fn resolve_coerces_supplied_string_to_number() {
        let i = iface(vec![spec("n", ParamType::Number)]);
        let supplied = BTreeMap::from([("n".to_string(), json!("81"))]);
        let out = resolve_params(&i, &supplied).unwrap();
        assert_eq!(out["n"], json!(81));
    }

    #[test]
    fn resolve_rejects_choice_outside_options() {
        let mut env = spec("env", ParamType::Choice);
        env.options = Some(vec!["staging".into(), "prod".into()]);
        let i = iface(vec![env]);
        let supplied = BTreeMap::from([("env".to_string(), json!("dev"))]);
        let err = resolve_params(&i, &supplied).unwrap_err();
        assert!(
            err.to_string().contains("not one of the allowed choices"),
            "{err}"
        );
    }

    #[test]
    fn resolve_enforces_validate_predicate_fail_closed() {
        let mut n = spec("n", ParamType::Number);
        n.validate = Some("value > 0".into());
        let i = iface(vec![n]);
        assert!(resolve_params(&i, &BTreeMap::from([("n".to_string(), json!("5"))])).is_ok());
        let err =
            resolve_params(&i, &BTreeMap::from([("n".to_string(), json!("-1"))])).unwrap_err();
        assert!(err.to_string().contains("failed validation"), "{err}");
    }

    #[test]
    fn resolve_rejects_unknown_param() {
        let i = iface(vec![spec("region", ParamType::String)]);
        let supplied = BTreeMap::from([
            ("region".to_string(), json!("x")),
            ("bogus".to_string(), json!("y")),
        ]);
        let err = resolve_params(&i, &supplied).unwrap_err();
        assert!(
            err.to_string().contains("`bogus`: unknown parameter"),
            "{err}"
        );
    }

    // --- validate_param_specs (§2) -------------------------------------------

    fn diags(specs: &[ParamSpec]) -> Vec<String> {
        let mut d = Vec::new();
        validate_param_specs(specs, "interface", &mut d);
        d
    }

    #[test]
    fn required_with_default_is_rejected() {
        let mut p = spec("x", ParamType::String);
        p.default = Some(json!("d"));
        assert!(diags(&[p])
            .iter()
            .any(|m| m.contains("also declares a `default`")));
    }

    #[test]
    fn optional_without_default_is_rejected() {
        let mut p = spec("x", ParamType::String);
        p.required = false;
        assert!(diags(&[p])
            .iter()
            .any(|m| m.contains("must declare a `default`")));
    }

    #[test]
    fn choice_without_options_is_rejected() {
        let d = diags(&[spec("x", ParamType::Choice)]);
        assert!(d.iter().any(|m| m.contains("non-empty `options`")), "{d:?}");
    }

    #[test]
    fn choice_default_outside_options_is_rejected() {
        let mut p = spec("x", ParamType::Choice);
        p.required = false;
        p.options = Some(vec!["a".into(), "b".into()]);
        p.default = Some(json!("c"));
        assert!(diags(&[p])
            .iter()
            .any(|m| m.contains("is not one of its options")));
    }

    #[test]
    fn duplicate_and_non_env_safe_names_are_rejected() {
        let d = diags(&[spec("ok", ParamType::String), spec("ok", ParamType::String)]);
        assert!(d.iter().any(|m| m.contains("duplicate parameter")), "{d:?}");
        let d = diags(&[spec("1bad", ParamType::String)]);
        assert!(
            d.iter().any(|m| m.contains("not a valid identifier")),
            "{d:?}"
        );
    }

    #[test]
    fn unparsable_validate_expression_is_rejected() {
        let mut p = spec("x", ParamType::Number);
        p.validate = Some("value >".into());
        assert!(diags(&[p]).iter().any(|m| m.contains("validate")));
    }

    /// A boolean input's default written as a string (`"false"`, a bare
    /// YAML `no`, which YAML 1.2 reads as a string) compiles to the boolean
    /// a launch resolves it to, so the interface the Run dialog reads
    /// serves `false`, not a string the browser reads as true (flow audit
    /// A2, bc5bfbb).
    #[test]
    fn a_boolean_default_written_as_a_string_compiles_as_a_boolean() {
        let ir = crate::compile_yaml(
            r#"
interface:
  inputs:
    - { name: quoted, type: boolean, required: false, default: "false" }
    - { name: bare_no, type: boolean, required: false, default: no }
    - { name: yes_caps, type: boolean, required: false, default: " Yes " }
    - { name: typed, type: boolean, required: false, default: true }
steps:
  - { id: s, image: busybox, command: ["true"] }
"#,
        )
        .unwrap();
        let defaults: Vec<_> = ir
            .interface
            .inputs
            .iter()
            .map(|p| (p.name.as_str(), p.default.clone()))
            .collect();
        assert_eq!(
            defaults,
            vec![
                ("quoted", Some(json!(false))),
                ("bare_no", Some(json!(false))),
                ("yes_caps", Some(json!(true))),
                ("typed", Some(json!(true))),
            ]
        );
    }

    #[test]
    fn well_formed_specs_produce_no_diagnostics() {
        let mut choice = spec("env", ParamType::Choice);
        choice.required = false;
        choice.options = Some(vec!["staging".into(), "prod".into()]);
        choice.default = Some(json!("staging"));
        let mut n = spec("n", ParamType::Number);
        n.validate = Some("value >= 0".into());
        assert!(diags(&[spec("region", ParamType::String), choice, n]).is_empty());
    }
}
