//! One signed POST to the receiver, and what its answer means. The headers are
//! those of Standard Webhooks 1.0.0, so a receiver can check them with a
//! library it already has.

use std::time::Duration;

use base64::Engine;
use hmac::{Hmac, Mac};
use reqwest::header::{HeaderMap, CONTENT_TYPE, RETRY_AFTER};
use sha2::Sha256;

use crate::base::config::{EventWebhook, Redacted, SigningKey};

/// How long one request may take. Under the relay's lease, which is renewed
/// before each one.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How much of an answer is read, and thrown away: enough for the connection
/// to be used again after an ordinary answer.
const ANSWER_LIMIT: usize = 16 * 1024;

pub(super) struct Receiver {
    client: reqwest::Client,
    url: Redacted,
    keys: Vec<SigningKey>,
}

/// What came back. Nothing of the answer but its status and `Retry-After` goes
/// any further.
#[derive(Debug)]
pub(super) enum Answer {
    /// 2xx.
    Accepted,
    /// Any other status, a redirect too.
    Refused {
        status: u16,
        /// Only of a status that says "later".
        retry_after: Option<Duration>,
    },
    /// Why there was none, without the address.
    None(String),
}

impl Answer {
    /// Does it say that the event itself is not wanted? A 4xx does, but for
    /// "too slow" and "too many". A 5xx or a redirect is a receiver in trouble.
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            Answer::Refused {
                status: 400..=499,
                ..
            }
        ) && !matches!(
            self,
            Answer::Refused {
                status: 408 | 429,
                ..
            }
        )
    }
}

impl Receiver {
    pub fn new(webhook: &EventWebhook) -> Result<Self, String> {
        let mut client = reqwest::Client::builder()
            .user_agent("scarab")
            // The address the operator set is the only one that gets events.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT);
        if webhook.url.expose().starts_with("http:") {
            // Plain http is for an address inside the cluster. A proxy would
            // carry it out, readable.
            client = client.no_proxy();
        }
        let client = client.build().map_err(|e| innermost(&e))?;
        Ok(Self {
            client,
            url: webhook.url.clone(),
            keys: webhook.keys.clone(),
        })
    }

    /// Send `body` as the event `id`, signed at `now_ms`.
    pub async fn send(&self, id: &str, body: &str, now_ms: i64) -> Answer {
        let timestamp = now_ms / 1000;
        let sent = self
            .client
            .post(self.url.expose())
            .header(CONTENT_TYPE, "application/cloudevents+json; charset=UTF-8")
            .header("webhook-id", id)
            .header("webhook-timestamp", timestamp.to_string())
            .header("webhook-signature", sign(&self.keys, id, timestamp, body))
            .body(body.to_string())
            .send()
            .await;
        let mut answer = match sent {
            Ok(answer) => answer,
            Err(e) if e.is_timeout() => return Answer::None("no answer in time".into()),
            Err(e) => return Answer::None(innermost(&e.without_url())),
        };
        let mut read = 0;
        while read < ANSWER_LIMIT {
            match answer.chunk().await {
                Ok(Some(chunk)) => read += chunk.len(),
                Ok(None) | Err(_) => break,
            }
        }
        let status = answer.status();
        if status.is_success() {
            return Answer::Accepted;
        }
        let status = status.as_u16();
        Answer::Refused {
            status,
            retry_after: retry_after(status, answer.headers()),
        }
    }
}

/// How long the receiver asks to be left alone. Only a status that says "later"
/// is asked, and only a number of seconds is read, not a date.
fn retry_after(status: u16, headers: &HeaderMap) -> Option<Duration> {
    if !matches!(status, 429 | 502 | 503 | 504) {
        return None;
    }
    let seconds = headers.get(RETRY_AFTER)?.to_str().ok()?.trim().parse();
    seconds.ok().map(Duration::from_secs)
}

/// `webhook-signature`: one signature for each key, so a receiver that knows
/// either the old or the new one can check it.
fn sign(keys: &[SigningKey], id: &str, timestamp: i64, body: &str) -> String {
    let signed = keys.iter().map(|key| {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(key.expose()).expect("HMAC takes a key of any length");
        mac.update(format!("{id}.{timestamp}.{body}").as_bytes());
        let mac = mac.finalize().into_bytes();
        format!(
            "v1,{}",
            base64::engine::general_purpose::STANDARD.encode(mac)
        )
    });
    signed.collect::<Vec<_>>().join(" ")
}

/// The cause at the bottom of `error`: "invalid peer certificate" or
/// "connection refused", where the top only says that the request failed.
fn innermost(error: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string().chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a header that delays an event the receiver refuses, and one that
    /// is not a number taken for zero.
    #[test]
    fn only_later_answers_are_asked_when_to_come_back() {
        for (status, value, seconds) in [
            (429, "120", Some(120)),
            (503, " 7 ", Some(7)),
            (400, "120", None),
            (429, "-1", None),
            (429, "Wed, 30 Dec 2026 07:28:00 GMT", None),
        ] {
            let headers = HeaderMap::from_iter([(RETRY_AFTER, value.parse().unwrap())]);
            let asked = retry_after(status, &headers);
            assert_eq!(asked, seconds.map(Duration::from_secs), "{status} {value}");
        }
    }

    /// The key, the message and the signature are the example of the Standard
    /// Webhooks specification. Kills: a key used as text, another order of the
    /// signed parts, one signature while two keys are set.
    #[test]
    fn a_signature_is_the_one_standard_webhooks_gives() {
        let published = SigningKey::parse("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw").unwrap();
        let new = SigningKey::parse(&format!("whsec_{}", "A".repeat(32))).unwrap();
        let sign = |keys: &[SigningKey]| {
            let id = "msg_p5jXN8AQM9LWM0D4loKWxJek";
            sign(keys, id, 1_614_265_330, r#"{"test": 2432232314}"#)
        };
        let expected = "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=";
        assert_eq!(sign(std::slice::from_ref(&published)), expected);
        let both = sign(&[new.clone(), published]);
        assert_eq!(both, format!("{} {expected}", sign(&[new])));
    }
}
