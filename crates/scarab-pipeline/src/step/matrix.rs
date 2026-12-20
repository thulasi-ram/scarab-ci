//! A Step's build matrix and its dimensions.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A build matrix that fans a single spec into many concrete steps. Expanded to
/// the cartesian product of its `dimensions` at submit time (ADR-0023), minus
/// any combination for which an `exclude` CEL predicate holds. Predicates are
/// evaluated against the combination's own coordinate (each dimension bound as a
/// variable), so expansion stays fully static. In a library, a dimension may
/// be written as `"${{ inputs.<name> }}"` instead of a list
/// ([`MatrixDimension::Input`]): its values are that input's, known when the
/// library is inlined, before the matrix expands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Matrix {
    pub dimensions: BTreeMap<String, MatrixDimension>,
    /// CEL predicates over the dimension variables; a combination is dropped if
    /// any predicate is true (e.g. `os == 'windows' && arch == 'arm64'`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    /// The placement profiles of single instances, from the coordinate keys
    /// of the invoke step that inlined this library Step
    /// (`"build[arch=linux/arm64]": [arm64]`). Written only by the compiler
    /// and applied when the matrix expands, so every compiled Step holds a
    /// plain list. Never read from or written to a file.
    #[serde(skip)]
    pub(crate) placement: Vec<CoordinatePlacement>,
}

/// One coordinate key of an invoke step's per-Step `placement_profiles`
/// map, checked at inlining: the instances it places and their profiles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CoordinatePlacement {
    /// The key as written, for diagnostics.
    pub(crate) key: String,
    /// The dimension values an instance must have to be placed by it.
    pub(crate) coordinate: BTreeMap<String, String>,
    pub(crate) profiles: Vec<String>,
}

/// The values of one matrix dimension: a list, or, in a library only,
/// exactly `${{ inputs.<name> }}`, which the compiler replaces with the
/// values of that input when the library is inlined (the caller's literal
/// `with:` value or the input's default, split on commas and whitespace).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatrixDimension {
    /// The dimension's values, in order.
    Values(Vec<String>),
    /// The text written in place of a list. Resolved at inlining when it is
    /// `${{ inputs.<name> }}` in a library; refused anywhere else.
    Input(String),
}

impl MatrixDimension {
    /// The values, once the dimension is a list.
    pub fn values(&self) -> Option<&[String]> {
        match self {
            MatrixDimension::Values(v) => Some(v),
            MatrixDimension::Input(_) => None,
        }
    }
}

impl From<Vec<String>> for MatrixDimension {
    fn from(values: Vec<String>) -> Self {
        MatrixDimension::Values(values)
    }
}

impl Serialize for MatrixDimension {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            MatrixDimension::Values(v) => v.serialize(serializer),
            MatrixDimension::Input(t) => t.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for MatrixDimension {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = MatrixDimension;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "a list of matrix values, or (in a library) `${{ inputs.<name> }}` to take \
                     them from an input",
                )
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<MatrixDimension, A::Error> {
                Vec::<String>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(MatrixDimension::Values)
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<MatrixDimension, E> {
                Ok(MatrixDimension::Input(v.to_string()))
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
}
