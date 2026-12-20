//! The one YAML reader every Scarab crate uses: Pipeline and library files,
//! Policies, plugin manifests and the server's YAML config.
//!
//! It runs serde-saphyr with one fixed set of options, so a file means the
//! same thing wherever it is read:
//!
//! - booleans are `true` and `false` only (any case); `yes`, `no`, `on` and
//!   `off` stay strings;
//! - a key written twice in one mapping is refused, at any depth;
//! - merge keys (`<<: *base`) are refused;
//! - `!!binary` on a string field keeps the text instead of decoding it;
//! - mappings and sequences nest at most [`MAX_DEPTH`] levels, and aliases
//!   are limited by serde-saphyr's alias-to-anchor ratio, so a small file
//!   cannot expand into gigabytes;
//! - a text with no document (empty, blank or comments only) is refused;
//! - a raw control character, other than tab, line feed and carriage
//!   return, and U+FFFE and U+FFFF are refused, as libyaml refused them.
//!
//! Error messages name the field path, line and column and never quote
//! source lines: the text may hold secrets (`SCARAB_CONNECTIONS`, OAuth
//! client secrets), and a snippet would print them. A message can still
//! repeat the one value that failed, as serde's own wording does
//! (`invalid type: string "x"`).
//!
//! [`granit_parser`] is the event parser under serde-saphyr, re-exported for
//! readers that walk the events themselves (the Policy reader's scan).

use std::cell::RefCell;
use std::fmt;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_saphyr::{DuplicateKeyPolicy, MergeKeyPolicy, MessageFormatter, UserMessageFormatter};

pub use serde_saphyr::granit_parser;

/// The deepest mappings and sequences may nest.
pub const MAX_DEPTH: usize = 64;

/// Why a YAML text was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// The field path the reader was at (`steps[0].env`), when known and
    /// not the document root.
    path: Option<String>,
    /// What went wrong, without location or path.
    message: String,
    /// 1-based line and column, when known.
    location: Option<(u64, u64)>,
}

impl Error {
    /// The 1-based line and column of the refusal, when known.
    pub fn location(&self) -> Option<(u64, u64)> {
        self.location
    }

    /// The message alone, with no path and no location.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(path) = &self.path {
            write!(f, "{path}: ")?;
        }
        f.write_str(&self.message)?;
        if let Some((line, column)) = self.location {
            write!(f, " at line {line}, column {column}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Error {}

/// Reads one YAML document into `T` with the fixed options above.
pub fn from_str<T: DeserializeOwned>(text: &str) -> Result<T, Error> {
    check_text(text)?;
    let path = RefCell::new(None::<String>);
    serde_saphyr::with_deserializer_from_str_with_options(text, options(), |de| {
        serde_path_to_error::deserialize(de).map_err(|e| {
            *path.borrow_mut() = shown_path(e.path(), e.inner());
            e.into_inner()
        })
    })
    .map_err(|e| Error {
        path: path.into_inner(),
        message: UserMessageFormatter
            .format_message(e.without_snippet())
            .into_owned(),
        location: e.location().map(|l| (l.line(), l.column())),
    })
}

/// The field path to show for `e`, or `None` at the document root. An
/// error about a key (unknown or written twice) is shown at the mapping that
/// holds it: serde_path_to_error records a key before the key is accepted,
/// and the key may be a value written where a key belongs. The message names
/// the key once, as serde's own wording does.
fn shown_path(path: &serde_path_to_error::Path, e: &serde_saphyr::Error) -> Option<String> {
    let about_a_key = matches!(
        e.without_snippet(),
        serde_saphyr::Error::SerdeUnknownField { .. }
            | serde_saphyr::Error::DuplicateMappingKey { .. }
    );
    let mut segments: Vec<_> = path.iter().collect();
    // A parse error comes before any field is entered: serde_path_to_error
    // then reports an unknown segment (`?`), which says nothing.
    while matches!(segments.last(), Some(serde_path_to_error::Segment::Unknown)) {
        segments.pop();
    }
    if about_a_key
        && matches!(
            segments.last(),
            Some(serde_path_to_error::Segment::Map { .. })
        )
    {
        segments.pop();
    }
    let mut shown = String::new();
    for segment in segments {
        if !shown.is_empty() && !matches!(segment, serde_path_to_error::Segment::Seq { .. }) {
            shown.push('.');
        }
        shown.push_str(&segment.to_string());
    }
    (!shown.is_empty()).then_some(shown)
}

/// Writes `value` as YAML that [`from_str`] reads back to the same value:
/// one line per scalar (no folded block scalars), and strings that YAML 1.1
/// would read as another type quoted.
pub fn to_string<T: Serialize>(value: &T) -> Result<String, String> {
    serde_saphyr::to_string_with_options(
        value,
        serde_saphyr::ser_options! { prefer_block_scalars: false },
    )
    .map_err(|e| e.to_string())
}

/// Refuses a text with no document, or with a character YAML does not
/// allow in a stream: a C0 control character other than tab, line feed and
/// carriage return, DEL, a C1 control character other than U+0085, and
/// U+FFFE and U+FFFF. The same set libyaml refused; serde-saphyr's parser
/// does not check it.
pub fn check_text(text: &str) -> Result<(), Error> {
    if let Some((at, c)) = text.char_indices().find(|&(_, c)| !allowed(c)) {
        let line = text[..at].matches('\n').count() as u64 + 1;
        let column = text[..at]
            .rsplit('\n')
            .next()
            .map_or(0, |l| l.chars().count()) as u64
            + 1;
        return Err(Error {
            path: None,
            message: format!(
                "the YAML holds the character U+{:04X}, which YAML does not allow; \
                 write it as an escape (`\\u{:04X}`) inside a double-quoted string",
                u32::from(c),
                u32::from(c)
            ),
            location: Some((line, column)),
        });
    }
    if holds_no_document(text) {
        return Err(Error {
            path: None,
            message: "the YAML holds no document".into(),
            location: None,
        });
    }
    Ok(())
}

/// Whether YAML allows `c` in a stream (YAML 1.2 §5.1, the set libyaml
/// checks).
fn allowed(c: char) -> bool {
    matches!(c,
        '\t' | '\n' | '\r' | '\u{20}'..='\u{7E}' | '\u{85}'
        | '\u{A0}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
}

/// Whether `text` is only blank lines and comments, after one optional
/// byte order mark: the texts [`from_str`] refuses as holding no document.
pub fn holds_no_document(text: &str) -> bool {
    text.strip_prefix('\u{feff}')
        .unwrap_or(text)
        .lines()
        .map(str::trim)
        .all(|l| l.is_empty() || l.starts_with('#'))
}

fn options() -> serde_saphyr::Options {
    serde_saphyr::options! {
        strict_booleans: true,
        duplicate_keys: DuplicateKeyPolicy::Error,
        merge_keys: MergeKeyPolicy::Error,
        ignore_binary_tag_for_string: true,
        with_snippet: false,
        budget: serde_saphyr::budget! {
            max_depth: MAX_DEPTH,
            enforce_alias_anchor_ratio: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Debug, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Doc {
        #[serde(default)]
        name: String,
        #[serde(default)]
        env: Vec<(String, String)>,
        #[serde(default)]
        with: BTreeMap<String, String>,
    }

    #[test]
    fn a_null_into_a_string_field_is_refused() {
        for text in ["name: ~\n", "name: null\n", "name:\n", "with: { x: }\n"] {
            let e = from_str::<Doc>(text).unwrap_err();
            assert!(e.to_string().contains("null"), "{text:?}: {e}");
        }
    }

    #[test]
    fn a_duplicate_key_is_refused_at_any_depth() {
        let e = from_str::<Doc>("with:\n  a: one\n  a: two\n").unwrap_err();
        assert!(e.to_string().contains("duplicate mapping key: a"), "{e}");
        let e = from_str::<serde_json::Value>("a: 1\nb:\n  c: [ { d: 1, d: 2 } ]\n").unwrap_err();
        assert!(e.to_string().contains("duplicate"), "{e}");
    }

    #[test]
    fn control_characters_are_refused_and_tab_cr_lf_are_not() {
        for c in [
            '\u{7}', '\u{1b}', '\u{7f}', '\u{9b}', '\u{fffe}', '\u{ffff}',
        ] {
            let e = from_str::<Doc>(&format!("name: \"a{c}b\"\n")).unwrap_err();
            assert!(e.to_string().contains("does not allow"), "{c:?}: {e}");
            assert_eq!(e.location(), Some((1, 10)), "{c:?}");
        }
        let doc: Doc = from_str("name: \"a\tb\"\r\nwith: {}\r\n").unwrap();
        assert_eq!(doc.name, "a\tb");
        assert!(doc.env.is_empty() && doc.with.is_empty());
    }

    #[test]
    fn a_text_with_no_document_is_refused() {
        for text in ["", "  \n\n", "# only a comment\n", "\u{feff}# c\n  # d\n"] {
            let e = from_str::<Doc>(text).unwrap_err();
            assert_eq!(e.to_string(), "the YAML holds no document", "{text:?}");
        }
    }

    #[test]
    fn the_message_names_the_field_path_and_line() {
        let e = from_str::<Doc>("name: a\nenv: { FOO: bar }\n").unwrap_err();
        let text = e.to_string();
        assert!(text.starts_with("env: "), "{text}");
        assert!(text.contains("at line 2"), "{text}");
    }

    #[test]
    fn an_unknown_or_repeated_key_is_not_part_of_the_path() {
        #[derive(Debug, serde::Deserialize)]
        struct Outer {
            #[allow(dead_code)]
            steps: Vec<Doc>,
        }
        let e = from_str::<Outer>("steps:\n  - name: a\n    tok-9a1f: x\n").unwrap_err();
        assert!(
            e.to_string()
                .starts_with("steps[0]: unknown field `tok-9a1f`"),
            "{e}"
        );
        let e = from_str::<Outer>("steps:\n  - with: { a: 1, a: 2 }\n").unwrap_err();
        assert!(e.to_string().starts_with("steps[0].with: duplicate"), "{e}");
    }

    #[test]
    fn a_syntax_error_has_no_path() {
        let e = from_str::<Doc>("name: a\n# c\n  b: [\n").unwrap_err();
        assert!(!e.to_string().starts_with('?'), "{e}");
        assert!(e.location().is_some(), "{e}");
    }

    #[test]
    fn yes_and_on_stay_strings_and_merge_keys_are_refused() {
        let v: serde_json::Value = from_str("a: yes\nb: on\nc: True\n").unwrap();
        assert_eq!(v, serde_json::json!({ "a": "yes", "b": "on", "c": true }));
        let e = from_str::<serde_json::Value>("base: &b { x: 1 }\nt:\n  <<: *b\n").unwrap_err();
        assert!(e.to_string().contains("merge"), "{e}");
    }

    #[test]
    fn an_alias_bomb_is_refused() {
        let mut text = String::from("a0: &a0 [x, x, x, x, x, x, x, x, x, x]\n");
        for i in 1..12 {
            let prev = i - 1;
            text.push_str(&format!(
                "a{i}: &a{i} [*a{prev}, *a{prev}, *a{prev}, *a{prev}, *a{prev}, \
                 *a{prev}, *a{prev}, *a{prev}, *a{prev}, *a{prev}]\n"
            ));
        }
        assert!(from_str::<serde_json::Value>(&text).is_err());
    }

    #[test]
    fn nesting_past_the_depth_limit_is_refused() {
        let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        assert!(from_str::<serde_json::Value>(&deep(MAX_DEPTH)).is_ok());
        assert!(from_str::<serde_json::Value>(&deep(MAX_DEPTH + 1)).is_err());
    }

    #[test]
    fn written_yaml_reads_back() {
        let v = serde_json::json!({
            "long": "x".repeat(120),
            "lines": "a\nb\n",
            "looks_like": ["yes", "~", "012", "1_000", "true"],
        });
        let text = to_string(&v).unwrap();
        assert_eq!(from_str::<serde_json::Value>(&text).unwrap(), v, "{text}");
    }
}
