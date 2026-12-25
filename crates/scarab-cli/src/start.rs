//! The dispatch of `scarab run`: sent with an idempotency key, and sent again
//! when its answer was lost.
//!
//! The server starts one Run for a key, so the same request sent again is
//! answered with the Run the first one started. A server from before
//! idempotency keys ignores the header and would start a second Run. So after
//! a lost answer the CLI reads `GET /v1/about`, and sends again only when that
//! says `idempotent_starts`.

use std::time::Duration;

use reqwest::header::RETRY_AFTER;
use serde_json::Value;

use crate::resend::{self, EXIT_UNKNOWN, MAX_SENDS};
use crate::security;

/// How long one read of `GET /v1/about` may take.
const ABOUT_TIMEOUT: Duration = Duration::from_secs(10);

/// `--idempotency-key`: what the server takes, checked before a file is
/// uploaded for a request that cannot be sent.
pub fn parse_key(s: &str) -> Result<String, String> {
    if (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()) {
        Ok(s.to_string())
    } else {
        Err("give 1 to 128 visible ASCII characters, with no space".into())
    }
}

/// Send the dispatch with `send`, which posts the same body and the same
/// `key` each time, and answer the exit code. `about` is `GET /v1/about` of
/// the server at `base`.
pub async fn run(
    send: impl AsyncFn() -> reqwest::Result<reqwest::Response>,
    about: reqwest::RequestBuilder,
    base: &str,
    key: &str,
    pause: &resend::Pause,
) -> i32 {
    // Whether the server starts one Run for a key, once it has said so.
    let mut one_run = None;
    let mut asked: Option<String> = None;
    for sent in 1..=MAX_SENDS {
        // From the second try on, an earlier one may have started the Run.
        let again = sent > 1;
        if again {
            pause.after(sent - 1, asked.take().as_deref()).await;
            if one_run.is_none() {
                one_run = starts_one_run_per_key(&about).await;
            }
            match one_run {
                Some(true) => eprintln!("run: sending the same request again"),
                Some(false) => break,
                // The server is not back yet.
                None => continue,
            }
        }
        let (status, text) = match read(send().await, &mut asked).await {
            Ok(answer) => answer,
            Err(e) => {
                eprintln!("error: the dispatch request failed: {e}");
                if !again && !resend::error_leaves_open(&e) {
                    return 1;
                }
                continue;
            }
        };
        let answer: Value = serde_json::from_str(&text).unwrap_or_default();
        match (status, answer["code"].as_str()) {
            (200..=299, _) => match answer["id"].as_str() {
                Some(id) => return started(id, &answer),
                // Not the server's answer: a login page of a proxy, say.
                None => eprintln!("error: the dispatch was answered {status}, with no Run in it"),
            },
            // Only a server that takes keys says this.
            (409, Some("idempotency_key_in_progress")) => {
                one_run = Some(true);
                eprintln!("run: {}", words(&answer));
            }
            (409, Some("idempotency_key_reused")) => {
                eprintln!("dispatch refused: {}", words(&answer));
                if let Some(run) = answer["run"].as_str() {
                    eprintln!(
                        "The key `{key}` belongs to Run {}.",
                        security::sanitize(run)
                    );
                }
                return 1;
            }
            _ => {
                security::print_failure("dispatch", base, status, &text);
                if !resend::status_leaves_open(status) {
                    // The server looks the key up before it refuses the
                    // request itself, so then no Run has it. It checks who
                    // asks, and how often, before that.
                    let no_run = !again || matches!(status, 400 | 409 | 422);
                    return if no_run { 1 } else { unknown(key, one_run) };
                }
            }
        }
    }
    unknown(key, one_run)
}

/// The status and body of an answer, with its `Retry-After` put in `asked`.
/// An answer whose body was cut off is an error.
async fn read(
    answer: reqwest::Result<reqwest::Response>,
    asked: &mut Option<String>,
) -> reqwest::Result<(u16, String)> {
    let answer = answer?;
    *asked = answer
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    Ok((answer.status().as_u16(), answer.text().await?))
}

/// Whether `about` says the server starts one Run for a key. `None` when it
/// could not be read now and may be later.
async fn starts_one_run_per_key(about: &reqwest::RequestBuilder) -> Option<bool> {
    let answer = about
        .try_clone()?
        .timeout(ABOUT_TIMEOUT)
        .send()
        .await
        .ok()?;
    let status = answer.status();
    if status.is_client_error() {
        eprintln!(
            "run: `GET /v1/about` was answered {}, so the request is not sent again (an API \
             token needs `server.read` for it)",
            status.as_u16()
        );
        return Some(false);
    }
    let about: Value = answer.error_for_status().ok()?.json().await.ok()?;
    Some(about["idempotent_starts"] == true)
}

/// The Run `id` is started: its id on stdout. When an earlier request with
/// the key started it, stderr says so, and a Run that did not succeed is
/// exit 1.
fn started(id: &str, answer: &Value) -> i32 {
    println!("{id}");
    if answer["already_started"] != true {
        return 0;
    }
    let mut said = "already started".to_string();
    if let Some(at) = answer["created_at"].as_i64() {
        said += &format!(" on {}", security::fmt_ms(at));
    }
    // Absent for a caller who may start a Run and not read it.
    let status = answer["status"].as_str();
    if let Some(status) = status {
        said += &format!(", now {}", security::sanitize(status));
    }
    eprintln!("{said}");
    let ended_badly = matches!(status, Some("failed" | "cancelled" | "dead_lettered"));
    i32::from(ended_badly)
}

/// The `message` of a JSON refusal.
fn words(answer: &Value) -> String {
    security::sanitize(answer["message"].as_str().unwrap_or_default())
}

/// The server may have started the Run, and the CLI cannot tell.
fn unknown(key: &str, one_run: Option<bool>) -> i32 {
    if one_run == Some(true) {
        eprintln!(
            "error: the server may have started the Run. To send the same request again without \
             starting a second Run, add `--idempotency-key {key}` to the command."
        );
    } else {
        eprintln!(
            "error: the server may have started the Run. Look at the repository's Runs before \
             you run the command again. If the server is 0.31 or later, add `--idempotency-key \
             {key}` to it, and no second Run starts."
        );
    }
    EXIT_UNKNOWN
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_what_the_server_takes() {
        let longest = "k".repeat(128);
        for key in ["release-1.4", "!", longest.as_str()] {
            assert_eq!(parse_key(key).as_deref(), Ok(key));
        }
        let too_long = "k".repeat(129);
        for key in ["", "release 1.4", "tab\t", "café", too_long.as_str()] {
            assert!(parse_key(key).is_err(), "{key:?}");
        }
    }
}
