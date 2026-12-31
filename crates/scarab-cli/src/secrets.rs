//! `scarab run --secret`: the value of a `type: secret` input (ADR 0108).
//!
//! `--secret new_password` asks for it on the terminal without showing it;
//! `=@<path>` reads a file, `=-` reads stdin and `=env:<NAME>` an environment
//! variable. The value itself is never an argument: it would stay in the
//! shell history and in the process list. A file and stdin are sent as they
//! are, a line break at the end included.
//!
//! Every check that can fail on the client runs before the dispatch, and no
//! message has a word of a value.

use std::io::{BufRead, IsTerminal, Read, Write};
use std::path::PathBuf;

use scarab_pipeline::params::secret_input_value;
use scarab_pipeline::{ParamSpec, SECRET_INPUT_MAX_BYTES};
use serde_json::{json, Value};

use crate::files::{input, type_of};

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
/// every value, and answer each as the dispatch takes it (`{"secret": …}`).
/// The error is the line to print after `error: `.
pub fn read(
    iface: &Value,
    params: &[(String, String)],
    secrets: &[(String, SecretSource)],
) -> Result<Vec<(String, Value)>, String> {
    for (name, _) in params {
        if input(iface, name).is_some_and(|p| type_of(p) == "secret") {
            return Err(format!(
                "`{name}` is a secret input: give it with `--secret {name}`, which asks for it. \
                 `--param` would leave it in the shell history"
            ));
        }
    }
    let mut specs: Vec<ParamSpec> = Vec::with_capacity(secrets.len());
    for (name, _) in secrets {
        let Some(p) = input(iface, name) else {
            return Err(format!("the pipeline has no input `{name}`"));
        };
        if type_of(p) != "secret" {
            return Err(format!(
                "`{name}` is a `{}` input, not a secret",
                type_of(p)
            ));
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
        let text = read_one(name, source)?;
        let value = json!({ "secret": &text });
        secret_input_value(spec, &value).map_err(|why| format!("`{name}`: {why}"))?;
        // `echo … | scarab run` adds one that nobody typed.
        if text.ends_with('\n') && !text.trim_end().contains('\n') {
            eprintln!("note: `{name}` ends with a line break, which is sent as part of it");
        }
        values.push((name.clone(), value));
    }
    Ok(values)
}

fn read_one(name: &str, source: &SecretSource) -> Result<String, String> {
    match source {
        SecretSource::Prompt => ask(name).map_err(|why| format!("`{name}`: {why}")),
        SecretSource::File(path) => {
            let file = std::fs::File::open(path)
                .map_err(|e| format!("`{name}`: cannot read `{}`: {e}", path.display()))?;
            bounded(name, file)
        }
        SecretSource::Stdin => bounded(name, std::io::stdin().lock()),
        SecretSource::Env(var) => std::env::var(var).map_err(|e| match e {
            std::env::VarError::NotPresent => format!("`{name}`: `{var}` is not set"),
            std::env::VarError::NotUnicode(_) => format!("`{name}`: `{var}` is not UTF-8 text"),
        }),
    }
}

/// All of `from`, read no further than one byte past what an input takes, so
/// the check of its size refuses a longer one.
fn bounded(name: &str, from: impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    from.take(SECRET_INPUT_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("`{name}`: cannot read the value: {e}"))?;
    if bytes.len() > SECRET_INPUT_MAX_BYTES {
        return Err(format!(
            "`{name}`: longer than the {SECRET_INPUT_MAX_BYTES} bytes a secret input takes"
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("`{name}`: the value is not UTF-8 text"))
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
    let line = {
        let _hidden = Hidden::start()?;
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| format!("cannot read the value: {e}"))?;
        line
    };
    eprintln!();
    let line = line.strip_suffix('\n').unwrap_or(&line);
    Ok(line.strip_suffix('\r').unwrap_or(line).to_string())
}

/// While it lives, the terminal does not show what is typed.
#[cfg(unix)]
struct Hidden(libc::termios);

#[cfg(unix)]
impl Hidden {
    fn start() -> Result<Self, String> {
        let cannot = || {
            let why = std::io::Error::last_os_error();
            format!("cannot hide what is typed, so nothing was asked: {why}")
        };
        // SAFETY: `was` is a plain C struct that `tcgetattr` fills before it
        // is read; both calls take the process's own stdin.
        unsafe {
            let mut was: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut was) != 0 {
                return Err(cannot());
            }
            let mut hidden = was;
            hidden.c_lflag &= !libc::ECHO;
            if libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &hidden) != 0 {
                return Err(cannot());
            }
            Ok(Self(was))
        }
    }
}

#[cfg(unix)]
impl Drop for Hidden {
    fn drop(&mut self) {
        // SAFETY: restores the settings `start` read from the same terminal.
        unsafe {
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0);
        }
    }
}

#[cfg(not(unix))]
struct Hidden;

#[cfg(not(unix))]
impl Hidden {
    fn start() -> Result<Self, String> {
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
}
