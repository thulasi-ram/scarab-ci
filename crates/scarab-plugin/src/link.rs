//! Link slots: the places a Plugin's UI page may send a viewer to. The
//! manifest names each slot and says what it is for; an org admin binds it
//! to a base URL ([`PluginLinkBinding`]). The page asks the Run page to open
//! `<slot>` + a path, never a whole URL, so it can only link under a base an
//! admin chose. Nothing is bound until an admin saves: `prefill_from_connection`
//! only fills the bind form's field.
//!
//! A slot that names `per_connection_of` (ADR 0097 §11) is bound once per
//! connection of that connection slot, and a gate's panel opens the binding
//! of the connection its gate chose. Every other slot is bound once, as the
//! connection [`DEFAULT_CONNECTION`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{chosen_connection, is_dns1123_label, ConnectionSlot, PluginError, DEFAULT_CONNECTION};

/// The most link slots a manifest may declare.
pub const MAX_LINK_SLOTS: usize = 8;
/// The longest link slot description, in characters.
pub const MAX_LINK_DESCRIPTION_CHARS: usize = 200;

/// A place the Plugin's UI page may link to, by name in
/// [`PluginManifest::links`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkSlot {
    /// What the link opens, as the admin who binds it reads it.
    pub description: String,
    /// A connection slot of the same manifest whose base URL the bind form
    /// offers as the value. A hint for the form only: the server binds
    /// nothing from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill_from_connection: Option<String>,
    /// A connection slot of the same manifest that declares `multiple`: the
    /// link is then bound once per connection of that slot, and a gate's
    /// panel opens the binding of the connection the gate chose (ADR 0097
    /// §11). Absent otherwise, so the hash of a manifest approved before it
    /// does not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_connection_of: Option<String>,
}

impl LinkSlot {
    /// The connection whose binding of this slot a gate that chose
    /// `chosen` (its stored choice, `step_runs.gate_connections`) opens:
    /// the gate's chosen connection of the `per_connection_of` slot, else
    /// [`DEFAULT_CONNECTION`].
    pub fn connection_for<'a>(&self, chosen: Option<&'a BTreeMap<String, String>>) -> &'a str {
        match &self.per_connection_of {
            Some(slot) => chosen_connection(chosen, slot),
            None => DEFAULT_CONNECTION,
        }
    }
}

/// A link binding's key in an installation: the link slot, and the
/// connection it is bound for ([`DEFAULT_CONNECTION`] on a slot without
/// `per_connection_of`).
pub type LinkKey = (String, String);

/// An org admin's binding of a link slot to a base URL
/// (`http(s)://host[:port][/prefix]`, no trailing `/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLinkBinding {
    pub installation_id: String,
    pub slot: String,
    /// The connection of the slot's `per_connection_of` connection slot it
    /// is bound for; [`DEFAULT_CONNECTION`] on a slot without one.
    pub connection: String,
    pub base_url: String,
    /// The Principal subject that bound it, and when (Unix ms).
    pub updated_by: String,
    pub updated_at: i64,
}

/// Where a link slot stands: what a change of its base URL is judged
/// against. A slot that was set and then cleared, or whose slot an upgrade
/// dropped, remembers its last base URL until the installation is
/// uninstalled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkSlotState {
    /// No base URL was ever set for the slot.
    NeverSet,
    /// The slot opens under this binding's base URL.
    Set(PluginLinkBinding),
    /// No base URL now; this was the last one.
    Cleared { last_base_url: String },
}

impl LinkSlotState {
    /// From the slot's binding, if it has one, and the last base URL it
    /// had, if any.
    pub fn of(binding: Option<PluginLinkBinding>, last_base_url: Option<String>) -> Self {
        match (binding, last_base_url) {
            (Some(b), _) => Self::Set(b),
            (None, Some(last_base_url)) => Self::Cleared { last_base_url },
            (None, None) => Self::NeverSet,
        }
    }

    /// The base URL the slot has, or had last; `None` if it was never set.
    pub fn last_base_url(&self) -> Option<&str> {
        match self {
            Self::NeverSet => None,
            Self::Set(b) => Some(&b.base_url),
            Self::Cleared { last_base_url } => Some(last_base_url),
        }
    }

    /// Set, cleared or never set alike, with the same base URL: the
    /// precondition of a conditional write. Who set it, and when, do not
    /// count.
    pub fn same_as(&self, other: &Self) -> bool {
        matches!(self, Self::Set(_)) == matches!(other, Self::Set(_))
            && self.last_base_url() == other.last_base_url()
    }
}

/// A manifest's `links`: each name a DNS-1123 label, at most
/// [`MAX_LINK_SLOTS`], each description one line of 1 to
/// [`MAX_LINK_DESCRIPTION_CHARS`] characters, a `prefill_from_connection`
/// that names one of `connection_slots`, the manifest's connection slots,
/// and a `per_connection_of` that names one of them declaring `multiple`.
/// A description holds no [`unseen_in_description`] character. That links
/// come only with `contribute_ui` is the manifest's check.
pub(crate) fn validate_links(
    links: &BTreeMap<String, LinkSlot>,
    connection_slots: &[ConnectionSlot],
) -> Result<(), PluginError> {
    let invalid = |m: String| Err(PluginError::InvalidManifest(m));
    if links.len() > MAX_LINK_SLOTS {
        return invalid(format!(
            "at most {MAX_LINK_SLOTS} link slots, got {}",
            links.len()
        ));
    }
    for (name, slot) in links {
        if !is_dns1123_label(name) {
            return invalid(format!("link slot `{name}` must be a DNS-1123 label"));
        }
        let chars = slot.description.chars().count();
        if chars == 0
            || chars > MAX_LINK_DESCRIPTION_CHARS
            || slot.description.chars().any(unseen_in_description)
        {
            return invalid(format!(
                "link slot `{name}`: the description must be one line of 1-\
                 {MAX_LINK_DESCRIPTION_CHARS} characters, with no control or format character"
            ));
        }
        let declared = |c: &str| connection_slots.iter().find(|s| s.name == c);
        if let Some(connection) = &slot.prefill_from_connection {
            if declared(connection).is_none() {
                return invalid(format!(
                    "link slot `{name}`: `prefill_from_connection` names `{connection}`, which \
                     is not one of its connection slots"
                ));
            }
        }
        if let Some(connection) = &slot.per_connection_of {
            match declared(connection) {
                None => {
                    return invalid(format!(
                        "link slot `{name}`: `per_connection_of` names `{connection}`, which is \
                         not one of its connection slots"
                    ))
                }
                Some(s) if !s.multiple => {
                    return invalid(format!(
                        "link slot `{name}`: `per_connection_of` names `{connection}`, which \
                         does not declare `multiple`"
                    ))
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}

/// Does `c` break a link description's line, or change how the text
/// around it reads without showing itself? Every control character (Cc),
/// line and paragraph separator (Zl, Zp) and format character (Cf: soft
/// hyphen, zero-width space and joiners, bidi marks, embeddings, overrides
/// and isolates, word joiner and invisible operators, BOM, the tag
/// characters and the rest), enumerated by hand (Unicode 15.1). Link
/// descriptions only: an admin reads one to decide where a base URL goes.
fn unseen_in_description(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
        )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::PluginManifest;

    /// A manifest with a connection slot `argocd`, a page, and `links`.
    fn with_links(links: serde_json::Value) -> serde_json::Value {
        json!({
            "plugin": "argocd",
            "capabilities": ["use_connection", "contribute_ui"],
            "connections": [{ "name": "argocd", "auth_schemes": ["bearer"] }],
            "ui": [{ "point": "step_panel", "entry": "step.html", "height": 300 }],
            "links": links,
        })
    }

    fn check(v: serde_json::Value) -> Result<(), String> {
        let m: PluginManifest = serde_json::from_value(v).map_err(|e| e.to_string())?;
        m.validate().map_err(|e| e.to_string())
    }

    #[test]
    fn a_declared_slot_is_admitted_and_kept_through_the_store() {
        let v = with_links(json!({
            "dashboard": { "description": "The Application in Argo CD", "prefill_from_connection": "argocd" },
            "docs": { "description": "Runbook" }
        }));
        assert_eq!(check(v.clone()), Ok(()));
        let m: PluginManifest = serde_json::from_value(v).unwrap();
        let back: PluginManifest =
            serde_json::from_value(serde_json::to_value(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        // A slot without a prefill writes no `prefill_from_connection`.
        let text = serde_json::to_string(&m.links["docs"]).unwrap();
        assert!(!text.contains("prefill"), "{text}");
    }

    #[test]
    fn a_manifest_without_links_writes_no_links_key() {
        let mut v = with_links(json!({}));
        v.as_object_mut().unwrap().remove("links");
        let m: PluginManifest = serde_json::from_value(v).unwrap();
        assert!(m.links.is_empty());
        let text = serde_json::to_string(&m).unwrap();
        assert!(!text.contains("links"), "{text}");
    }

    #[test]
    fn links_are_refused_when_a_rule_fails() {
        let slot = |d: &str| json!({ "description": d });
        let many: BTreeMap<String, serde_json::Value> = (0..=MAX_LINK_SLOTS)
            .map(|i| (format!("l{i}"), slot("x")))
            .collect();
        for (links, why) in [
            (json!({ "Dashboard": slot("x") }), "DNS-1123"),
            (json!({ "-x": slot("x") }), "DNS-1123"),
            (json!({ "dashboard": slot("") }), "description"),
            (
                json!({ "dashboard": slot(&"x".repeat(201)) }),
                "description",
            ),
            (json!({ "dashboard": slot("a\nb") }), "description"),
            (
                json!({ "dashboard": { "description": "x", "prefill_from_connection": "rollouts" } }),
                "prefill_from_connection",
            ),
            (serde_json::to_value(many).unwrap(), "at most 8"),
        ] {
            let got = check(with_links(links.clone()));
            assert!(
                got.as_ref().is_err_and(|e| e.contains(why)),
                "{links}: {got:?}"
            );
        }
        assert_eq!(
            check(with_links(json!({ "dashboard": slot(&"x".repeat(200)) }))),
            Ok(())
        );
        // An unknown field in a slot is refused, as anywhere in a manifest.
        assert!(check(with_links(
            json!({ "dashboard": { "description": "x", "url": "https://x.test" } })
        ))
        .is_err());
    }

    /// A format character, or a line or paragraph separator, in a
    /// description is refused; a visible non-ASCII character and an emoji
    /// with a variation selector are not.
    #[test]
    fn a_description_with_an_unseen_character_is_refused() {
        for c in [
            '\u{00AD}',
            '\u{061C}',
            '\u{200B}',
            '\u{200D}',
            '\u{200E}',
            '\u{200F}',
            '\u{2028}',
            '\u{2029}',
            '\u{202A}',
            '\u{202E}',
            '\u{2060}',
            '\u{2064}',
            '\u{2066}',
            '\u{2069}',
            '\u{FEFF}',
            '\u{E0041}',
        ] {
            let d = format!("Argo{c}CD");
            let got = check(with_links(json!({ "dashboard": { "description": d } })));
            assert!(
                got.as_ref().is_err_and(|e| e.contains("description")),
                "U+{:04X}: {got:?}",
                c as u32
            );
        }
        for d in [
            "Die Anwendung in Argo CD",
            "Argo CD \u{2192} app",
            "Rollout \u{2764}\u{FE0F}",
        ] {
            assert_eq!(
                check(with_links(json!({ "dashboard": { "description": d } }))),
                Ok(()),
                "{d}"
            );
        }
    }

    /// ADR 0097 §11: `per_connection_of` is absent unless set, so a
    /// manifest approved before it writes the bytes it wrote before (its
    /// SHA-256 is over them).
    #[test]
    fn a_link_slot_without_per_connection_of_writes_the_bytes_it_wrote_before() {
        // As serde writes a manifest from before (defaults included), so the
        // round trip compares bytes for bytes.
        let json = r#"{"plugin":"argocd","capabilities":["use_connection","contribute_ui"],"connections":[{"name":"argocd","auth_schemes":["bearer"],"read_rules":[]}],"config_keys":[],"ui":[{"point":"step_panel","tier":"framed","entry":"step.html","height":300}],"links":{"dashboard":{"description":"The app","prefill_from_connection":"argocd"},"docs":{"description":"Runbook"}}}"#;
        let m: PluginManifest = serde_json::from_str(json).unwrap();
        assert_eq!(m.links["dashboard"].per_connection_of, None);
        assert_eq!(serde_json::to_string(&m).unwrap(), json);
    }

    /// `per_connection_of` names a connection slot of the same manifest
    /// that declares `multiple`; naming one without it, or none, is refused.
    #[test]
    fn per_connection_of_must_name_a_multiple_slot() {
        let link = json!({ "dashboard": { "description": "x", "per_connection_of": "argocd" } });
        let got = check(with_links(link.clone()));
        assert!(
            got.as_ref()
                .is_err_and(|e| e.contains("`argocd`, which does not declare `multiple`")),
            "{got:?}"
        );
        let mut v = with_links(link);
        v["connections"][0]["multiple"] = json!(true);
        assert_eq!(check(v.clone()), Ok(()));
        v["links"]["dashboard"]["per_connection_of"] = json!("argo");
        let got = check(v);
        assert!(
            got.as_ref()
                .is_err_and(|e| e.contains("`argo`, which is not one of its connection slots")),
            "{got:?}"
        );
    }

    #[test]
    fn links_need_contribute_ui() {
        let mut v = with_links(json!({ "dashboard": { "description": "x" } }));
        v["capabilities"] = json!(["use_connection"]);
        v.as_object_mut().unwrap().remove("ui");
        let got = check(v);
        assert!(
            got.as_ref().is_err_and(|e| e.contains("contribute_ui")),
            "{got:?}"
        );
    }
}
