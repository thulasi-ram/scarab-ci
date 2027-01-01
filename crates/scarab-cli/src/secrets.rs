//! `scarab run --secret`: the value of a secret input (ADR 0108, ADR 0109).
//!
//! `--secret new_password` asks for it on the terminal without showing it;
//! `=@<path>` reads a file, `=-` reads stdin and `=env:<NAME>` an environment
//! variable. A secret `file` input takes only a file or stdin. The value
//! itself is never an argument: it would stay in the shell history and in the
//! process list. A file and stdin are sent as they are, a line break at the
//! end included.
//!
//! Every check that can fail on the client runs before the dispatch, and no
//! message has a word of a value.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;

use base64::Engine;
use scarab_pipeline::{secret_input_value, ParamSpec, ParamType, SECRET_INPUT_MAX_BYTES};
use serde_json::{json, Value};

use crate::files::{input, is_secret};

/// Where a `--secret` input's value comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretSource {
    Prompt,
    File(PathBuf),
    Stdin,
    Env(String),
}

const FORMS: &str = "`<name>` to be asked for it, `<name>=@<path>`, `<name>=-` or \
                     `<name>=env:<VARIABLE>`";

/// Parse `--secret <name>[=@<path>|=-|=env:<NAME>]`. A refusal never quotes
/// what follows the `=`: it may be the secret.
pub fn parse_secret_arg(s: &str) -> Result<(String, SecretSource), String> {
    let (name, source) = match s.split_once('=') {
        None => (s, SecretSource::Prompt),
        Some((name, "-")) => (name, SecretSource::Stdin),
        Some((name, from)) => {
            let source = match (from.strip_prefix('@'), from.strip_prefix("env:")) {
                (Some(path), _) if !path.is_empty() => SecretSource::File(PathBuf::from(path)),
                (_, Some(var)) if !var.is_empty() => SecretSource::Env(var.to_string()),
                _ => {
                    return Err(format!(
                        "a secret is not given on the command line, where the shell history \
                         keeps it: write {FORMS}"
                    ))
                }
            };
            (name, source)
        }
    };
    if name.is_empty() {
        return Err(format!("no input name: write {FORMS}"));
    }
    Ok((name.to_string(), source))
}

/// Check `--param` and `--secret` against the interface answer `iface`, read
/// every value, and answer each as the dispatch takes it (`{"secret": …}`, or
/// `{"secret_base64": …}` for a file). The error is the line to print after
/// `error: `.
pub fn read(
    iface: &Value,
    params: &[(String, String)],
    secrets: &[(String, SecretSource)],
) -> Result<Vec<(String, Value)>, String> {
    for (name, _) in params {
        if input(iface, name).is_some_and(is_secret) {
            return Err(format!(
                "`{name}` is a secret input: give it with `--secret {name}`. `--param` would \
                 leave it in the shell history"
            ));
        }
    }
    let mut specs: Vec<ParamSpec> = Vec::with_capacity(secrets.len());
    for (name, _) in secrets {
        let Some(p) = input(iface, name) else {
            return Err(format!("the pipeline has no input `{name}`"));
        };
        if !is_secret(p) {
            return Err(format!("`{name}` is not a secret input"));
        }
        if specs.iter().any(|s| &s.name == name) {
            return Err(format!("`--secret {name}` is given more than once"));
        }
        specs.push(serde_json::from_value(p.clone()).map_err(|e| {
            format!("`{name}`: this CLI cannot read the input the server describes: {e}")
        })?);
    }
    if secrets
        .iter()
        .filter(|(_, s)| *s == SecretSource::Stdin)
        .count()
        > 1
    {
        return Err("only one `--secret` can read stdin".into());
    }
    let mut values = Vec::with_capacity(secrets.len());
    for (spec, (name, source)) in specs.iter().zip(secrets) {
        let value = if spec.r#type == ParamType::File {
            let bytes = read_file(name, source)?;
            json!({ "secret_base64": base64::engine::general_purpose::STANDARD.encode(bytes) })
        } else {
            let text = read_text(name, source)?;
            // `echo … | scarab run` adds one that nobody typed.
            if text.ends_with('\n') && !text.trim_end().contains('\n') {
                eprintln!("note: `{name}` ends with a line break, which is sent as part of it");
            }
            json!({ "secret": text })
        };
        secret_input_value(spec, &value).map_err(|why| format!("`{name}`: {why}"))?;
        values.push((name.clone(), value));
    }
    Ok(values)
}

/// The bytes of a secret `file` input.
fn read_file(name: &str, source: &SecretSource) -> Result<Vec<u8>, String> {
    match source {
        SecretSource::File(path) => {
            let file = std::fs::File::open(path)
                .map_err(|e| format!("`{name}`: cannot read `{}`: {e}", path.display()))?;
            bounded(name, file)
        }
        SecretSource::Stdin => bounded(name, std::io::stdin().lock()),
        SecretSource::Prompt | SecretSource::Env(_) => Err(format!(
            "`{name}` is a secret file: give it with `--secret {name}=@<path>` or \
             `--secret {name}=-`"
        )),
    }
}

/// The text of any other secret input.
fn read_text(name: &str, source: &SecretSource) -> Result<String, String> {
    match source {
        SecretSource::Prompt => ask(name).map_err(|why| format!("`{name}`: {why}")),
        SecretSource::File(_) | SecretSource::Stdin => String::from_utf8(read_file(name, source)?)
            .map_err(|_| {
                format!(
                    "`{name}`: the value is not UTF-8 text; a file that is not text needs an \
                     input with `type: file`"
                )
            }),
        SecretSource::Env(var) => std::env::var(var).map_err(|e| match e {
            std::env::VarError::NotPresent => format!("`{name}`: `{var}` is not set"),
            std::env::VarError::NotUnicode(_) => format!("`{name}`: `{var}` is not UTF-8 text"),
        }),
    }
}

/// All of `from`, read no further than one byte past what an input takes, so
/// the check of its size refuses a longer one.
fn bounded(name: &str, from: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    from.take(SECRET_INPUT_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("`{name}`: cannot read the value: {e}"))?;
    if bytes.len() > SECRET_INPUT_MAX_BYTES {
        return Err(format!(
            "`{name}`: longer than the {SECRET_INPUT_MAX_BYTES} bytes a secret input takes"
        ));
    }
    Ok(bytes)
}

/// Ask for one line on the terminal, which shows none of it.
fn ask(name: &str) -> Result<String, String> {
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "there is no terminal to ask on; write `--secret {name}=@<path>`, `{name}=-` or \
             `{name}=env:<VARIABLE>`"
        ));
    }
    eprint!("{name} (not shown): ");
    let _ = std::io::stderr().flush();
    let typed = terminal::read_hidden();
    eprintln!();
    typed
}

/// What the keys pressed so far make of the line.
#[derive(Default)]
struct Line(Vec<u8>);

/// A key that ends the line.
enum Ended {
    Entered,
    Refused(String),
}

impl Line {
    /// Take one byte, as a terminal line does: Backspace and Ctrl-U delete,
    /// Ctrl-C and Ctrl-D end. The terminal's own editing is off, because it
    /// cuts a long line without saying so.
    fn press(&mut self, byte: u8) -> Option<Ended> {
        match byte {
            b'\n' | b'\r' => return Some(Ended::Entered),
            0x03 | 0x04 => return Some(Ended::Refused("cancelled".into())),
            0x08 | 0x7f => {
                // The bytes of one character: its last ones start with 0b10.
                while self.0.pop().is_some_and(|b| b & 0xc0 == 0x80) {}
            }
            0x15 => self.0.clear(),
            b if b < 0x20 && b != b'\t' => {
                return Some(Ended::Refused(
                    "an arrow or control key was pressed, which cannot be part of the value".into(),
                ))
            }
            b => self.0.push(b),
        }
        (self.0.len() > SECRET_INPUT_MAX_BYTES).then(|| {
            Ended::Refused(format!(
                "longer than the {SECRET_INPUT_MAX_BYTES} bytes a secret input takes"
            ))
        })
    }

    fn text(self) -> Result<String, String> {
        String::from_utf8(self.0).map_err(|_| "the value is not UTF-8 text".into())
    }
}

#[cfg(unix)]
mod terminal {
    use super::{Ended, Line};

    /// How long the terminal must be quiet before a paste is over.
    const QUIET_MS: libc::c_int = 100;

    /// Read a line from the terminal, which shows none of it. What was
    /// pasted after the line is read too and refuses it: the shell would
    /// otherwise run it and keep it in its history.
    pub(super) fn read_hidden() -> Result<String, String> {
        let _hidden = Hidden::start()?;
        let mut line = Line::default();
        let ended = loop {
            let byte = next(-1)?.ok_or("the terminal was closed")?;
            if let Some(ended) = line.press(byte) {
                break ended;
            }
        };
        let mut more = false;
        while let Some(byte) = next(QUIET_MS)? {
            more |= !matches!(byte, b'\n' | b'\r');
        }
        match ended {
            Ended::Refused(why) => Err(why),
            Ended::Entered if more => Err(
                "several lines were pasted, and only one can be typed here; give a value of \
                 several lines from a file, with `=@<path>`"
                    .into(),
            ),
            Ended::Entered => line.text(),
        }
    }

    /// The next byte typed, waiting `wait_ms` for it (`-1`: for good);
    /// `None` when none came or the terminal is closed.
    fn next(wait_ms: libc::c_int) -> Result<Option<u8>, String> {
        let failed = || {
            let why = std::io::Error::last_os_error();
            format!("cannot read the value: {why}")
        };
        let mut from = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut byte = 0u8;
        // SAFETY: both calls take the process's own stdin and write only to
        // the locals passed, one `pollfd` and one byte.
        unsafe {
            match libc::poll(&mut from, 1, wait_ms) {
                0 => return Ok(None),
                n if n < 0 => return Err(failed()),
                _ => {}
            }
            match libc::read(libc::STDIN_FILENO, (&raw mut byte).cast(), 1) {
                0 => Ok(None),
                n if n < 0 => Err(failed()),
                _ => Ok(Some(byte)),
            }
        }
    }

    /// While it lives, the terminal shows nothing that is typed, and hands
    /// over each key: Ctrl-C too, so that the settings are always restored.
    struct Hidden(libc::termios);

    impl Hidden {
        fn start() -> Result<Self, String> {
            let cannot = || {
                let why = std::io::Error::last_os_error();
                format!("cannot hide what is typed, so nothing was asked: {why}")
            };
            // SAFETY: `was` is a plain C struct that `tcgetattr` fills before
            // it is read; both calls take the process's own stdin.
            unsafe {
                let mut was: libc::termios = std::mem::zeroed();
                if libc::tcgetattr(libc::STDIN_FILENO, &mut was) != 0 {
                    return Err(cannot());
                }
                let mut hidden = was;
                hidden.c_lflag &= !(libc::ECHO | libc::ECHONL | libc::ICANON | libc::ISIG);
                hidden.c_cc[libc::VMIN] = 1;
                hidden.c_cc[libc::VTIME] = 0;
                if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &hidden) != 0 {
                    return Err(cannot());
                }
                Ok(Self(was))
            }
        }
    }

    impl Drop for Hidden {
        fn drop(&mut self) {
            // SAFETY: restores the settings `start` read from the same
            // terminal, and drops what is still typed into it.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &self.0);
            }
        }
    }
}

#[cfg(not(unix))]
mod terminal {
    pub(super) fn read_hidden() -> Result<String, String> {
        Err("this system's terminal cannot hide what is typed; give a file or a variable".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a secret taken from the command line, or repeated in the
    /// message that refuses it.
    #[test]
    fn a_value_on_the_command_line_is_refused_unquoted() {
        for arg in ["pw=hunter2", "pw=", "pw=@", "pw=env:"] {
            let refused = parse_secret_arg(arg).unwrap_err();
            assert!(!refused.contains("hunter2"), "{refused}");
            assert!(refused.contains("shell history"), "{refused}");
        }
        assert!(parse_secret_arg("=-").is_err());
        let parsed = |s: &str| parse_secret_arg(s).unwrap().1;
        assert_eq!(parsed("pw"), SecretSource::Prompt);
        assert_eq!(parsed("pw=-"), SecretSource::Stdin);
        assert_eq!(parsed("pw=@a=b"), SecretSource::File("a=b".into()));
        assert_eq!(parsed("pw=env:PW"), SecretSource::Env("PW".into()));
    }

    /// Kills: a deleted key left in the value, or half of a character; a
    /// value cut at its limit, or with an arrow key's bytes in it.
    #[test]
    fn a_line_is_edited_as_typed_and_never_cut() {
        let typed = |keys: &[u8]| {
            let mut line = Line::default();
            for b in keys {
                match line.press(*b) {
                    Some(Ended::Entered) => return line.text(),
                    Some(Ended::Refused(why)) => return Err(why),
                    None => {}
                }
            }
            panic!("no key ended the line")
        };
        assert_eq!(
            typed("wrong\u{15}pé\u{7f}w\t1\n".as_bytes()).unwrap(),
            "pw\t1"
        );
        assert_eq!(typed(b"\x7fx\r").unwrap(), "x");
        assert_eq!(typed(b"pw\x03").unwrap_err(), "cancelled");
        assert!(typed(b"pw\x1b[D\n").unwrap_err().contains("arrow"));
        let most = vec![b'x'; SECRET_INPUT_MAX_BYTES];
        assert_eq!(
            typed(&[&most[..], b"\n"].concat()).unwrap().len(),
            most.len()
        );
        assert!(typed(&[&most[..], b"x\n"].concat()).is_err());
    }
}
