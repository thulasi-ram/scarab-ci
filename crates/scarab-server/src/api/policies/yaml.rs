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
//! - **duplicate keys.** Read straight into JSON, the last of two `when:`
//!   keys would win without a word. Read into `serde_yaml`'s own mapping
//!   first, a duplicate is an error.
//! - **more than one document** where one Policy is expected.
//! - **keys that are not strings, and tags**, which JSON cannot hold
//!   without changing them (`1:` and `"1":` would become one key).
//!
//! Parsing is CPU work on text up to [`MAX_POLICY_YAML`]; callers run it
//! off the async workers.

use std::fmt;
use std::mem::MaybeUninit;

use serde_json::{Map, Value};
use unsafe_libyaml as sys;

/// The longest YAML one Policy may be, in bytes.
pub const MAX_POLICY_YAML: usize = 64 * 1024;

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

/// Parses one Policy written as YAML into the JSON a Policy is read from.
/// Refuses text over [`MAX_POLICY_YAML`], anchors, aliases, duplicate keys,
/// a second document, keys that are not strings, and tags.
pub(crate) fn parse_policy_yaml(text: &str) -> Result<Value, YamlRefusal> {
    if text.len() > MAX_POLICY_YAML {
        return Err(YamlRefusal::TooLarge(text.len()));
    }
    let invalid = YamlRefusal::Invalid;
    match scan(text) {
        Scan::Clean { documents: 0 } => return Err(invalid("the YAML holds no document".into())),
        Scan::Clean { documents: 1 } => {}
        Scan::Clean { .. } => {
            return Err(invalid(
                "the YAML holds more than one document; give one Policy".into(),
            ))
        }
        Scan::Anchor { line } => {
            return Err(invalid(format!(
                "line {line}: YAML anchors and aliases (`&name`, `*name`) are not accepted \
                 in a Policy"
            )))
        }
        // libyaml found a syntax error; serde_yaml, on the same parser,
        // says where.
        Scan::Unreadable => {}
    }
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(text).map_err(|e| invalid(format!("the YAML does not parse: {e}")))?;
    to_json(yaml).map_err(invalid)
}

/// What libyaml's event stream showed.
#[derive(Debug, PartialEq, Eq)]
enum Scan {
    /// No anchor or alias; this many documents.
    Clean { documents: usize },
    /// An anchor or alias, at this 1-based line.
    Anchor { line: u64 },
    /// A syntax error stopped the stream.
    Unreadable,
}

/// Walks the YAML's events to the end of the stream, stopping at the first
/// anchor or alias.
fn scan(text: &str) -> Scan {
    let Some(mut parser) = Parser::new(text) else {
        return Scan::Unreadable;
    };
    let mut documents = 0;
    loop {
        match parser.next() {
            None => return Scan::Unreadable,
            Some(Event::End) => return Scan::Clean { documents },
            Some(Event::DocumentStart) => documents += 1,
            Some(Event::Anchor { line }) => return Scan::Anchor { line },
            Some(Event::Other) => {}
        }
    }
}

/// One libyaml event, as far as [`scan`] needs it.
enum Event {
    End,
    DocumentStart,
    /// An alias, or a node that defines an anchor.
    Anchor {
        line: u64,
    },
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

    /// The next event; `None` on a syntax error.
    fn next(&mut self) -> Option<Event> {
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
            let anchored = |anchor: *const u8| !anchor.is_null();
            let out = match (*e).type_ {
                sys::YAML_STREAM_END_EVENT | sys::YAML_NO_EVENT => Event::End,
                sys::YAML_DOCUMENT_START_EVENT => Event::DocumentStart,
                sys::YAML_ALIAS_EVENT => Event::Anchor { line },
                sys::YAML_SCALAR_EVENT if anchored((*e).data.scalar.anchor) => {
                    Event::Anchor { line }
                }
                sys::YAML_SEQUENCE_START_EVENT if anchored((*e).data.sequence_start.anchor) => {
                    Event::Anchor { line }
                }
                sys::YAML_MAPPING_START_EVENT if anchored((*e).data.mapping_start.anchor) => {
                    Event::Anchor { line }
                }
                _ => Event::Other,
            };
            sys::yaml_event_delete(e);
            Some(out)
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
/// those is left out.
pub(crate) fn split_documents(file: &str) -> Vec<Document> {
    let mut segments: Vec<Document> = Vec::new();
    let mut current = Document {
        line: 1,
        text: String::new(),
    };
    for (i, line) in file.split_inclusive('\n').enumerate() {
        match document_start(line) {
            Some(rest) => {
                let next = if rest.trim().is_empty() {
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
/// blanks between; `None` for any other line.
fn document_start(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("---")?;
    (rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n']))
        .then(|| rest.trim_start_matches([' ', '\t']))
}

/// A document of only blank lines and comments.
fn is_empty_document(text: &str) -> bool {
    text.lines().all(|l| {
        let l = l.trim_start();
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
        assert!(invalid("name: !custom a\n").contains("tags"));
        assert_eq!(
            parse_policy_yaml(&"#".repeat(MAX_POLICY_YAML + 1)),
            Err(YamlRefusal::TooLarge(MAX_POLICY_YAML + 1))
        );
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
