//! Reading Policies written as YAML: the one parser that check, create,
//! update and import use, and the split of a file into its documents.
//!
//! The text first goes through a scan of its parse events (granit-parser,
//! the event parser under serde-saphyr, re-exported by
//! [`scarab_yaml`]), then the shared reader
//! [`scarab_yaml::from_str`] turns it into JSON. Between them they
//! refuse:
//!
//! - **anchors and aliases.** An alias repeats the node it names, so a few
//!   kilobytes can stand for gigabytes once expanded. A Policy has no use
//!   for them. They are found in the parse events, not in the text: CEL
//!   writes `&&` and `*` inside strings, where they are not YAML.
//! - **tags and directives** (`!!str`, `!custom`, `!<…>`, `%YAML`, `%TAG`).
//!   A tag tells a reader to take a value as another type (`!!binary`
//!   decodes base64); the shared reader drops most tags, so the Policy
//!   stored would not be the one another reader sees. Directives are found
//!   in the scanner's tokens, since no parse event carries `%TAG`.
//! - **duplicate keys**, at any depth (the shared reader). Read straight
//!   into JSON, the last of two `when:` keys would win without a word.
//! - **more than one document** where one Policy is expected.
//! - **keys that are not strings**: a mapping or sequence as a key, or a
//!   plain key YAML reads as null, a boolean or a number (`~`, `true`,
//!   `1`, `0x1F`, `.inf`). JSON would hold them as text, so `1:` and `"1":`
//!   would become one key. A quoted key is a string.
//! - **`.inf`, `-.inf` and `.nan` as plain values**, numbers JSON cannot
//!   hold. The shared reader would keep them as the strings `".inf"` and
//!   `".nan"`, which another YAML reader takes as numbers.
//! - **nesting deeper than [`MAX_DEPTH`]**, refused while scanning, before
//!   the shared reader walks it.
//! - **U+2028, U+2029, U+0085 and a carriage return not followed by a line
//!   feed**, which YAML reads as line breaks and editors (and
//!   [`split_documents`]) do not: a comment line could carry a key.
//! - **characters YAML does not allow** (raw control characters, U+FFFE,
//!   U+FFFF), through [`scarab_yaml::check_text`].
//! - **text the parser cannot read.** The scan stops at the first syntax
//!   error and the text is refused there, with the parser's account of
//!   where.
//!
//! One byte order mark at the start of the text is dropped.
//!
//! Parsing is CPU work on text up to [`MAX_POLICY_YAML`]; callers run it
//! off the async workers.

use std::fmt;

use scarab_yaml as yaml;
use scarab_yaml::granit_parser::{
    Event, Parser, ScalarStyle, ScanError, Scanner, StrInput, Token, TokenType,
};
use serde_json::Value;

/// The longest YAML one Policy may be, in bytes.
pub const MAX_POLICY_YAML: usize = 64 * 1024;

/// The deepest a Policy's YAML may nest mappings and sequences. A Policy
/// needs about five levels.
const MAX_DEPTH: usize = 64;

/// Why a Policy's YAML was refused.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum YamlRefusal {
    /// Over [`MAX_POLICY_YAML`]; the size in bytes.
    TooLarge(usize),
    /// The text is not one Policy document this parser accepts.
    Invalid(String),
}

impl fmt::Display for YamlRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            YamlRefusal::TooLarge(n) => write!(
                f,
                "the YAML is at most {MAX_POLICY_YAML} bytes; this one is {n}"
            ),
            YamlRefusal::Invalid(m) => f.write_str(m),
        }
    }
}

/// `text` without one byte order mark at its start.
pub(crate) fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Why `text` is refused for holding a character YAML reads as a line
/// break and a text editor or [`split_documents`] does not: U+2028, U+2029,
/// U+0085, or a carriage return (CR) not followed by a line feed. `None`
/// when it holds none. CRLF line ends are line ends, not refused.
pub(crate) fn hidden_line_break(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let (at, c) = text.char_indices().find(|&(i, c)| {
        matches!(c, '\u{2028}' | '\u{2029}' | '\u{85}')
            || (c == '\r' && bytes.get(i + 1) != Some(&b'\n'))
    })?;
    let line = text[..at].matches('\n').count() + 1;
    Some(if c == '\r' {
        format!(
            "line {line}: the YAML holds a carriage return (CR) not followed by a line feed, \
             which YAML reads as a line break; use LF or CRLF line ends, and write `\\r` \
             inside a quoted string"
        )
    } else {
        format!(
            "line {line}: the YAML holds the character U+{:04X}, which YAML reads as a line \
             break and most editors do not show as one; use a plain line break",
            u32::from(c)
        )
    })
}

/// Parses one Policy written as YAML into the JSON a Policy is read from.
/// Refuses text over [`MAX_POLICY_YAML`], anchors, aliases, tags,
/// directives, duplicate keys, a second document, keys that are not
/// strings, `.inf` and `.nan`, nesting deeper than [`MAX_DEPTH`], the line
/// breaks of [`hidden_line_break`] and the characters YAML does not allow.
/// One leading byte order mark is dropped.
pub(crate) fn parse_policy_yaml(text: &str) -> Result<Value, YamlRefusal> {
    if text.len() > MAX_POLICY_YAML {
        return Err(YamlRefusal::TooLarge(text.len()));
    }
    let text = without_bom(text);
    let invalid = YamlRefusal::Invalid;
    if let Some(why) = hidden_line_break(text) {
        return Err(invalid(why));
    }
    if let Err(e) = yaml::check_text(text) {
        return Err(invalid(match e.location() {
            Some((line, _)) => format!("line {line}: {}", e.message()),
            None => e.message().to_string(),
        }));
    }
    match scan(text) {
        Scan::Clean { documents: 0 } => return Err(invalid("the YAML holds no document".into())),
        Scan::Clean { documents: 1 } => {}
        Scan::Clean { .. } => {
            return Err(invalid(
                "the YAML holds more than one document; give one Policy".into(),
            ))
        }
        Scan::Refused { line, what } => return Err(invalid(format!("line {line}: {what}"))),
        Scan::Unreadable(e) => {
            return Err(invalid(format!(
                "the YAML does not parse: {} at line {}, column {}",
                e.info(),
                e.marker().line(),
                e.marker().col() + 1
            )))
        }
    }
    yaml::from_str::<Value>(text).map_err(|e| invalid(format!("the YAML does not parse: {e}")))
}

/// What the parse events showed.
#[derive(Debug, PartialEq, Eq)]
enum Scan {
    /// Nothing refused; this many documents.
    Clean { documents: usize },
    /// Something the parser refuses, at this 1-based line.
    Refused { line: usize, what: Refused },
    /// A syntax error stopped the stream.
    Unreadable(ScanError),
}

/// What [`scan`] refuses.
#[derive(Debug, PartialEq, Eq)]
enum Refused {
    Anchor,
    Tag,
    Directive,
    TooDeep,
    /// A key that is not a string; what it is instead.
    Key(NotAString),
    /// A plain `.inf` or `.nan` value, as written.
    NotANumber(String),
}

/// What a key that is not a string is.
#[derive(Debug, PartialEq, Eq)]
enum NotAString {
    Mapping,
    Sequence,
    /// A plain scalar YAML reads as another type: its text and that type.
    Scalar(String, &'static str),
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refused::Anchor => f.write_str(
                "YAML anchors and aliases (`&name`, `*name`) are not accepted in a Policy",
            ),
            Refused::Tag => {
                f.write_str("YAML tags (`!!str`, `!name`, `!<…>`) are not accepted in a Policy")
            }
            Refused::Directive => {
                f.write_str("YAML directives (`%YAML`, `%TAG`) are not accepted in a Policy")
            }
            Refused::TooDeep => write!(
                f,
                "the YAML nests mappings and sequences more than {MAX_DEPTH} levels deep"
            ),
            Refused::Key(NotAString::Mapping) => {
                f.write_str("a key in a Policy is a string; found a mapping")
            }
            Refused::Key(NotAString::Sequence) => {
                f.write_str("a key in a Policy is a string; found a sequence")
            }
            Refused::Key(NotAString::Scalar(text, _)) if text.is_empty() => f.write_str(
                "a key in a Policy is a string; found an empty key, which YAML reads as null",
            ),
            Refused::Key(NotAString::Scalar(text, kind)) => write!(
                f,
                "a key in a Policy is a string; found `{text}`, which YAML reads as {kind}; \
                 quote it (`\"{text}\"`) to make it a string"
            ),
            Refused::NotANumber(text) => write!(
                f,
                "`{text}` is not a number a Policy can hold; quote it (`\"{text}\"`) to make \
                 it a string"
            ),
        }
    }
}

/// An open mapping or sequence, as [`scan`] tracks it.
enum Open {
    /// A mapping; whether its next node is a key.
    Mapping {
        key_next: bool,
    },
    Sequence,
}

/// Walks the YAML's tokens for directives, then its parse events to the end
/// of the stream, stopping at the first thing it refuses.
fn scan(text: &str) -> Scan {
    if let Some(line) = directive_line(text) {
        return Scan::Refused {
            line,
            what: Refused::Directive,
        };
    }
    let mut documents = 0;
    // One entry per mapping and sequence the next node is inside.
    let mut open: Vec<Open> = Vec::new();
    for item in Parser::new_from_str(text) {
        let (event, span) = match item {
            Ok(x) => x,
            // The scanner holds back a flow collection's events until it
            // knows whether the collection is a key, so 256 open `{` or `[`
            // can reach its own limit before this scan counts 65 of them.
            // That limit is depth too.
            Err(e) if e.info() == "recursion limit exceeded" => {
                return Scan::Refused {
                    line: e.marker().line(),
                    what: Refused::TooDeep,
                }
            }
            Err(e) => return Scan::Unreadable(e),
        };
        let line = span.start.line();
        let refused = |what| Scan::Refused { line, what };
        // A node with an anchor is refused first, then one with a tag.
        let (anchor, tagged) = match &event {
            Event::StreamEnd => return Scan::Clean { documents },
            Event::DocumentStart(..) => {
                documents += 1;
                continue;
            }
            Event::Alias(_) => return refused(Refused::Anchor),
            Event::SequenceEnd | Event::MappingEnd => {
                open.pop();
                continue;
            }
            Event::Scalar(_, _, anchor, tag)
            | Event::SequenceStart(_, anchor, tag)
            | Event::MappingStart(_, anchor, tag) => (*anchor, tag.is_some()),
            // StreamStart, DocumentEnd, Comment, Nothing.
            _ => continue,
        };
        if anchor != 0 {
            return refused(Refused::Anchor);
        }
        if tagged {
            return refused(Refused::Tag);
        }
        // In a mapping, nodes alternate: key, value, key, …
        let is_key = match open.last_mut() {
            Some(Open::Mapping { key_next }) => {
                let is_key = *key_next;
                *key_next = !is_key;
                is_key
            }
            _ => false,
        };
        let opened = match event {
            Event::Scalar(text, ScalarStyle::Plain, ..) => {
                if is_key {
                    // The parser gives an empty node the text `~`; its
                    // span is empty.
                    if span.is_empty() {
                        return refused(Refused::Key(NotAString::Scalar(String::new(), "null")));
                    }
                    if let Some(kind) = plain_type(&text) {
                        return refused(Refused::Key(NotAString::Scalar(text.into_owned(), kind)));
                    }
                } else if is_inf_or_nan(&text) {
                    return refused(Refused::NotANumber(text.into_owned()));
                }
                continue;
            }
            Event::SequenceStart(..) if is_key => {
                return refused(Refused::Key(NotAString::Sequence))
            }
            Event::MappingStart(..) if is_key => return refused(Refused::Key(NotAString::Mapping)),
            Event::SequenceStart(..) => Open::Sequence,
            Event::MappingStart(..) => Open::Mapping { key_next: true },
            // A quoted or block scalar is a string.
            _ => continue,
        };
        open.push(opened);
        if open.len() > MAX_DEPTH {
            return refused(Refused::TooDeep);
        }
    }
    // The parser ends after StreamEnd or an error, both handled above.
    Scan::Clean { documents }
}

/// The 1-based line of the first directive (`%YAML`, `%TAG`, or a reserved
/// one such as `%FOO`). No parse event carries a `%TAG` or reserved
/// directive, so this reads the scanner's tokens. A
/// syntax error ends the tokens early; the parse that follows reports it.
fn directive_line(text: &str) -> Option<usize> {
    Scanner::new(StrInput::new(text)).find_map(|Token(span, kind)| {
        matches!(
            kind,
            TokenType::VersionDirective(..)
                | TokenType::TagDirective(..)
                | TokenType::ReservedDirective(..)
        )
        .then(|| span.start.line())
    })
}

/// The type YAML reads a plain scalar as, when it is not a string: null
/// (empty, `~`, `null`), a boolean (`true`, `false`) or a number. Cases are
/// ignored, and numbers are those the shared reader takes: decimal,
/// `0x`/`0o`/`0b` integers with `_` between digits, floats, `.inf` and
/// `.nan`.
fn plain_type(text: &str) -> Option<&'static str> {
    if text.is_empty() || text == "~" || text.eq_ignore_ascii_case("null") {
        Some("null")
    } else if text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false") {
        Some("a boolean")
    } else if is_integer(text) || is_inf_or_nan(text) || is_float(text) {
        Some("a number")
    } else {
        None
    }
}

/// An integer as the shared reader reads one: an optional sign, then
/// decimal digits with no leading zero, or `0x`, `0o` or `0b` and digits of
/// that base; a `_` may sit between two digits.
fn is_integer(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let prefixed = |p: &str, q: &str| {
        unsigned
            .strip_prefix(p)
            .or_else(|| unsigned.strip_prefix(q))
    };
    let (digits, radix) = if let Some(d) = prefixed("0x", "0X") {
        (d, 16)
    } else if let Some(d) = prefixed("0o", "0O") {
        (d, 8)
    } else if let Some(d) = prefixed("0b", "0B") {
        (d, 2)
    } else if unsigned.starts_with('0') && unsigned != "0" {
        return false;
    } else {
        (unsigned, 10)
    };
    !digits.is_empty()
        && !digits.starts_with('_')
        && !digits.ends_with('_')
        && !digits.contains("__")
        && digits.chars().all(|c| c == '_' || c.is_digit(radix))
        // A number too large for 128 bits is read as a string.
        && u128::from_str_radix(&digits.replace('_', ""), radix).is_ok()
}

/// A float as the shared reader reads one: what Rust's float parser takes
/// (`1.5`, `1e3`, `012`) when the result is finite. `1e999`, `inf` and
/// `nan` without a dot are strings.
fn is_float(text: &str) -> bool {
    text.parse::<f64>().is_ok_and(f64::is_finite)
}

/// `.inf`, `+.inf`, `-.inf`, `.nan`, `+.nan` or `-.nan`, in any case.
fn is_inf_or_nan(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    unsigned.eq_ignore_ascii_case(".inf") || unsigned.eq_ignore_ascii_case(".nan")
}

/// The longest file an import reads, in bytes.
pub const MAX_IMPORT_YAML: usize = 256 * 1024;

/// The most documents one import reads.
pub const MAX_IMPORT_DOCUMENTS: usize = 256;

/// One document of a file, as [`split_documents`] cuts it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Document {
    /// 1-based line of the file where the document's text starts.
    pub line: usize,
    /// The document's own lines, comments included, without the `---`
    /// lines around it. Saving this text as a Policy's YAML and splitting
    /// a file that holds it gives the same text back.
    pub text: String,
}

/// Cuts a file into its documents at each line that starts at column 0
/// with `---` followed by nothing, a space, a tab or a line end (a document
/// start in YAML). The `---` itself belongs to no document; anything written
/// after it on its line (`--- # web`, `--- {name: a}`) starts the next
/// document. Text before the first `---` that holds only comments and blank
/// lines belongs to the first document; any other document that holds only
/// those is left out. One byte order mark where a document starts (the
/// file's start, or the first line after a `---`) is dropped, as saving the
/// text drops it. Blanks are spaces and tabs, as in YAML. The caller
/// refuses a file with a [`hidden_line_break`] first: a line this reads as
/// a comment could hold a key after one.
pub(crate) fn split_documents(file: &str) -> Vec<Document> {
    let mut segments: Vec<Document> = Vec::new();
    let mut current = Document {
        line: 1,
        text: String::new(),
    };
    for (i, line) in file.split_inclusive('\n').enumerate() {
        match document_start(line) {
            Some(rest) => {
                let next = if is_blank(rest) {
                    Document {
                        line: i + 2,
                        text: String::new(),
                    }
                } else {
                    Document {
                        line: i + 1,
                        text: rest.to_string(),
                    }
                };
                segments.push(std::mem::replace(&mut current, next));
            }
            // The first line of a document: one byte order mark dropped.
            None if current.text.is_empty() => current.text.push_str(without_bom(line)),
            None => current.text.push_str(line),
        }
    }
    segments.push(current);

    let mut out: Vec<Document> = Vec::new();
    let mut head: Option<Document> = None;
    for (n, doc) in segments.into_iter().enumerate() {
        if is_empty_document(&doc.text) {
            if n == 0 && !doc.text.is_empty() {
                head = Some(doc);
            }
            continue;
        }
        match head.take() {
            Some(mut h) => {
                h.text.push_str(&doc.text);
                out.push(h);
            }
            None => out.push(doc),
        }
    }
    out
}

/// What follows `---` on a line that starts a document, without the
/// blanks between and one byte order mark; `None` for any other line.
fn document_start(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("---")?;
    (rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n']))
        .then(|| without_bom(rest.trim_start_matches(BLANKS)))
}

/// What YAML counts as blanks within a line. Other Unicode white space
/// (U+00A0, U+FEFF, …) is text to YAML, so it is text here too.
const BLANKS: [char; 2] = [' ', '\t'];

/// A line end or nothing, after blanks.
fn is_blank(rest: &str) -> bool {
    rest.trim_matches(BLANKS)
        .trim_end_matches('\n')
        .trim_end_matches('\r')
        .is_empty()
}

/// A document of only blank lines and comments.
fn is_empty_document(text: &str) -> bool {
    text.split('\n').all(|l| {
        let l = l.strip_suffix('\r').unwrap_or(l).trim_start_matches(BLANKS);
        l.is_empty() || l.starts_with('#')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const POLICY: &str = "# who may deploy\nname: no-forks\ncheckpoint: run.create\nrules:\n  - when: trigger.fork && steps.size() * 2 > 0  # && and * are CEL here\n    effect: deny\n    message: \"No *forks* & no &anchors.\"\n";

    fn invalid(text: &str) -> String {
        match parse_policy_yaml(text) {
            Err(YamlRefusal::Invalid(m)) => m,
            other => panic!("expected a refusal for {text:?}, got {other:?}"),
        }
    }

    #[test]
    fn cel_operators_and_asterisks_in_strings_are_not_anchors() {
        let v = parse_policy_yaml(POLICY).unwrap();
        assert_eq!(
            v["rules"][0]["when"],
            "trigger.fork && steps.size() * 2 > 0"
        );
        assert_eq!(v["rules"][0]["message"], "No *forks* & no &anchors.");
    }

    #[test]
    fn anchors_and_aliases_are_refused_wherever_they_are() {
        for text in [
            "name: &n a\nother: *n\n",
            "name: a\nmatch: &m\n  projects: [web]\n",
            "a: &x [1, 2]\nb: *x\n",
            "rules:\n  - &r\n    when: \"true\"\n",
        ] {
            assert!(invalid(text).contains("anchors and aliases"), "{text}");
        }
        // A billion-laughs file is refused before anything is expanded.
        let mut bomb = String::from("a: &a [x, x, x, x, x, x, x, x, x, x]\n");
        for (prev, next) in ('a'..'i').zip('b'..'j') {
            bomb.push_str(&format!("{next}: &{next} [*{prev}, *{prev}, *{prev}, *{prev}, *{prev}, *{prev}, *{prev}, *{prev}, *{prev}, *{prev}]\n"));
        }
        assert!(invalid(&bomb).contains("anchors and aliases"));
    }

    #[test]
    fn duplicate_keys_are_refused_at_any_depth() {
        assert!(invalid("name: a\nname: b\n").contains("duplicate"));
        let nested = "name: a\nrules:\n  - when: \"true\"\n    when: \"false\"\n";
        assert!(invalid(nested).contains("duplicate"), "{nested}");
    }

    #[test]
    fn one_document_and_string_keys_only() {
        assert!(invalid("name: a\n---\nname: b\n").contains("more than one document"));
        assert!(invalid("# only a comment\n").contains("no document"));
        for text in [
            "1: a\n\"1\": b\n",
            "1: a\n",
            "true: x\n",
            "name: a\nmatch:\n  ~: x\n",
            "name: a\n0x1F: b\n",
            "name: a\n1_000: b\n",
            "name: a\n.inf: b\n",
            "{[a]: b}\n",
            "? {a: b}\n: c\n",
        ] {
            assert!(
                invalid(text).contains("key in a Policy is a string"),
                "{text}"
            );
        }
        assert!(invalid("name: a\nTRUE: x\n").starts_with("line 2:"));
        assert!(
            invalid("name: a\nmatch: {: v}\n").contains("found an empty key"),
            "an empty key is named as one, not as `~`"
        );
        // A quoted key is a string, and so is a plain one YAML reads as text,
        // a float too large to hold among them.
        let v = parse_policy_yaml("\"1\": a\n'true': b\nyes: c\nnan: d\n1e999: e\n").unwrap();
        assert_eq!(
            v,
            serde_json::json!({ "1": "a", "true": "b", "yes": "c", "nan": "d", "1e999": "e" })
        );
        assert_eq!(
            parse_policy_yaml(&"#".repeat(MAX_POLICY_YAML + 1)),
            Err(YamlRefusal::TooLarge(MAX_POLICY_YAML + 1))
        );
    }

    #[test]
    fn tags_and_directives_are_refused_on_any_node() {
        for text in [
            "name: !!str a\n",
            "name: a\nsetting:\n  plugins_allowed:\n    installations: [!!binary YXJnb2Nk]\n",
            "name: !<tag:yaml.org,2002:str> a\n",
            "!!str name: a\n",
            "--- !!map\nname: a\n",
            "name: a\nmatch: !!map\n  projects: [web]\n",
            "name: a\nrules: !!seq\n  - when: \"true\"\n",
            "name: !custom a\n",
            "name: ! a\n",
        ] {
            assert!(invalid(text).contains("YAML tags"), "{text}");
        }
        for text in [
            "%YAML 1.2\n---\nname: a\n",
            "%TAG !e! tag:example.com,2000:\n---\nname: a\n",
            "%FOO bar\n---\nname: a\n",
        ] {
            assert!(invalid(text).contains("directives"), "{text}");
        }
    }

    #[test]
    fn line_breaks_an_editor_does_not_show_are_refused() {
        for (text, c) in [
            ("# note\u{2028}mode: audit\nname: a\n", "U+2028"),
            ("name: a\nmessage: \"x\u{2029}y\"\n", "U+2029"),
            ("name: a # c\u{85}mode: audit\n", "U+0085"),
        ] {
            let why = invalid(text);
            assert!(why.contains(c) && why.contains("line break"), "{why}");
        }
        assert!(invalid("name: a\n# c\u{2028}x: y\n").starts_with("line 2:"));
    }

    #[test]
    fn a_leading_byte_order_mark_is_dropped() {
        let v = parse_policy_yaml(&format!("\u{feff}{POLICY}")).unwrap();
        assert_eq!(v["name"], "no-forks");
        let v = parse_policy_yaml("\u{feff}---\nname: a\nmode: audit\n").unwrap();
        assert_eq!(v["mode"], "audit");
        let docs = split_documents("\u{feff}name: a\n---\nname: b\n");
        assert_eq!(docs[0].text, "name: a\n");
    }

    #[test]
    fn a_carriage_return_without_a_line_feed_is_refused_and_crlf_is_not() {
        let why = invalid("name: a\n# note\rmode: audit\n");
        assert!(
            why.starts_with("line 2:") && why.contains("carriage return"),
            "{why}"
        );
        assert!(invalid("name: a\r").contains("carriage return"));
        let v = parse_policy_yaml("name: a\r\nmode: audit\r\n").unwrap();
        assert_eq!(v["mode"], "audit");
    }

    #[test]
    fn text_the_parser_cannot_read_is_refused_by_the_scan() {
        assert!(matches!(scan("name: [unclosed\n"), Scan::Unreadable(_)));
        assert!(invalid("name: [unclosed\n").starts_with("the YAML does not parse"));
    }

    #[test]
    fn inf_and_nan_values_are_refused() {
        for text in [
            "name: a\nx: .inf\n",
            "name: a\nx: -.Inf\n",
            "name: a\nx: +.INF\n",
            "name: a\nx: [.nan]\n",
            "name: a\nx: .NaN\n",
        ] {
            let why = invalid(text);
            assert!(
                why.starts_with("line 2:") && why.contains("is not a number a Policy can hold"),
                "{text}: {why}"
            );
        }
        // Quoted, they are strings.
        let v = parse_policy_yaml("name: a\nx: \".inf\"\ny: 'nan'\n").unwrap();
        assert_eq!(
            (&v["x"], &v["y"]),
            (&serde_json::json!(".inf"), &serde_json::json!("nan"))
        );
    }

    #[test]
    fn noncharacters_and_a_mid_text_byte_order_mark() {
        // YAML does not allow U+FFFE and U+FFFF in a stream.
        for (c, name) in [('\u{fffe}', "U+FFFE"), ('\u{ffff}', "U+FFFF")] {
            let why = invalid(&format!("name: a\nmessage: \"x{c}y\"\n"));
            assert!(
                why.starts_with("line 2:") && why.contains(name) && why.contains("does not allow"),
                "{why}"
            );
        }
        // U+FEFF inside a value is text, kept as it is.
        let v = parse_policy_yaml("name: a\nmessage: \"x\u{feff}y\"\n").unwrap();
        assert_eq!(v["message"], "x\u{feff}y");
    }

    #[test]
    fn a_byte_order_mark_where_a_later_document_starts_is_dropped() {
        let docs = split_documents("name: a\n---\n\u{feff}name: b\n--- \u{feff}name: c\n");
        let texts: Vec<&str> = docs.iter().map(|d| d.text.as_str()).collect();
        assert_eq!(texts, ["name: a\n", "name: b\n", "name: c\n"]);
        // After a head comment: the head is merged, the mark still dropped.
        let docs = split_documents("# head\n---\n\u{feff}name: b\n");
        assert_eq!(docs[0].text, "# head\nname: b\n");
        // A mark before `---` is not a document start: that line is text.
        let docs = split_documents("name: a\n\u{feff}---\nname: b\n");
        assert_eq!(docs.len(), 1);
    }

    /// The same cases as `splitDocuments` in the web UI's tests: only spaces
    /// and tabs are blanks, as in YAML.
    #[test]
    fn blanks_are_spaces_and_tabs_only() {
        // A line of U+00A0 then `#` is text, not a comment: the document
        // is kept (and is not a Policy), not left out.
        let docs = split_documents("name: a\n---\n\u{a0}# x\n");
        assert_eq!(docs.len(), 2);
        // A mark after `---` and blanks is dropped; the next document
        // starts on the next line.
        let docs = split_documents("name: a\n--- \u{feff}\nname: b\n");
        assert_eq!(
            docs[1],
            Document {
                line: 3,
                text: "name: b\n".into()
            }
        );
        // A line of a mark then `#` starting a document is a comment.
        assert_eq!(split_documents("name: a\n---\n\u{feff}# x\n").len(), 1);
    }

    #[test]
    fn deep_nesting_is_refused_while_scanning() {
        let deep = |n: usize| format!("name: {}a{}\n", "[".repeat(n), "]".repeat(n));
        assert!(parse_policy_yaml(&deep(MAX_DEPTH - 1)).is_ok());
        assert!(invalid(&deep(MAX_DEPTH)).contains("levels deep"));
        // 64 KiB of open flow mappings is refused for its depth before the
        // shared reader walks it (by the parser's own limit of 255 open flow
        // collections, which it reaches before it hands this scan level 65).
        assert!(invalid(&"{a: ".repeat(MAX_POLICY_YAML / 4)).contains("levels deep"));
    }

    #[test]
    fn a_file_splits_at_column_zero_document_starts() {
        let file = "# shared header\n---\nname: a\n---   # second\n\n---\n# b's note\nname: b\n  --- not a start\n---x: still b\n";
        let docs = split_documents(file);
        assert_eq!(
            docs,
            vec![
                Document {
                    line: 1,
                    text: "# shared header\nname: a\n".into()
                },
                Document {
                    line: 7,
                    text: "# b's note\nname: b\n  --- not a start\n---x: still b\n".into()
                },
            ]
        );
        // Without any `---` the file is one document.
        assert_eq!(split_documents("name: a").len(), 1);
        // What follows `---` on its line starts the next document.
        assert_eq!(
            split_documents("--- name: a\nmode: audit\n"),
            vec![Document {
                line: 1,
                text: "name: a\nmode: audit\n".into()
            }]
        );
        // A document's text splits back to itself.
        let again = split_documents(&format!("---\n{}---\n{}", docs[0].text, docs[1].text));
        assert_eq!(again[0].text, docs[0].text);
        assert_eq!(again[1].text, docs[1].text);
    }
}
