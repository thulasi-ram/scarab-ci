//! The placement profiles a Step names, and the operator's placement and
//! retention profile registries.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// A Step's `placement_profiles` (ADR-0055): the [`PlacementProfile`] names
/// it runs on. Written as a list on any Step. An invoke step may instead
/// write a map from a Step id of the library it invokes to that Step's list
/// (`{ image: [arm64], push: [ecr-push] }`), so each library Step gets its
/// own profiles; inlining resolves the map, and a compiled Step always holds
/// a list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlacementProfiles {
    /// The same profiles for the Step, or for every Step an invoke inlines.
    List(Vec<String>),
    /// An invoke step's profiles per library Step id.
    PerStep(BTreeMap<String, Vec<String>>),
}

impl Default for PlacementProfiles {
    fn default() -> Self {
        PlacementProfiles::List(Vec::new())
    }
}

impl From<Vec<String>> for PlacementProfiles {
    fn from(list: Vec<String>) -> Self {
        PlacementProfiles::List(list)
    }
}

impl PlacementProfiles {
    /// No profile is named, in either form.
    pub fn is_empty(&self) -> bool {
        match self {
            PlacementProfiles::List(l) => l.is_empty(),
            PlacementProfiles::PerStep(m) => m.is_empty(),
        }
    }

    /// The list a Step runs on. A map (which only an invoke step holds
    /// before inlining) names no profile for the invoke step itself.
    pub fn as_list(&self) -> &[String] {
        match self {
            PlacementProfiles::List(l) => l,
            PlacementProfiles::PerStep(_) => &[],
        }
    }

    /// The list a compiled Step runs on. Inlining resolves every map, so a
    /// map here means a Step was not compiled; the caller refuses it rather
    /// than run the Step on no profile.
    pub fn compiled(&self) -> Result<&[String], String> {
        match self {
            PlacementProfiles::List(l) => Ok(l),
            PlacementProfiles::PerStep(_) => Err(
                "`placement_profiles` is still a map from step id, which only an invoke step \
                 may hold before it is inlined"
                    .to_string(),
            ),
        }
    }

    /// Every profile name written, in either form.
    pub fn names(&self) -> impl Iterator<Item = &String> {
        let (list, map) = match self {
            PlacementProfiles::List(l) => (Some(l), None),
            PlacementProfiles::PerStep(m) => (None, Some(m)),
        };
        list.into_iter()
            .flatten()
            .chain(map.into_iter().flat_map(|m| m.values().flatten()))
    }

    /// The profiles an invoke step gives the library Step `lib_step` (its
    /// id in the library, or a nested invoke's inlined `<id>/…`): the whole
    /// list, or the map's entry for the Step's id in the library.
    pub(crate) fn for_library_step(&self, lib_step: &str) -> &[String] {
        match self {
            PlacementProfiles::List(l) => l,
            PlacementProfiles::PerStep(m) => {
                // The id as the library writes it, first hit wins: the id
                // whole (a Step id may hold `[`); its first part, before a
                // nested invoke's `/` outside a matrix coordinate's `[…]`;
                // that part before its first `[`.
                let first = first_id_segment(lib_step);
                let bare = first.split('[').next().unwrap_or(first);
                [lib_step, first, bare]
                    .into_iter()
                    .find_map(|id| m.get(id))
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            }
        }
    }
}

impl PartialEq<Vec<String>> for PlacementProfiles {
    fn eq(&self, other: &Vec<String>) -> bool {
        matches!(self, PlacementProfiles::List(l) if l == other)
    }
}

impl PartialEq<Vec<&str>> for PlacementProfiles {
    fn eq(&self, other: &Vec<&str>) -> bool {
        matches!(self, PlacementProfiles::List(l) if l == other)
    }
}

impl Serialize for PlacementProfiles {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PlacementProfiles::List(l) => l.serialize(serializer),
            PlacementProfiles::PerStep(m) => m.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for PlacementProfiles {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        /// Dispatched on the shape, so an error names what was wrong inside
        /// the list or the map.
        struct FormVisitor;
        impl<'de> serde::de::Visitor<'de> for FormVisitor {
            type Value = PlacementProfiles;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "a list of placement profile names, or (on an invoke step) a map from a \
                     library step id to such a list",
                )
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> Result<PlacementProfiles, A::Error> {
                Vec::<String>::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(PlacementProfiles::List)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<PlacementProfiles, A::Error> {
                // An empty map names nothing, as an empty list does, and is
                // read as one so it serializes back to the same value.
                BTreeMap::<String, Vec<String>>::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )
                .map(|m| {
                    if m.is_empty() {
                        PlacementProfiles::default()
                    } else {
                        PlacementProfiles::PerStep(m)
                    }
                })
            }
        }
        deserializer.deserialize_any(FormVisitor)
    }
}

/// A **PlacementProfile** (ADR-0055): an operator-owned, cluster-scoped named
/// bundle mapping a `name` → concrete Kubernetes placement (nodeSelector /
/// tolerations / runtimeClass / annotations — an *opaque overlay*). It lives in
/// Scarab operator config, **not** in a pipeline; a step references it *by name*
/// via [`StepSpec::placement_profiles`](super::StepSpec::placement_profiles). Kept here as the authoring-side shape so
/// the executor and config layers share one definition.
///
/// It is *where a step lands* — not an `Environment` (deploy governance) and not
/// a `Run` (a pipeline instance). One profile in the registry may be `default`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacementProfile {
    /// The name a step references in `placement_profiles`.
    pub name: String,
    /// Marks the profile applied when a step names none. At most one per registry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// The concrete k8s placement this profile contributes — merged onto the Pod.
    /// An opaque JSON **Pod** fragment (`{"spec": {...}}`, not a bare pod-spec),
    /// so an admin can bake any static placement fact in without a Scarab schema
    /// change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub k8s: Option<serde_json::Value>,
    /// The profile carries a registry credential (a ServiceAccount with a
    /// push role, an init container that logs in): the executor applies it
    /// only to a Step with `registry_auth` whose credential the launch
    /// resolved (a trusted library, not a fork). Named on any other Step it
    /// fails the launch; on a `registry_auth` Step that gets no credential
    /// it is left out. An author names profiles, so this, not a Policy, is
    /// what keeps a push credential off a Step that runs repository code.
    /// It cannot be the `default` profile. Absent: `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub registry_auth_only: bool,
    /// Only a Step with a privileged grant runs on this profile:
    /// `privileged`, or a capability beyond Docker's default set. Such a
    /// Step runs on no other profile, and any other Step that names this one
    /// is refused. The operator says with it that the nodes this profile
    /// chooses run only such Steps, or that its runtimeClass gives each Pod a
    /// VM; Scarab does not look at the nodes. Merged after the Step's other
    /// profiles. It cannot be `default` or `registry_auth_only`. Absent:
    /// `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub privileged_only: bool,
    /// Whether a Step of a Run that builds fork code may name this profile.
    /// Absent: it may when there is no `only_for` and every field of `k8s` is
    /// one the server lists as doing no more than choose nodes and the like;
    /// any other field (a ServiceAccount, a Secret, a `securityContext`, a
    /// label, a key it does not know) closes the profile to forks. `false` on
    /// the `default` profile is refused: a fork's Step that names none gets
    /// that one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_fork_code: Option<bool>,
    /// The Orgs and Projects whose Steps may run on this profile. Absent:
    /// every one. It closes the profile to fork code, also in a Project it
    /// lists, unless `allow_fork_code` is `true`. It cannot be on the
    /// `default` profile.
    #[serde(
        default,
        deserialize_with = "only_for_with_a_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub only_for: Option<ProfileOnlyFor>,
}

/// Which Runs a [`PlacementProfile`] is open to, by the names the forge gives
/// their repository: a Run of a repository in one of `orgs`, or of one in
/// `projects`. The server decides with it in one place, `placement/only_for.rs`
/// of the k8s executor, which also checks the names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileOnlyFor {
    /// Org names: every Project of each.
    #[serde(
        default,
        deserialize_with = "names_with_a_value",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub orgs: Vec<String>,
    /// Projects, each as `org/name`.
    #[serde(
        default,
        deserialize_with = "names_with_a_value",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub projects: Vec<String>,
}

/// `only_for:` with nothing under it is an error: read as an absent key, it
/// would open the profile to everyone.
fn only_for_with_a_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ProfileOnlyFor>, D::Error> {
    match Option::<ProfileOnlyFor>::deserialize(deserializer)? {
        Some(only_for) => Ok(Some(only_for)),
        None => Err(serde::de::Error::custom(
            "`only_for` has no value; list `orgs` or `projects` under it, or remove the key to \
             open the profile to every Project",
        )),
    }
}

/// `orgs:` or `projects:` with nothing under it is an error too.
fn names_with_a_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    Option::<Vec<String>>::deserialize(deserializer)?.ok_or_else(|| {
        serde::de::Error::custom("a list in `only_for` has no value; add a name or remove the key")
    })
}

/// A **RetentionProfile** (ADR-0065 s2, git-bug 82c5775): an operator-owned,
/// cluster-scoped named bundle of per-class retention TTLs. The exact
/// [`PlacementProfile`] pattern: it lives in Scarab operator config
/// (`SCARAB_RETENTION_CONFIG_FILE`), **not** in a pipeline; a Pipeline may
/// *name* one via the top-level `retention_profile:` key but never defines
/// values — where the infrastructure is expensive, the system pays, not the author
/// (ADR-0061's governing principle).
///
/// **TTL-only** (2026-08-26 narrowing of ADR-0065's bundle): the warm space
/// budget, Cache-eligible directories and drop-and-re-derive thresholds are
/// deliberately NOT parsed — nothing consumes them yet, and an inert knob is
/// a silent lie. Each TTL is optional: an absent field falls back to the
/// operator's flat env default for that class (`SCARAB_RETENTION_*_DAYS`).
/// `pack_ttl_days` and `workspace_ttl_days` drive committed-fence expiry and
/// its reachability floor today; `log_ttl_days`/`artifact_ttl_days` are the
/// same classes the retention sweeper prunes, adopted there in a follow-up.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionProfile {
    /// The name a pipeline references in `retention_profile:`.
    pub name: String,
    /// Marks the profile applied when a run names none. At most one per registry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// How long a terminal run's Depot packs are kept, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_ttl_days: Option<u32>,
    /// How long a terminal run's logs are kept, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_ttl_days: Option<u32>,
    /// How long a terminal run's artifacts are kept, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ttl_days: Option<u32>,
    /// How long a terminal run's workspace CAS stays reachable, in days.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_ttl_days: Option<u32>,
}

/// What every operator profile registry entry answers — the shared machinery
/// ADR-0065 called for once a second profile type existed: lookup by name,
/// the at-most-one `default`, and registry validation live HERE rather than
/// being copy-pasted per profile kind.
pub trait NamedProfile {
    /// The name a pipeline/step references.
    fn profile_name(&self) -> &str;
    /// Whether this entry is the registry's default.
    fn is_default(&self) -> bool;
}

impl NamedProfile for PlacementProfile {
    fn profile_name(&self) -> &str {
        &self.name
    }
    fn is_default(&self) -> bool {
        self.default
    }
}

impl NamedProfile for RetentionProfile {
    fn profile_name(&self) -> &str {
        &self.name
    }
    fn is_default(&self) -> bool {
        self.default
    }
}

/// Look one profile up by name.
pub fn profile_named<'a, P: NamedProfile>(registry: &'a [P], name: &str) -> Option<&'a P> {
    registry.iter().find(|p| p.profile_name() == name)
}

/// The registry's `default`-flagged profile, if any.
pub fn default_profile<P: NamedProfile>(registry: &[P]) -> Option<&P> {
    registry.iter().find(|p| p.is_default())
}

/// Validate an operator profile registry: non-empty, unique names and at most
/// one `default`. `kind` names the registry in the message (a boot-failure
/// message must say WHICH gitops file to fix).
pub fn validate_profile_registry<P: NamedProfile>(
    registry: &[P],
    kind: &str,
) -> Result<(), String> {
    let mut names = BTreeSet::new();
    let mut defaults = 0usize;
    for p in registry {
        if p.profile_name().trim().is_empty() {
            return Err(format!("{kind} registry contains an empty profile name"));
        }
        if !names.insert(p.profile_name()) {
            return Err(format!(
                "{kind} registry names `{}` more than once",
                p.profile_name()
            ));
        }
        if p.is_default() {
            defaults += 1;
        }
    }
    if defaults > 1 {
        return Err(format!(
            "{kind} registry marks {defaults} profiles as `default` — at most one"
        ));
    }
    Ok(())
}

/// `id` up to its first `/` outside a matrix leg's `[…]`: the outermost
/// part of an inlined Step's id (`inner[k=a/b]` of `inner[k=a/b]/build`).
fn first_id_segment(id: &str) -> &str {
    let mut depth = 0usize;
    for (i, c) in id.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => return &id[..i],
            _ => {}
        }
    }
    id
}
