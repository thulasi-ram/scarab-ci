//! Reading Policies written as YAML: the one parser that check, create,
//! update and import use, and the split of a file into its documents.
//!
//! The parser refuses what plain `serde_yaml` would let through:
//!
//! - **anchors and aliases.** An alias repeats the node it names, so a few
//!   kilobytes can stand for gigabytes once expanded. A Policy has no use
//!   for them. They are found in libyaml's event stream (the parser
//!   `serde_yaml` runs on), not in the text: CEL writes `&&` and `*` inside
//!   strings, where they are not YAML.
//! - **tags and directives** (`!!str`, `!custom`, `!<…>`, `%YAML`, `%TAG`).
//!   A tag tells a reader to take a value as another type (`!!binary`
//!   decodes base64); serde_yaml keeps the text and drops the tag, so the
//!   Policy stored would not be the one another reader sees.
//! - **duplicate keys.** Read straight into JSON, the last of two `when:`
//!   keys would win without a word. Read into `serde_yaml`'s own mapping
//!   first, a duplicate is an error.
//! - **more than one document** where one Policy is expected.
//! - **keys that are not strings**, which JSON cannot hold without changing
//!   them (`1:` and `"1":` would become one key).
//! - **nesting deeper than [`MAX_DEPTH`]**, refused while scanning, before
//!   serde_yaml walks it.
//! - **U+2028, U+2029, U+0085 and a carriage return not followed by a line
//!   feed**, which YAML reads as line breaks and editors (and
//!   [`split_documents`]) do not: a comment line could carry a key.
//! - **text libyaml cannot read.** The scan stops at the first syntax error
//!   and the text is refused there, with serde_yaml's account of where.
//!
//! One byte order mark at the start of the text is dropped.
//!
//! Parsing is CPU work on text up to [`MAX_POLICY_YAML`]; callers run it
//! off the async workers.

use std::fmt;
use std::mem::MaybeUninit;

use serde_json::{Map, Value};
use unsafe_libyaml as sys;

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
/// strings, nesting deeper than [`MAX_DEPTH`], and the line breaks of
/// [`hidden_line_break`]. One leading byte order mark is dropped.
pub(crate) fn parse_policy_yaml(text: &str) -> Result<Value, YamlRefusal> {
    if text.len() > MAX_POLICY_YAML {
        return Err(YamlRefusal::TooLarge(text.len()));
    }
    let text = without_bom(text);
    let invalid = YamlRefusal::Invalid;
    if let Some(why) = hidden_line_break(text) {
        return Err(invalid(why));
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
        // libyaml found a syntax error: refused here, whatever serde_yaml
        // would make of it, which is asked only for its account of where.
        Scan::Unreadable => {
            return Err(invalid(
                match serde_yaml::from_str::<serde_yaml::Value>(text) {
                    Err(e) => format!("the YAML does not parse: {e}"),
                    Ok(_) => "the YAML does not parse".into(),
                },
            ))
        }
        Scan::NoParser => {
            return Err(invalid(
                "the YAML parser could not start; nothing was read, try again".into(),
            ))
        }
    }
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|e| invalid(format!("the YAML does not parse: {e}")))?;
    to_json(yaml).map_err(invalid)
}

/// What libyaml's event stream showed.
#[derive(Debug, PartialEq, Eq)]
enum Scan {
    /// Nothing refused; this many documents.
    Clean { documents: usize },
    /// Something the parser refuses, at this 1-based line.
    Refused { line: u64, what: Refused },
    /// A syntax error stopped the stream.
    Unreadable,
    /// libyaml could not set up a parser (it could not allocate).
    NoParser,
}

/// What [`scan`] refuses.
#[derive(Debug, PartialEq, Eq)]
enum Refused {
    Anchor,
    Tag,
    Directive,
    TooDeep,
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
        }
    }
}

/// Walks the YAML's events to the end of the stream, stopping at the first
/// thing it refuses.
fn scan(text: &str) -> Scan {
    let Some(mut parser) = Parser::new(text) else {
        return Scan::NoParser;
    };
    let mut documents = 0;
    let mut depth = 0usize;
    loop {
        let Some((line, event)) = parser.next() else {
            return Scan::Unreadable;
        };
        let what = match event {
            Event::End => return Scan::Clean { documents },
            Event::DocumentStart => {
                documents += 1;
                continue;
            }
            Event::Open => {
                depth += 1;
                if depth <= MAX_DEPTH {
                    continue;
                }
                Refused::TooDeep
            }
            Event::Close => {
                depth = depth.saturating_sub(1);
                continue;
            }
            Event::Other => continue,
            Event::Refused(what) => what,
        };
        return Scan::Refused { line, what };
    }
}

/// One libyaml event, as far as [`scan`] needs it.
enum Event {
    End,
    DocumentStart,
    /// A mapping or sequence starts.
    Open,
    /// A mapping or sequence ends.
    Close,
    /// An alias, a node with an anchor or a tag, or a document with a
    /// directive.
    Refused(Refused),
    Other,
}

/// A libyaml parser reading `text`. It stays in its box for its whole life
/// (libyaml keeps pointers into it), and is freed on drop.
struct Parser<'a> {
    sys: Box<MaybeUninit<sys::yaml_parser_t>>,
    _text: std::marker::PhantomData<&'a str>,
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Option<Parser<'a>> {
        let mut boxed = Box::<sys::yaml_parser_t>::new_uninit();
        let p = boxed.as_mut_ptr();
        // SAFETY: `p` points at a live, boxed `yaml_parser_t`, which
        // `yaml_parser_initialize` fills in (it frees what it allocated when
        // it fails, and then nothing else touches it). The input pointer
        // stays valid while `text` is borrowed, which `'a` holds for the
        // parser's whole life.
        unsafe {
            if sys::yaml_parser_initialize(p).fail {
                return None;
            }
            sys::yaml_parser_set_encoding(p, sys::YAML_UTF8_ENCODING);
            sys::yaml_parser_set_input_string(p, text.as_ptr(), text.len() as u64);
        }
        Some(Parser {
            sys: boxed,
            _text: std::marker::PhantomData,
        })
    }

    /// The next event and its 1-based line; `None` on a syntax error.
    fn next(&mut self) -> Option<(u64, Event)> {
        let p = self.sys.as_mut_ptr();
        let mut event = MaybeUninit::<sys::yaml_event_t>::uninit();
        let e = event.as_mut_ptr();
        // SAFETY: the parser was initialised in `new` and is not used after
        // a failure (the caller stops at `None`). On success `e` holds an
        // event whose union field matches its type, read only for that type,
        // and freed here before returning.
        unsafe {
            if sys::yaml_parser_parse(p, e).fail {
                return None;
            }
            let line = (*e).start_mark.line + 1;
            // A node with an anchor is refused first, then one with a tag.
            let node = |anchor: *const u8, tag: *const u8, open: bool| {
                if !anchor.is_null() {
                    Event::Refused(Refused::Anchor)
                } else if !tag.is_null() {
                    Event::Refused(Refused::Tag)
                } else if open {
                    Event::Open
                } else {
                    Event::Other
                }
            };
            let out = match (*e).type_ {
                sys::YAML_STREAM_END_EVENT | sys::YAML_NO_EVENT => Event::End,
                sys::YAML_DOCUMENT_START_EVENT => {
                    let d = (*e).data.document_start;
                    if d.version_directive.is_null()
                        && d.tag_directives.start == d.tag_directives.end
                    {
                        Event::DocumentStart
                    } else {
                        Event::Refused(Refused::Directive)
                    }
                }
                sys::YAML_ALIAS_EVENT => Event::Refused(Refused::Anchor),
                sys::YAML_SCALAR_EVENT => {
                    let s = (*e).data.scalar;
                    node(s.anchor, s.tag, false)
                }
                sys::YAML_SEQUENCE_START_EVENT => {
                    let s = (*e).data.sequence_start;
                    node(s.anchor, s.tag, true)
                }
                sys::YAML_MAPPING_START_EVENT => {
                    let m = (*e).data.mapping_start;
                    node(m.anchor, m.tag, true)
                }
                sys::YAML_SEQUENCE_END_EVENT | sys::YAML_MAPPING_END_EVENT => Event::Close,
                _ => Event::Other,
            };
            sys::yaml_event_delete(e);
            Some((line, out))
        }
    }
}

impl Drop for Parser<'_> {
    fn drop(&mut self) {
        // SAFETY: only a parser `yaml_parser_initialize` set up is ever
        // built, and it is deleted once, here.
        unsafe { sys::yaml_parser_delete(self.sys.as_mut_ptr()) }
    }
}

/// A YAML value as JSON. Refuses a key that is not a string, a tag, and a
/// number JSON cannot hold.
fn to_json(v: serde_yaml::Value) -> Result<Value, String> {
    use serde_yaml::Value as Y;
    Ok(match v {
        Y::Null => Value::Null,
        Y::Bool(b) => Value::Bool(b),
        Y::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::from(i)
            } else if let Some(u) = n.as_u64() {
                Value::from(u)
            } else {
                let f = n.as_f64().unwrap_or(f64::NAN);
                serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .ok_or_else(|| format!("`{n}` is not a number a Policy can hold"))?
            }
        }
        Y::String(s) => Value::String(s),
        Y::Sequence(items) => Value::Array(
            items
                .into_iter()
                .map(to_json)
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Y::Mapping(m) => {
            let mut out = Map::new();
            for (k, v) in m {
                let Y::String(k) = k else {
                    return Err(format!(
                        "a key in a Policy is a string; found `{}`",
                        serde_yaml::to_string(&k).unwrap_or_default().trim_end()
                    ));
                };
                out.insert(k, to_json(v)?);
            }
            Value::Object(out)
        }
        Y::Tagged(t) => {
            return Err(format!(
                "YAML tags (`{}`) are not accepted in a Policy",
                t.tag
            ))
        }
    })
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
        assert!(invalid("1: a\n\"1\": b\n").contains("key in a Policy is a string"));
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
    fn text_libyaml_cannot_read_is_refused_by_the_scan() {
        assert_eq!(scan("name: [unclosed\n"), Scan::Unreadable);
        assert!(invalid("name: [unclosed\n").starts_with("the YAML does not parse"));
    }

    #[test]
    fn noncharacters_and_a_mid_text_byte_order_mark() {
        // U+FFFE and U+FFFF are not characters libyaml reads.
        for c in ['\u{fffe}', '\u{ffff}'] {
            assert!(
                invalid(&format!("name: a\nmessage: \"x{c}y\"\n")).contains("does not parse"),
                "{c:?}"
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
        // 64 KiB of open flow mappings stops at the first level too many,
        // before serde_yaml walks it (whose own refusal names its recursion
        // limit).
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
