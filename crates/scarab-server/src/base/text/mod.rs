//! Text a person reads: which characters hide or rearrange it, what in it
//! looks like a key, and the matching core of the log redactor.

pub(crate) mod csv;
pub(crate) mod redact;

/// Does `c` render as nothing, or rearrange or break the text around it?
/// Every control (Cc), format (Cf), line- and paragraph-separator (Zl, Zp)
/// character, plus the other default-ignorable code points (variation
/// selectors, Hangul fillers, the combining grapheme joiner) — enumerated by
/// hand (Unicode 15.1) rather than pulling in a Unicode-properties crate.
/// The CLI's `sanitize` mirrors this set.
pub fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{115F}'..='\u{1160}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180B}'..='\u{180F}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF0}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0000}'..='\u{E0FFF}'
        )
}

/// The longest run of characters a text from outside Scarab may hold before
/// the run is taken for a key or a token ([`holds_opaque_run`]).
const MAX_OPAQUE_RUN_CHARS: usize = 31;

/// Does `text` hold a run longer than [`MAX_OPAQUE_RUN_CHARS`] that looks
/// like a key or a token? A filter for accidents, such as an error message
/// that quotes the request it is about. It is no defence against a writer
/// who wants a secret read: a dot or a space every 31 characters, or letters
/// that are not ASCII, get one through.
///
/// A run of `[A-Za-z0-9+=]` looks like one. A run of `[A-Za-z0-9+/=_-]`
/// (base64 and base64url) does when it mixes upper case, lower case and
/// digits. Some harmless text does too, such as a long role and session name,
/// and is dropped.
pub(crate) fn holds_opaque_run(text: &str) -> bool {
    let long_run = |of: fn(char) -> bool, opaque: fn(&str) -> bool| {
        text.split(|c| !of(c))
            .any(|run| run.len() > MAX_OPAQUE_RUN_CHARS && opaque(run))
    };
    long_run(
        |c| c.is_ascii_alphanumeric() || matches!(c, '+' | '='),
        |_| true,
    ) || long_run(
        |c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-'),
        |run| {
            run.bytes().any(|b| b.is_ascii_uppercase())
                && run.bytes().any(|b| b.is_ascii_lowercase())
                && run.bytes().any(|b| b.is_ascii_digit())
        },
    )
}
