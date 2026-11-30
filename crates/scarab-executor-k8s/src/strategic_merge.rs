//! A JSON strategic merge over a Pod, the way Kubernetes merges a patch: lists
//! merge by their key (containers by name, env by name) and other values
//! replace.

use k8s_openapi::api::core::v1::{Container, Pod, PodSpec};

/// Where in a Pod a [`strategic_merge`] is working; it decides how a list merges.
#[derive(Clone, Copy)]
pub(crate) enum MergeAt {
    /// The Pod object itself.
    Pod,
    /// The Pod's `spec`.
    PodSpec,
    /// One item of `containers`, `initContainers` or `ephemeralContainers`.
    Container,
    /// Anywhere else: every list there replaces.
    Other,
}

/// How a list field merges in [`strategic_merge`].
pub(crate) enum ListMerge {
    /// The patch's list replaces the base's (RFC-7386, and Kubernetes' default).
    Replace,
    /// Items are matched on these fields (Kubernetes' `patchMergeKey`): a match
    /// merges recursively at the given place, a new item is appended in order.
    ByKey(&'static [&'static str], MergeAt),
    /// The patch's items are appended, skipping exact duplicates.
    Union,
}

/// The merge rule for list `field` at `at`, following the `patchMergeKey`s
/// Kubernetes declares on the Pod fields a placement layer is likely to touch.
pub(crate) fn list_merge(at: MergeAt, field: &str) -> ListMerge {
    match (at, field) {
        (MergeAt::PodSpec, "containers" | "initContainers" | "ephemeralContainers") => {
            ListMerge::ByKey(&["name"], MergeAt::Container)
        }
        (MergeAt::PodSpec, "volumes" | "imagePullSecrets") => {
            ListMerge::ByKey(&["name"], MergeAt::Other)
        }
        (MergeAt::PodSpec, "hostAliases") => ListMerge::ByKey(&["ip"], MergeAt::Other),
        (MergeAt::PodSpec, "topologySpreadConstraints") => {
            ListMerge::ByKey(&["topologyKey", "whenUnsatisfiable"], MergeAt::Other)
        }
        // This differs from Kubernetes on purpose: its strategic merge replaces
        // `tolerations`. ADR-0055 §A makes the baseline's tolerations a fact
        // about the cluster that every step Pod keeps (a pool's taint), so a
        // profile that tolerates one more taint adds to them instead of
        // dropping them.
        (MergeAt::PodSpec, "tolerations") => ListMerge::Union,
        (MergeAt::Container, "env") => ListMerge::ByKey(&["name"], MergeAt::Other),
        (MergeAt::Container, "volumeMounts") => ListMerge::ByKey(&["mountPath"], MergeAt::Other),
        (MergeAt::Container, "ports") => ListMerge::ByKey(&["containerPort"], MergeAt::Other),
        (MergeAt::Container, "volumeDevices") => ListMerge::ByKey(&["devicePath"], MergeAt::Other),
        _ => ListMerge::Replace,
    }
}

/// A Kubernetes-style strategic merge of `patch` onto `base`, a Pod's JSON
/// (ADR-0055 §D). Objects merge recursively and a `null` in the patch deletes
/// the key, as in an RFC-7386 merge patch. Lists follow [`list_merge`]: the
/// Pod's keyed lists merge item by item, `tolerations` is a union, and every
/// other list (affinity terms among them) replaces, as Kubernetes does. A scalar
/// replaces. The `$patch` directives are not supported.
pub(crate) fn strategic_merge(
    base: &mut serde_json::Value,
    patch: &serde_json::Value,
    at: MergeAt,
) {
    use serde_json::Value;
    let Value::Object(patch) = patch else {
        *base = patch.clone();
        return;
    };
    if !base.is_object() {
        *base = Value::Object(serde_json::Map::new());
    }
    let Value::Object(base) = base else {
        return;
    };
    for (field, value) in patch {
        if value.is_null() {
            base.remove(field);
            continue;
        }
        let rule = list_merge(at, field);
        let slot = base.entry(field.clone()).or_insert(Value::Null);
        if slot.is_null() && value.is_array() && !matches!(rule, ListMerge::Replace) {
            *slot = Value::Array(Vec::new());
        }
        match (rule, slot, value) {
            (ListMerge::ByKey(keys, item_at), Value::Array(items), Value::Array(patch_items)) => {
                merge_keyed_list(items, patch_items, keys, item_at);
            }
            (ListMerge::Union, Value::Array(items), Value::Array(patch_items)) => {
                for item in patch_items {
                    if !item.is_null() && !items.contains(item) {
                        items.push(item.clone());
                    }
                }
            }
            (_, slot, value) => {
                let child = match (at, field.as_str()) {
                    (MergeAt::Pod, "spec") => MergeAt::PodSpec,
                    _ => MergeAt::Other,
                };
                strategic_merge(slot, value, child);
            }
        }
    }
}

/// Merge `patch` into the keyed list `items`: an item whose `keys` all equal an
/// existing item's merges into it; any other item is appended in order.
fn merge_keyed_list(
    items: &mut Vec<serde_json::Value>,
    patch: &[serde_json::Value],
    keys: &[&str],
    item_at: MergeAt,
) {
    for item in patch.iter().filter(|i| !i.is_null()) {
        let key: Option<Vec<&serde_json::Value>> = keys
            .iter()
            .map(|k| item.get(*k).filter(|v| !v.is_null()))
            .collect();
        let existing = key.and_then(|key| {
            items
                .iter()
                .position(|it| keys.iter().zip(&key).all(|(k, v)| it.get(*k) == Some(*v)))
        });
        match existing {
            Some(i) => strategic_merge(&mut items[i], item, item_at),
            None => {
                let mut added = serde_json::Value::Null;
                strategic_merge(&mut added, item, item_at);
                items.push(added);
            }
        }
    }
}
