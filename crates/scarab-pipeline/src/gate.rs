//! A gate Step's `gate:` (ADR-0091): its kind and the settings that kind
//! takes, written as the kind alone or as a map.

use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// A gate Step's `gate:` (ADR-0091 §1): the gate's kind, and the settings
/// that kind takes. Written as the kind alone (`gate: manual`) or as a map
/// (`gate: { kind: timer, after: 600 }`), whose unknown keys are refused.
/// Stored the same way: the kind alone when no setting is set. Which setting
/// a kind takes is [`validate`](crate::validate)'s to check. The map form's
/// serde is `GateMap`'s; the impls below add the short form.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Gate {
    /// `manual`, `timer`, `external` or `plugin`. Unset only on an `invoke:
    /// plugin:…` Step: its plugin sets it, and it compiles to `plugin`.
    pub kind: Option<String>,
    /// `timer` only, required there: seconds to wait, from when its `needs`
    /// finished, before the gate releases itself (ADR-0008).
    pub after: Option<u32>,
    /// Opt-in expiry (ADR-0047), in seconds: the gate (and the Run) fails if
    /// still unreleased this long after its `needs` finished, on its own
    /// clock. Unset, it may wait forever; a plugin gate must set it.
    pub expires_after: Option<u32>,
    /// `manual` only (ADR-0091 §2): a CEL condition decided once when the
    /// gate is reached. Only `true` approves it (**approved by
    /// condition**); anything else leaves it waiting for a person.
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

/// `gate:` as a map: the keys it takes.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GateMap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_after: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    approve_when: Option<String>,
}

impl Serialize for Gate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Gate {
            kind,
            after,
            expires_after,
            approve_when,
        } = self.clone();
        match (kind, after, expires_after, approve_when) {
            (Some(kind), None, None, None) => serializer.serialize_str(&kind),
            (kind, after, expires_after, approve_when) => GateMap {
                kind,
                after,
                expires_after,
                approve_when,
            }
            .serialize(serializer),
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
                let GateMap {
                    kind,
                    after,
                    expires_after,
                    approve_when,
                } = GateMap::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(Gate {
                    kind,
                    after,
                    expires_after,
                    approve_when,
                })
            }
        }
        deserializer.deserialize_any(GateVisitor)
    }
}
