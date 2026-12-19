//! What a Step's `invoke:` names (ADR-0038, ADR-0076 §1, ADR 0097 §2): the
//! short string (`invoke: plugin:argocd-nonprod/wait-live`) or the map
//! (`invoke: { plugin: argocd-nonprod/wait-live, connections: { argocd: qa } }`),
//! and the connection a plugin gate chooses for each of its slots.

use super::exact_input_name;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;

/// The kinds of target the map form names, each the prefix of the short form.
const KINDS: [&str; 3] = ["plugin", "lib", "file"];

/// A Step's `invoke:` as written: the short string or the map (ADR 0097 §2).
/// What is wrong with the map is kept, not refused by serde, so the compiler
/// names the Step ([`problems`](Self::problems)). A compiled IR never holds
/// one: inlining sets the field to `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invoke {
    /// The value as written, serialized back unchanged.
    written: serde_json::Value,
    /// The target with its prefix (`plugin:<installation>/<gate>`), when
    /// the value names exactly one kind.
    target: Option<String>,
    /// `connections:` as written, slot to text. Empty when absent.
    connections: BTreeMap<String, String>,
    /// What is wrong with the map, each a sentence without the Step.
    problems: Vec<String>,
}

impl Invoke {
    /// The target with its prefix (`file:…`, `lib:…`, `plugin:…`) as the
    /// short form writes it; `None` when the map names no kind or two.
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    /// What is wrong with the map form: no kind or two, an unknown key, a
    /// kind that is not text, `connections:` that is not a map or stands
    /// beside `lib:` or `file:`. Each names no Step; the compiler adds it.
    pub(crate) fn problems(&self) -> &[String] {
        &self.problems
    }

    /// Each `connections:` entry, slot to the connection it chooses, or to
    /// the refusal of text that is neither a connection name nor exactly
    /// `${{ inputs.<name> }}`.
    pub(crate) fn connection_choices(&self) -> Vec<(&str, Result<ConnectionChoice, String>)> {
        self.connections
            .iter()
            .map(|(slot, text)| {
                let choice = ConnectionChoice::parse(text).ok_or_else(|| {
                    format!(
                        "`connections.{slot}` must be a connection name or exactly \
                         `${{{{ inputs.<name> }}}}`, not `{text}`"
                    )
                });
                (slot.as_str(), choice)
            })
            .collect()
    }

    fn short(text: &str) -> Self {
        Invoke {
            written: serde_json::Value::String(text.to_string()),
            target: Some(text.to_string()),
            connections: BTreeMap::new(),
            problems: Vec::new(),
        }
    }

    fn map(map: serde_json::Map<String, serde_json::Value>) -> Self {
        let mut problems = Vec::new();
        let mut kinds: Vec<(&str, &serde_json::Value)> = Vec::new();
        let mut connections = BTreeMap::new();
        let mut has_connections = false;
        for (key, value) in &map {
            if let Some(kind) = KINDS.iter().copied().find(|k| *k == key.as_str()) {
                kinds.push((kind, value));
            } else if key == "connections" {
                has_connections = true;
                match value {
                    serde_json::Value::Object(slots) => {
                        for (slot, v) in slots {
                            match v {
                                serde_json::Value::String(text) => {
                                    connections.insert(slot.clone(), text.clone());
                                }
                                // A number, a bool or null is not a name,
                                // even where its text would be one.
                                other => problems.push(format!(
                                    "`connections.{slot}` must be text: a connection name or \
                                     exactly `${{{{ inputs.<name> }}}}`, not `{other}`"
                                )),
                            }
                        }
                    }
                    _ => problems.push(
                        "`connections:` must be a map from a connection slot to a connection \
                         name"
                            .to_string(),
                    ),
                }
            } else {
                problems.push(format!(
                    "`invoke:` has an unknown key `{key}`; it takes one of `plugin:`, `lib:` or \
                     `file:`, and `connections:` beside `plugin:`"
                ));
            }
        }
        // In the order `KINDS` lists them, however the map was written.
        kinds.sort_by_key(|(kind, _)| KINDS.iter().position(|k| k == kind));
        let target = match kinds.as_slice() {
            [] => {
                problems.push(
                    "`invoke:` names no target; name one of `plugin:`, `lib:` or `file:`"
                        .to_string(),
                );
                None
            }
            [(kind, value)] => match value {
                serde_json::Value::String(rest) => {
                    if has_connections && *kind != "plugin" {
                        problems
                            .push("`connections:` is allowed only beside `plugin:`".to_string());
                    }
                    Some(format!("{kind}:{rest}"))
                }
                _ => {
                    problems.push(format!(
                        "`invoke:`'s `{kind}:` must be text: the target it names"
                    ));
                    None
                }
            },
            many => {
                let named: Vec<String> = many.iter().map(|(k, _)| format!("`{k}:`")).collect();
                problems.push(format!(
                    "`invoke:` names {}; name one of `plugin:`, `lib:` or `file:`",
                    named.join(" and ")
                ));
                None
            }
        };
        Invoke {
            written: serde_json::Value::Object(map),
            target,
            connections,
            problems,
        }
    }
}

impl Serialize for Invoke {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.written.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Invoke {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = Invoke;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(
                    "a target with its prefix (`plugin:<installation>/<gate>`, `lib:<name>`, \
                     `file:<path>`) or a map naming one of `plugin:`, `lib:` or `file:`",
                )
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Invoke, E> {
                Ok(Invoke::short(v))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Invoke, A::Error> {
                let mut map = serde_json::Map::new();
                while let Some(key) = access.next_key::<String>()? {
                    let value = access.next_value::<serde_json::Value>()?;
                    map.insert(key, value);
                }
                Ok(Invoke::map(map))
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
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
