//! What a snapshot prints of each API object, field by field.
//!
//! A [`Shape`] names every field of one object of the API: the ones printed,
//! in their order, and the ones left out. A field in neither list (a newer
//! server's) is reported by name and never printed, so a snapshot does not
//! read as complete when it is not, and a value nobody looked at does not
//! reach it. The test at the end compares the shapes with `openapi.json`.

use std::collections::BTreeSet;

use serde::ser::{SerializeMap, SerializeSeq};
use serde::{Serialize, Serializer};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::security::is_invisible;

/// One value of the snapshot. A map keeps the order it was built in.
#[derive(Debug, Clone)]
pub enum Node {
    Json(Value),
    Map(Vec<(String, Node)>),
    List(Vec<Node>),
}

impl Serialize for Node {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Node::Json(v) => v.serialize(s),
            Node::Map(fields) => {
                let mut map = s.serialize_map(Some(fields.len()))?;
                for (k, v) in fields {
                    map.serialize_entry(k, v)?;
                }
                map.end()
            }
            Node::List(items) => {
                let mut seq = s.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(item)?;
                }
                seq.end()
            }
        }
    }
}

impl Node {
    pub fn text(s: impl Into<String>) -> Self {
        Node::Json(Value::String(s.into()))
    }

    /// `items` in an order that does not depend on the server's.
    pub fn sorted(mut items: Vec<Node>) -> Self {
        items.sort_by_cached_key(|n| serde_json::to_string(n).unwrap_or_default());
        Node::List(items)
    }

    pub fn is_empty_list(&self) -> bool {
        matches!(self, Node::List(items) if items.is_empty())
    }

    /// The YAML of this node, with each character a reader cannot see, or
    /// that reorders the text around it, as an escape in a double-quoted
    /// string (`"\u202E"`). It reads back as the same node.
    ///
    /// The YAML writer escapes only control characters, so each such
    /// character goes to it as a mark that starts with one (U+0001), and the
    /// mark becomes the escape afterwards. The number in the mark is one that
    /// no text of the node holds.
    pub fn to_yaml(&self) -> Result<String, String> {
        let json = serde_json::to_value(self).map_err(|e| e.to_string())?;
        let texts = json.to_string();
        let mut n = 0u32;
        let written = loop {
            let written = format!("\\x01{n}_");
            if !texts.contains(&written) {
                break written;
            }
            n += 1;
        };
        let marked = self.map_text(&|text| {
            let mut out = String::with_capacity(text.len());
            for c in text.chars() {
                if needs_an_escape(c) {
                    out.push_str(&format!("\u{1}{n}_{:X}_", u32::from(c)));
                } else {
                    out.push(c);
                }
            }
            out
        });
        let marked = scarab_yaml::to_string(&marked)?;
        let mut parts = marked.split(&written);
        let mut out = parts.next().unwrap_or_default().to_string();
        for part in parts {
            let (code, rest) = part.split_once('_').ok_or("a mark without its end")?;
            if code.len() <= 4 {
                out.push_str(&format!("\\u{code:0>4}"));
            } else {
                out.push_str(&format!("\\U{code:0>8}"));
            }
            out.push_str(rest);
        }
        match scarab_yaml::from_str::<Value>(&out) {
            Ok(read) if read == json => Ok(out),
            Ok(_) => Err("the value does not read back as written in YAML".into()),
            Err(e) => Err(format!("the value does not read back in YAML: {e}")),
        }
    }

    /// This node with `f` applied to every text, the keys included.
    fn map_text(&self, f: &dyn Fn(&str) -> String) -> Node {
        fn value(v: &Value, f: &dyn Fn(&str) -> String) -> Value {
            match v {
                Value::String(s) => Value::String(f(s)),
                Value::Array(items) => items.iter().map(|v| value(v, f)).collect(),
                Value::Object(o) => o.iter().map(|(k, v)| (f(k), value(v, f))).collect(),
                v => v.clone(),
            }
        }
        match self {
            Node::Json(v) => Node::Json(value(v, f)),
            Node::Map(fields) => {
                Node::Map(fields.iter().map(|(k, v)| (f(k), v.map_text(f))).collect())
            }
            Node::List(items) => Node::List(items.iter().map(|v| v.map_text(f)).collect()),
        }
    }
}

/// Whether [`Node::to_yaml`] escapes `c` itself: what a reader cannot see or
/// tell from a space, and U+FFFE and U+FFFF, which YAML does not allow raw.
/// The YAML writer escapes the ASCII controls; U+0001 starts a mark.
fn needs_an_escape(c: char) -> bool {
    matches!(c, '\u{1}' | '\u{FFFE}' | '\u{FFFF}')
        || (!c.is_ascii() && (is_invisible(c) || c.is_whitespace()))
}

/// In place of a value the snapshot does not print.
fn withheld() -> Node {
    Node::Map(vec![("withheld".into(), Node::Json(Value::Bool(true)))])
}

/// How a field is printed.
#[derive(Debug, Clone, Copy)]
pub enum As {
    /// A string, number or boolean, or a list of them in its order.
    Plain,
    /// A list of strings whose order has no meaning.
    Sorted,
    One(&'static Shape),
    /// A list of objects whose order has no meaning.
    Each(&'static Shape),
    /// A Policy: printed whole.
    Policy,
    /// An object of an admin's own values, which nothing checks for a
    /// secret: the keys, and the values only when `values` allows it.
    Keys(FreeForm),
    /// Text an admin wrote, which nothing checks for a secret.
    Text,
    /// A URL, or a library's source: withheld when it holds a user, a query
    /// or a fragment.
    Url,
    /// An address an admin wrote: as [`Url`](Self::Url), and its path, which
    /// may be a token (a chat webhook's is), only with the other free text.
    BaseUrl,
    /// Certificates: their SHA-256.
    Sha256,
    /// `true` when the field is set.
    IsSet,
}

/// Which flag prints a free-form value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeForm {
    PluginConfig,
    Other,
}

#[derive(Debug)]
pub struct Shape {
    /// The object's name in `openapi.json`.
    pub dto: &'static str,
    /// The fields printed: the API's name, the snapshot's, and how.
    pub print: &'static [(&'static str, &'static str, As)],
    /// The fields left out.
    pub leave: &'static [&'static str],
}

/// Turns API objects into [`Node`]s, and notes the fields no shape names.
#[derive(Debug, Default)]
pub struct Printer {
    pub plugin_config: bool,
    pub free_form: bool,
    /// `<object>.<field>` of each field no shape names, since the last
    /// [`take_unknown`](Self::take_unknown).
    unknown: BTreeSet<String>,
}

impl Printer {
    pub fn new(plugin_config: bool, free_form: bool) -> Self {
        Self {
            plugin_config,
            free_form,
            unknown: BTreeSet::new(),
        }
    }

    pub fn take_unknown(&mut self) -> BTreeSet<String> {
        std::mem::take(&mut self.unknown)
    }

    pub fn note_unknown(&mut self, what: String) {
        self.unknown.insert(what);
    }

    /// The fields of `value` that `shape` prints. A field that is absent or
    /// `null` is not set, and is left out.
    pub fn object(&mut self, shape: &Shape, value: &Value) -> Node {
        let Some(fields) = value.as_object() else {
            self.note_unknown(format!("{} is not an object", shape.dto));
            return withheld();
        };
        for name in fields.keys() {
            if !shape.print.iter().any(|(f, ..)| f == name) && !shape.leave.contains(&name.as_str())
            {
                self.note_unknown(format!("{}.{name}", shape.dto));
            }
        }
        let mut out = Vec::new();
        for (field, printed, how) in shape.print {
            let Some(v) = fields.get(*field).filter(|v| !v.is_null()) else {
                continue;
            };
            match self.field(*how, v) {
                Some(node) => out.push((printed.to_string(), node)),
                None => self.note_unknown(format!("{}.{field}", shape.dto)),
            }
        }
        Node::Map(out)
    }

    pub fn each(&mut self, shape: &Shape, values: &Value) -> Node {
        let items = values.as_array().cloned().unwrap_or_default();
        Node::sorted(items.iter().map(|v| self.object(shape, v)).collect())
    }

    /// `None` when `v` is not of the kind `how` prints.
    fn field(&mut self, how: As, v: &Value) -> Option<Node> {
        let scalar = |v: &Value| !v.is_object() && !v.is_array();
        Some(match how {
            As::Plain => match v {
                Value::Array(items) if items.iter().all(scalar) => Node::Json(v.clone()),
                _ if scalar(v) => Node::Json(v.clone()),
                _ => return None,
            },
            As::Sorted => {
                let mut items: Vec<&str> = v
                    .as_array()?
                    .iter()
                    .map(Value::as_str)
                    .collect::<Option<_>>()?;
                items.sort_unstable();
                Node::List(items.into_iter().map(Node::text).collect())
            }
            As::One(shape) => v.is_object().then(|| self.object(shape, v))?,
            As::Each(shape) => v.is_array().then(|| self.each(shape, v))?,
            As::Policy => v.is_object().then(|| Node::Json(v.clone()))?,
            As::Keys(kind) => {
                let shown = match kind {
                    FreeForm::PluginConfig => self.plugin_config,
                    FreeForm::Other => self.free_form,
                };
                let mut keys: Vec<(&String, &Value)> = v.as_object()?.iter().collect();
                keys.sort_unstable_by_key(|(k, _)| *k);
                Node::Map(
                    keys.into_iter()
                        .map(|(k, v)| {
                            let v = if shown {
                                Node::Json(v.clone())
                            } else {
                                withheld()
                            };
                            (k.clone(), v)
                        })
                        .collect(),
                )
            }
            As::Text => match v.as_str()? {
                "" => Node::text(""),
                _ if !self.free_form => withheld(),
                text => Node::text(text),
            },
            As::Url => match v.as_str()? {
                url if carries_more_than_an_address(url) => withheld(),
                url => Node::text(url),
            },
            As::BaseUrl => match v.as_str()? {
                url if carries_more_than_an_address(url) => withheld(),
                url => match origin_before_a_path(url).filter(|_| !self.free_form) {
                    Some(origin) => Node::Map(vec![
                        ("origin".into(), Node::text(origin)),
                        ("withheld".into(), Node::Json(Value::Bool(true))),
                    ]),
                    None => Node::text(url),
                },
            },
            As::Sha256 => {
                let digest = Sha256::digest(v.as_str()?.as_bytes());
                let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                Node::text(format!("sha256:{hex}"))
            }
            As::IsSet => Node::Json(Value::Bool(true)),
        })
    }
}

/// Whether `url` holds a user, a query or a fragment, any of which may be a
/// credential. A library source ends in `@<commit>`, which is none of them.
fn carries_more_than_an_address(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or_default();
    host.contains('@') || url.contains(['?', '#'])
}

/// The scheme and host of `url`, when a path follows them.
fn origin_before_a_path(url: &str) -> Option<&str> {
    let host = url.find("://").map_or(0, |at| at + 3);
    let path = host + url[host..].find('/')?;
    (path + 1 < url.len()).then(|| &url[..path])
}

const APPROVER: Shape = Shape {
    dto: "ApproverDto",
    print: &[
        ("kind", "kind", As::Plain),
        ("name", "name", As::Plain),
        ("id", "id", As::Plain),
    ],
    leave: &["not_signed_in", "people", "problem", "read_at", "size"],
};

pub const ENVIRONMENT: Shape = Shape {
    dto: "OrgEnvironmentDto",
    print: &[
        ("name", "name", As::Plain),
        ("id", "id", As::Plain),
        ("display_name", "display_name", As::Plain),
        ("description", "description", As::Text),
        ("eligibility", "eligibility", As::One(&ELIGIBILITY)),
        ("approver_details", "approvers", As::Each(&APPROVER)),
        ("protection", "protection", As::One(&PROTECTION)),
        ("managed_by_chart", "managed_by_chart", As::IsSet),
    ],
    leave: &["org", "created_at", "updated_at", "updated_by"],
};

const ELIGIBILITY: Shape = Shape {
    dto: "EnvironmentEligibilityDto",
    print: &[
        ("all_projects", "all_projects", As::Plain),
        ("projects", "projects", As::Sorted),
    ],
    leave: &[],
};

const PROTECTION: Shape = Shape {
    dto: "EnvironmentProtectionRulesDto",
    print: &[
        ("allowed_refs", "allowed_refs", As::Sorted),
        ("wait_timer_s", "wait_timer_s", As::Plain),
        ("require_reason", "require_reason", As::Plain),
        ("approval_gate", "approval_gate", As::One(&APPROVAL_GATE)),
    ],
    // Printed from `approver_details`, with names.
    leave: &["approvers"],
};

const APPROVAL_GATE: Shape = Shape {
    dto: "ApprovalGateRulesDto",
    print: &[
        ("missing_gate_mode", "missing_gate_mode", As::Plain),
        ("required_approvals", "required_approvals", As::Plain),
        ("max_approval_age_s", "max_approval_age_s", As::Plain),
        ("added_gate_expiry_s", "added_gate_expiry_s", As::Plain),
        ("replace_waiting_runs", "replace_waiting_runs", As::Plain),
        ("self_approval", "self_approval", As::Plain),
        ("unknown_starter", "unknown_starter", As::Plain),
    ],
    leave: &[],
};

pub const ENVIRONMENT_PROJECT: Shape = Shape {
    dto: "EnvironmentProjectDto",
    print: &[
        ("project", "project", As::Plain),
        ("approver_details", "approvers", As::Each(&APPROVER)),
        ("overlay", "overlay", As::One(&OVERLAY)),
        (
            "privilege_grant",
            "privilege_grant",
            As::One(&PRIVILEGE_GRANT),
        ),
    ],
    leave: &["eligible", "privilege_grant_etag"],
};

const OVERLAY: Shape = Shape {
    dto: "EnvironmentProjectOverlayDto",
    print: &[
        ("allowed_refs", "allowed_refs", As::Sorted),
        ("wait_timer_s", "wait_timer_s", As::Plain),
        ("require_reason", "require_reason", As::Plain),
    ],
    leave: &["approvers"],
};

const PRIVILEGE_GRANT: Shape = Shape {
    dto: "EnvironmentProjectPrivilegeGrantDto",
    print: &[
        ("permit_k8s_overlay", "permit_k8s_overlay", As::Plain),
        (
            "privileged_images",
            "privileged_images",
            As::Each(&IMAGE_GRANT),
        ),
    ],
    leave: &[],
};

const IMAGE_GRANT: Shape = Shape {
    dto: "ImageGrantDto",
    print: &[
        ("image_digest", "image_digest", As::Plain),
        ("privileged", "privileged", As::Plain),
        ("capabilities", "capabilities", As::Sorted),
    ],
    leave: &[],
};

pub const POLICY: Shape = Shape {
    dto: "PolicyDto",
    print: &[
        ("name", "name", As::Plain),
        ("policy", "policy", As::Policy),
        ("managed_by_chart", "managed_by_chart", As::IsSet),
    ],
    leave: &[
        "id",
        "org",
        "project",
        "level",
        "deleted",
        "content_hash",
        "version",
        "created_at",
        "updated_at",
        // The same Policy as text, with its comments.
        "yaml",
    ],
};

pub const FORK_RUN_APPROVAL: Shape = Shape {
    dto: "ForkRunApprovalDto",
    print: &[("setting", "setting", As::Plain)],
    leave: &["can_change"],
};

pub const GROUP: Shape = Shape {
    dto: "MemberGroupDto",
    print: &[
        ("name", "name", As::Plain),
        ("id", "id", As::Plain),
        ("members", "members", As::Each(&GROUP_MEMBER)),
    ],
    leave: &["created_at", "created_by", "used_by"],
};

const GROUP_MEMBER: Shape = Shape {
    dto: "GroupMemberDto",
    print: &[
        ("person", "person", As::One(&PERSON)),
        ("left_org", "left_org", As::Plain),
    ],
    leave: &["added_at", "added_by"],
};

const PERSON: Shape = Shape {
    dto: "PersonDto",
    print: &[("handle", "handle", As::Plain), ("id", "id", As::Plain)],
    leave: &["display_name"],
};

pub const FORGE_GROUP: Shape = Shape {
    dto: "ForgeGroupDto",
    print: &[
        ("name", "name", As::Plain),
        ("id", "id", As::Plain),
        ("members", "members", As::Each(&FORGE_GROUP_MEMBER)),
    ],
    leave: &["created_at", "created_by", "problem", "read_at", "used_by"],
};

const FORGE_GROUP_MEMBER: Shape = Shape {
    dto: "ForgeGroupMemberDto",
    print: &[("login", "login", As::Plain)],
    leave: &["person"],
};

pub const LIBRARIES: Shape = Shape {
    dto: "OrgLibrariesDto",
    print: &[
        ("installations", "installations", As::Each(&LIBRARY)),
        (
            "trusted_sources",
            "trusted_sources",
            As::Each(&TRUSTED_SOURCE),
        ),
        ("yanks", "yanks", As::Each(&LIBRARY_YANK)),
    ],
    leave: &[],
};

const LIBRARY: Shape = Shape {
    dto: "LibraryInstallationDto",
    print: &[
        ("name", "name", As::Plain),
        ("id", "id", As::Plain),
        ("source", "source", As::Url),
        ("resolved_commit", "resolved_commit", As::Plain),
        ("requested_ref", "requested_ref", As::Plain),
        ("repository_id", "repository_id", As::Plain),
        ("content_hash", "content_hash", As::Plain),
    ],
    // `permissions` is not in the list of libraries; they are a kind of
    // their own. A yank is in `yanks`.
    leave: &["installed_at", "installed_by", "permissions", "yanked"],
};

const TRUSTED_SOURCE: Shape = Shape {
    dto: "TrustedSourceDto",
    print: &[
        ("source", "source", As::Url),
        ("grant", "grant", As::Plain),
        ("repository_id", "repository_id", As::Plain),
    ],
    leave: &["trusted_at", "trusted_by"],
};

const LIBRARY_YANK: Shape = Shape {
    dto: "LibraryYankDto",
    print: &[
        ("name", "name", As::Plain),
        ("source", "source", As::Url),
        ("content_hash", "content_hash", As::Plain),
        ("reason", "reason", As::Text),
    ],
    leave: &["cancelled_runs", "yanked_at", "yanked_by"],
};

pub const LIBRARY_PERMISSIONS: Shape = Shape {
    dto: "LibraryPermissionsDto",
    print: &[
        ("declared", "declared", As::Plain),
        ("entries", "entries", As::Each(&LIBRARY_PERMISSION)),
    ],
    // Each inner library is installed too, and printed there.
    leave: &[
        "also_installed_as",
        "gone",
        "inner",
        "installed_from_another_repository",
    ],
};

const LIBRARY_PERMISSION: Shape = Shape {
    dto: "LibraryPermissionDto",
    print: &[
        ("key", "key", As::Plain),
        ("kind", "kind", As::Plain),
        ("optional", "optional", As::Plain),
        ("held", "held", As::Plain),
        ("identity", "identity", As::Plain),
    ],
    leave: &[
        "builds_dockerfile",
        "change",
        "changed_because",
        // The end of `key`.
        "name",
        "reason",
        "steps",
    ],
};

pub const CLOUD_IDENTITY: Shape = Shape {
    dto: "CloudIdentityDto",
    print: &[
        ("name", "name", As::Plain),
        ("id", "id", As::Plain),
        ("form", "form", As::Plain),
        ("environment", "environment", As::Plain),
        ("project", "project", As::Plain),
        ("only_library", "only_library", As::One(&LIBRARY_LIMIT)),
        (
            "usable_before_approval",
            "usable_before_approval",
            As::Plain,
        ),
        ("plugin", "plugin", As::Plain),
        ("audience", "audience", As::Plain),
        ("settings", "settings", As::Keys(FreeForm::Other)),
        ("targets", "targets", As::Keys(FreeForm::Other)),
    ],
    leave: &[
        "org",
        "project_eligible",
        "created_at",
        "created_by",
        "updated_at",
        "etag",
    ],
};

const LIBRARY_LIMIT: Shape = Shape {
    dto: "LibraryLimitDto",
    print: &[
        ("source", "source", As::Url),
        ("repository_id", "repository_id", As::Plain),
    ],
    leave: &[],
};

pub const PLUGIN: Shape = Shape {
    dto: "PluginInstallationDto",
    print: &[
        ("name", "name", As::Plain),
        ("id", "id", As::Plain),
        ("plugin", "plugin", As::Plain),
        ("image", "image", As::Plain),
        ("source", "source", As::Url),
        ("source_connection", "source_connection", As::Plain),
        ("manifest_sha256", "manifest_sha256", As::Plain),
        ("state", "state", As::Plain),
        ("unreadable", "unreadable", As::IsSet),
        ("config", "config", As::Keys(FreeForm::PluginConfig)),
        ("storage", "storage", As::One(&PLUGIN_STORAGE)),
    ],
    leave: &[
        "org",
        "approved_at",
        "approved_by",
        "killed_at",
        "killed_by",
        "last_storage",
        // What `manifest_sha256` names.
        "manifest",
        "principal",
        "probe_passed_at",
        "runtime_message",
        "runtime_status",
    ],
};

const PLUGIN_STORAGE: Shape = Shape {
    dto: "PluginStorageDto",
    print: &[
        ("claim", "claim", As::Plain),
        ("mount_path", "mount_path", As::Plain),
    ],
    leave: &["owner_annotation", "owner_annotation_value"],
};

pub const PLUGIN_CONNECTION_SLOT: Shape = Shape {
    dto: "PluginConnectionDto",
    print: &[
        ("slot", "slot", As::Plain),
        ("connections", "connections", As::Each(&PLUGIN_CONNECTION)),
    ],
    // Of the `default` connection, which `connections` has too, or of the
    // manifest.
    leave: &[
        "auth_scheme",
        "auth_schemes",
        "base_url",
        "base_url_template",
        "ca_pem",
        "configured",
        "credential_set",
        "insecure_http",
        "multiple",
        "read_rules",
        "updated_at",
        "updated_by",
    ],
};

const PLUGIN_CONNECTION: Shape = Shape {
    dto: "PluginSlotConnectionDto",
    print: &[
        ("name", "name", As::Plain),
        ("base_url", "base_url", As::BaseUrl),
        ("auth_scheme", "auth_scheme", As::Plain),
        ("credential_set", "credential_set", As::Plain),
        ("ca_pem", "ca_pem", As::Sha256),
        ("suspended_at", "suspended", As::IsSet),
    ],
    leave: &[
        "insecure_http",
        "last_call_at",
        "suspended_by",
        "updated_at",
        "updated_by",
    ],
};

pub const PLUGIN_LINK: Shape = Shape {
    dto: "PluginLinkDto",
    print: &[
        ("slot", "slot", As::Plain),
        ("binding", "binding", As::One(&PLUGIN_LINK_BINDING)),
        (
            "connections",
            "connections",
            As::Each(&PLUGIN_LINK_CONNECTION),
        ),
    ],
    leave: &[
        "description",
        "last_base_url",
        "per_connection_of",
        "prefill_from_connection",
    ],
};

const PLUGIN_LINK_CONNECTION: Shape = Shape {
    dto: "PluginLinkConnectionDto",
    print: &[
        ("connection", "connection", As::Plain),
        ("binding", "binding", As::One(&PLUGIN_LINK_BINDING)),
    ],
    leave: &["last_base_url"],
};

const PLUGIN_LINK_BINDING: Shape = Shape {
    dto: "PluginLinkBindingDto",
    print: &[("base_url", "base_url", As::BaseUrl)],
    leave: &["updated_at", "updated_by"],
};

/// Not in `openapi.json`, which gives this answer no schema.
pub const METADATA_HOST: Shape = Shape {
    dto: "ClientMetadataHostDto",
    print: &[("host", "host", As::Plain)],
    leave: &["added_at", "added_by"],
};

pub const LOOPBACK: Shape = Shape {
    dto: "LoopbackRedirectsDto",
    print: &[("allowed", "allowed", As::Plain)],
    leave: &[],
};

pub const LEAK_CHECKS: Shape = Shape {
    dto: "LeakCheckLimitsDto",
    print: &[
        ("per_hour", "per_hour", As::Plain),
        ("per_day", "per_day", As::Plain),
    ],
    leave: &["caller_role", "max_per_day", "max_per_hour"],
};

/// The secret list: `leave` says what [`super::secrets`] reads itself.
pub const SECRET_MATRIX: Shape = Shape {
    dto: "OrgSecretMatrix",
    print: &[],
    leave: &["columns", "environments", "keys"],
};

pub const SECRET_ROW: Shape = Shape {
    dto: "OrgSecretMatrixRow",
    print: &[("key", "name", As::Plain)],
    leave: &["repos_with_own", "status"],
};

#[cfg(test)]
mod tests {
    use super::*;

    /// Each read, and the shape of its answer.
    const ANSWERS: &[(&str, &Shape)] = &[
        ("/environments", &ENVIRONMENT),
        ("/environments/{env}/projects", &ENVIRONMENT_PROJECT),
        ("/policies", &POLICY),
        ("/projects/{project}/policies", &POLICY),
        ("/security/fork-run-approval", &FORK_RUN_APPROVAL),
        ("/groups", &GROUP),
        ("/forge-groups", &FORGE_GROUP),
        ("/libraries", &LIBRARIES),
        ("/library-installations/{id}", &LIBRARY),
        ("/cloud-identities", &CLOUD_IDENTITY),
        ("/plugins", &PLUGIN),
        ("/plugins/{name}/connections", &PLUGIN_CONNECTION_SLOT),
        ("/plugins/{name}/links", &PLUGIN_LINK),
        ("/oauth/loopback-redirects", &LOOPBACK),
        ("/security/leak-checks", &LEAK_CHECKS),
        ("/secrets/matrix", &SECRET_MATRIX),
    ];

    fn refers_to(schema: &Value, out: &mut BTreeSet<String>) {
        match schema {
            Value::Object(o) => {
                if let Some(r) = o.get("$ref").and_then(Value::as_str) {
                    out.extend(r.rsplit('/').next().map(str::to_string));
                }
                o.values().for_each(|v| refers_to(v, out));
            }
            Value::Array(a) => a.iter().for_each(|v| refers_to(v, out)),
            _ => {}
        }
    }

    fn check(api: &Value, shape: &Shape, seen: &mut BTreeSet<&'static str>) {
        if !seen.insert(shape.dto) {
            return;
        }
        let fields = api["components"]["schemas"][shape.dto]["properties"]
            .as_object()
            .unwrap_or_else(|| panic!("{} is not in openapi.json", shape.dto));
        let named: BTreeSet<&str> = shape
            .print
            .iter()
            .map(|(f, ..)| *f)
            .chain(shape.leave.iter().copied())
            .collect();
        assert_eq!(
            named.len(),
            shape.print.len() + shape.leave.len(),
            "{} names a field twice",
            shape.dto
        );
        assert_eq!(
            fields.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            named,
            "{}: the API's fields, and those `scarab config export` prints or leaves out. \
             Decide for each new one: could its value be a secret?",
            shape.dto
        );
        for (field, _, how) in shape.print {
            let mut refs = BTreeSet::new();
            refers_to(&fields[*field], &mut refs);
            let of_objects: Vec<&String> = refs
                .iter()
                .filter(|r| {
                    api["components"]["schemas"][r.as_str()]
                        .get("properties")
                        .is_some()
                })
                .collect();
            match how {
                As::One(inner) | As::Each(inner) => {
                    assert_eq!(of_objects, [inner.dto], "{}.{field}", shape.dto);
                    check(api, inner, seen);
                }
                As::IsSet => {}
                _ => assert!(of_objects.is_empty(), "{}.{field} is an object", shape.dto),
            }
        }
    }

    /// Every field of every answer is printed or left out on purpose.
    #[test]
    fn every_field_of_the_api_is_printed_or_left_out() {
        let api: Value =
            serde_json::from_str(include_str!("../../../../openapi.json")).expect("openapi.json");
        let mut seen = BTreeSet::new();
        for (path, shape) in ANSWERS {
            let answer =
                &api["paths"][format!("/v1/orgs/{{org}}{path}")]["get"]["responses"]["200"];
            let mut refs = BTreeSet::new();
            refers_to(answer, &mut refs);
            assert_eq!(
                refs.iter().map(String::as_str).collect::<Vec<_>>(),
                [shape.dto],
                "GET {path}"
            );
            check(&api, shape, &mut seen);
        }
        // Read by hand inside another answer.
        check(&api, &LIBRARY_PERMISSIONS, &mut seen);
        check(&api, &SECRET_ROW, &mut seen);
        assert!(
            api["components"]["schemas"]
                .get(METADATA_HOST.dto)
                .is_none(),
            "openapi.json has {}: add it to ANSWERS",
            METADATA_HOST.dto
        );
    }

    /// A field the CLI does not know is named and not printed, and so is a
    /// known one that turned into an object.
    #[test]
    fn an_unknown_field_is_named_and_not_printed() {
        let mut p = Printer::new(true, true);
        let node = p.object(
            &FORK_RUN_APPROVAL,
            &serde_json::json!({ "setting": { "token": "s3cret" }, "can_change": true, "webhook": "s3cret" }),
        );
        assert_eq!(serde_json::to_string(&node).unwrap(), "{}");
        assert_eq!(
            p.take_unknown().into_iter().collect::<Vec<_>>(),
            ["ForkRunApprovalDto.setting", "ForkRunApprovalDto.webhook"]
        );
    }

    /// The order the server answers in does not show. Mutation killed: a
    /// list printed as it came.
    #[test]
    fn a_list_prints_the_same_in_any_order() {
        let item = |name: &str, refs: [&str; 2]| {
            serde_json::json!({
                "project": name,
                "overlay": { "allowed_refs": refs, "approvers": [] },
            })
        };
        let print = |v: Value| {
            serde_json::to_string(&Printer::default().each(&ENVIRONMENT_PROJECT, &v)).unwrap()
        };
        let one = print(serde_json::json!([
            item("b", ["y", "x"]),
            item("a", ["x", "y"])
        ]));
        let other = print(serde_json::json!([
            item("a", ["y", "x"]),
            item("b", ["x", "y"])
        ]));
        assert_eq!(one, other);
        assert!(one.find("\"a\"") < one.find("\"b\""), "{one}");
    }

    /// Free-form values print only when asked for, each kind by its own flag.
    #[test]
    fn free_form_values_print_only_when_asked_for() {
        let plugin = serde_json::json!({ "name": "argo", "config": { "region": "v" } });
        let environment = serde_json::json!({ "name": "prod", "description": "v" });
        let printed = |mut p: Printer| {
            [
                p.object(&PLUGIN, &plugin),
                p.object(&ENVIRONMENT, &environment),
            ]
            .map(|n| serde_json::to_string(&n).unwrap())
        };
        let hidden = r#"{"withheld":true}"#;
        assert_eq!(
            printed(Printer::new(false, false)),
            [
                format!(r#"{{"name":"argo","config":{{"region":{hidden}}}}}"#),
                format!(r#"{{"name":"prod","description":{hidden}}}"#),
            ]
        );
        assert_eq!(
            printed(Printer::new(true, false))[0],
            r#"{"name":"argo","config":{"region":"v"}}"#
        );
        assert_eq!(
            printed(Printer::new(false, true)),
            [
                format!(r#"{{"name":"argo","config":{{"region":{hidden}}}}}"#),
                r#"{"name":"prod","description":"v"}"#.to_string(),
            ]
        );
    }

    /// A base URL's path can be a token, so only the host prints by default.
    #[test]
    fn a_base_urls_path_prints_only_when_asked_for() {
        let print = |free_form: bool, url: &str| {
            let link = serde_json::json!({ "base_url": url });
            let node = Printer::new(false, free_form).object(&PLUGIN_LINK_BINDING, &link);
            serde_json::to_value(&node).unwrap()["base_url"].clone()
        };
        let hook = "https://hooks.example.com/services/T/B/tok";
        assert_eq!(
            print(false, hook),
            serde_json::json!({ "origin": "https://hooks.example.com", "withheld": true })
        );
        assert_eq!(print(true, hook), hook);
        for url in [
            "https://argocd.example.com:8443",
            "https://argocd.example.com/",
        ] {
            assert_eq!(print(false, url), url);
        }
        assert_eq!(
            print(true, "https://hooks.example.com/x?token=t"),
            serde_json::json!({ "withheld": true })
        );
    }

    /// Text that hides or reorders what a reader sees is written as escapes,
    /// in keys too, and reads back the same. Mutation killed: the YAML
    /// writer's text printed as it is.
    #[test]
    fn invisible_characters_print_as_escapes_and_read_back() {
        let texts = [
            "a\u{202E}b",
            "\u{2066}x\u{2069}",
            "zero\u{200B}width",
            "tag\u{E0041}",
            "\u{A0}1",
            "\u{FFFE}",
            "esc\u{1b}[31m",
            "two\nlines",
            "back\\\u{202E}slash",
            // Text that looks like the mark, and the mark itself.
            r"\x010_202E_",
            "\u{1}0_202E_",
            r"\u202E",
            "plain é 日本",
        ];
        let node = Node::Map(vec![
            (
                "texts".into(),
                Node::List(texts.iter().copied().map(Node::text).collect()),
            ),
            (
                "keys".into(),
                Node::Json(serde_json::json!({ "k\u{202E}y": { "in\u{200B}ner": 1 } })),
            ),
        ]);
        let yaml = node.to_yaml().unwrap();
        assert!(
            !yaml
                .chars()
                .any(|c| c != '\n' && (is_invisible(c) || needs_an_escape(c))),
            "{yaml:?}"
        );
        assert!(yaml.contains(r#""a\u202Eb""#), "{yaml}");
        assert!(yaml.contains(r#""tag\U000E0041""#), "{yaml}");
        assert!(yaml.contains("- plain é 日本\n"), "{yaml}");
        assert_eq!(
            scarab_yaml::from_str::<Value>(&yaml).unwrap(),
            serde_json::to_value(&node).unwrap()
        );
    }

    #[test]
    fn a_url_with_a_user_a_query_or_a_fragment_is_withheld() {
        for url in [
            "https://amy:pw@git.example.com/x",
            "amy@git.example.com/acme/lib//a.yaml@1111",
            "https://git.example.com/x?token=t",
            "https://git.example.com/#t",
        ] {
            assert!(carries_more_than_an_address(url), "{url}");
        }
        for url in [
            "https://git.example.com:8443/x",
            "github.com/scarab-ci/source//clone.yaml@1111111111111111111111111111111111111111",
        ] {
            assert!(!carries_more_than_an_address(url), "{url}");
        }
    }
}
