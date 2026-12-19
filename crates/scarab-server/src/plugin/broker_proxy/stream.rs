//! Streaming an upstream response back to the Plugin: the pump that re-checks
//! the kill switch, the scan that cuts a body holding the credential, and
//! the stream that ends in an error when cut.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::http::header::{self, HeaderMap};
use futures::StreamExt;
use tokio::sync::mpsc;

use crate::plugin::broker_proxy::upstream::contains;
use crate::plugin::broker_proxy::{
    BrokerProxy, Recheck, CREDENTIAL_IN_BODY, KILL_RECHECK_INTERVAL, KILL_RECHECK_TIMEOUT,
    KILL_RECHECK_UNREADABLE_TO_CUT,
};

/// What the Plugin reads: the pumped chunks, then — if the stream was cut
/// or failed — an error, whatever the buffer held. The pump sets `cut`
/// before it drops its sender, so the flag is set by the time the chunks
/// run out: a Plugin that stopped reading and drains the buffer later still
/// ends on an error, never on a clean end it could take for the whole body.
pub(super) fn body_stream(
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    cut: Arc<AtomicBool>,
) -> impl futures::Stream<Item = Result<Bytes, std::io::Error>> {
    let tail = futures::stream::once(async move {
        cut.load(Ordering::SeqCst).then(|| {
            Err(std::io::Error::other(
                "the broker cut this response short (ADR-0072 §10)",
            ))
        })
    })
    .filter_map(std::future::ready);
    tokio_stream::wrappers::ReceiverStream::new(rx).chain(tail)
}

/// Moves one upstream response body to the Plugin, re-checking the kill
/// switch and the binding while it runs.
pub(super) struct Pump {
    pub(super) proxy: Arc<BrokerProxy>,
    pub(super) installation_id: String,
    pub(super) slot: String,
    /// The connection in the slot (ADR 0097 §6): the re-check reads this
    /// one binding, so re-binding `qa` cuts `qa`'s streams and no other's.
    pub(super) connection: String,
    pub(super) credential_ref: String,
    /// The bound credential: a body that holds it is cut before the chunk
    /// that completes it ([`scan_for_credential`]).
    pub(super) credential: Vec<u8>,
    /// Set before the sender drops when the stream did not simply end: the
    /// Plugin's body then ends in an error ([`body_stream`]).
    pub(super) cut: Arc<AtomicBool>,
    /// Unreadable re-checks in a row.
    pub(super) unreadable: AtomicU32,
}

impl Pump {
    /// Returns the bytes delivered and, if the stream did not simply end,
    /// why (`cut: …` for a kill-switch or re-bind cut).
    pub(super) async fn run(
        &self,
        upstream: reqwest::Response,
        tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
    ) -> (u64, Option<&'static str>) {
        let mut body = upstream.bytes_stream();
        let mut recheck = tokio::time::interval_at(
            tokio::time::Instant::now() + KILL_RECHECK_INTERVAL,
            KILL_RECHECK_INTERVAL,
        );
        recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut bytes = 0u64;
        // The tail of what arrived that could be the start of the
        // credential: held back until the next chunk shows it is not.
        let mut held = Vec::new();
        let end = loop {
            tokio::select! {
                _ = recheck.tick() => {
                    if let Err(why) = self.check().await {
                        break Some(self.cut(&tx, why).await);
                    }
                }
                _ = tx.closed() => break None,
                next = body.next() => match next {
                    None => {
                        // The body ended, so what was held back is not the
                        // credential.
                        if held.is_empty() {
                            break None;
                        }
                        let rest = Bytes::from(std::mem::take(&mut held));
                        let len = rest.len() as u64;
                        match self.deliver(&tx, rest, &mut recheck).await {
                            Ok(()) => bytes += len,
                            Err(Some(why)) => break Some(why),
                            Err(None) => {}
                        }
                        break None;
                    }
                    Some(Err(e)) => {
                        tracing::warn!(installation = %self.installation_id, slot = %self.slot,
                            error = %e, "broker: upstream body failed mid-stream");
                        self.cut.store(true, Ordering::SeqCst);
                        send_error(&tx, "the upstream response failed").await;
                        break Some("upstream body error");
                    }
                    Some(Ok(chunk)) => {
                        let Some(ready) = scan_for_credential(&mut held, &chunk, &self.credential)
                        else {
                            break Some(self.cut(&tx, CREDENTIAL_IN_BODY).await);
                        };
                        if ready.is_empty() {
                            continue;
                        }
                        let len = ready.len() as u64;
                        match self.deliver(&tx, ready, &mut recheck).await {
                            Ok(()) => bytes += len,
                            Err(Some(why)) => break Some(why),
                            // The Plugin went away.
                            Err(None) => break None,
                        }
                    }
                },
            }
        };
        (bytes, end)
    }

    /// Hand one chunk to the Plugin. A Plugin that stops reading does not
    /// stop the re-check: while it waits for room, the kill switch is still
    /// read every interval. `Err(None)` = the Plugin went away.
    async fn deliver(
        &self,
        tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
        chunk: Bytes,
        recheck: &mut tokio::time::Interval,
    ) -> Result<(), Option<&'static str>> {
        let mut chunk = Some(chunk);
        loop {
            tokio::select! {
                room = tx.reserve() => {
                    let room = room.map_err(|_| None)?;
                    room.send(Ok(chunk.take().expect("sent once")));
                    return Ok(());
                }
                _ = recheck.tick() => {
                    if let Err(why) = self.check().await {
                        return Err(Some(self.cut(tx, why).await));
                    }
                }
            }
        }
    }

    /// One re-check, bounded by [`KILL_RECHECK_TIMEOUT`]. `Err` = cut now:
    /// the store said stop, or could not say [`KILL_RECHECK_UNREADABLE_TO_CUT`]
    /// times in a row — a kill switch that cannot be read is not proof it is
    /// off, but one slow read is not proof it is on.
    async fn check(&self) -> Result<(), &'static str> {
        let unreadable = match tokio::time::timeout(
            KILL_RECHECK_TIMEOUT,
            self.proxy.still_authorised(
                &self.installation_id,
                &self.slot,
                &self.connection,
                &self.credential_ref,
            ),
        )
        .await
        {
            Ok(Ok(())) => {
                self.unreadable.store(0, Ordering::Relaxed);
                return Ok(());
            }
            Ok(Err(Recheck::Decided(why))) => return Err(why),
            Ok(Err(Recheck::Unreadable(why))) => why,
            Err(_) => "cut: the kill switch re-check timed out",
        };
        let in_a_row = self.unreadable.fetch_add(1, Ordering::Relaxed) + 1;
        if in_a_row >= KILL_RECHECK_UNREADABLE_TO_CUT {
            return Err(unreadable);
        }
        tracing::warn!(installation = %self.installation_id, slot = %self.slot, why = unreadable,
            "broker: a stream re-check could not be read; cut if the next one cannot either");
        Ok(())
    }

    /// End the Plugin's response with an error — an aborted body, never a
    /// clean end it could mistake for the whole response.
    async fn cut(
        &self,
        tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
        why: &'static str,
    ) -> &'static str {
        tracing::warn!(installation = %self.installation_id, slot = %self.slot,
            connection = %self.connection, why, "broker: response stream cut (ADR-0072 §10)");
        self.cut.store(true, Ordering::SeqCst);
        send_error(tx, why).await;
        why
    }
}

/// Does the response declare any coding but `identity`, in any of its
/// `Content-Encoding` headers or any comma-separated value of one? A value
/// that is not text counts as a coding.
pub(super) fn response_is_encoded(headers: &HeaderMap) -> bool {
    headers.get_all(header::CONTENT_ENCODING).iter().any(|v| {
        v.to_str().map_or(true, |v| {
            v.split(',')
                .map(str::trim)
                .any(|coding| !coding.is_empty() && !coding.eq_ignore_ascii_case("identity"))
        })
    })
}

/// Add `chunk` to what was `held` back and return what may go to the
/// Plugin, or `None` if the credential is in it. What is held back is the
/// longest tail that is a start of the credential, so a credential split
/// across chunks is caught and no part of it is sent first; any other tail
/// goes at once, so a watch stream's events are not delayed.
fn scan_for_credential(held: &mut Vec<u8>, chunk: &[u8], credential: &[u8]) -> Option<Bytes> {
    held.extend_from_slice(chunk);
    if contains(held, credential) {
        held.clear();
        return None;
    }
    let longest = credential.len().saturating_sub(1).min(held.len());
    let keep = (1..=longest)
        .rev()
        .find(|&k| held.ends_with(&credential[..k]))
        .unwrap_or(0);
    let ready: Vec<u8> = held.drain(..held.len() - keep).collect();
    Some(Bytes::from(ready))
}

/// Tell a Plugin that is reading why its body ends. Waits briefly for room;
/// a Plugin that stopped reading may not get this message, but its body still
/// ends in an error once it drains the buffer ([`body_stream`]).
async fn send_error(tx: &mpsc::Sender<Result<Bytes, std::io::Error>>, why: &str) {
    let _ = tokio::time::timeout(
        Duration::from_secs(1),
        tx.send(Err(std::io::Error::other(why.to_string()))),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use axum::body::Bytes;

    use axum::http::header::{self, HeaderMap, HeaderValue};

    use futures::StreamExt;
    use tokio::sync::mpsc;

    use super::*;

    use crate::plugin::broker_proxy::STREAM_BUFFER_CHUNKS;

    /// git-bug 4711823 (3): a credential in the body is caught however the
    /// chunks split it, and no part of it is handed on first; a tail that
    /// only looks like its start is handed on once the next chunk shows it
    /// is not.
    #[test]
    fn a_credential_in_the_body_is_caught_across_chunks() {
        let credential = b"argo-api-token-s3cr3t";
        let body = b"{\"token\":\"argo-api-token-s3cr3t\"}";
        for split in 1..body.len() {
            for second in split..body.len() {
                let mut held = Vec::new();
                let mut sent = Vec::new();
                let mut caught = false;
                for chunk in [&body[..split], &body[split..second], &body[second..]] {
                    match scan_for_credential(&mut held, chunk, credential) {
                        Some(ready) => sent.extend_from_slice(&ready),
                        None => {
                            caught = true;
                            break;
                        }
                    }
                }
                assert!(caught, "split at {split} and {second}");
                assert!(
                    b"{\"token\":\"".starts_with(&sent),
                    "split at {split} and {second}: sent {:?}",
                    String::from_utf8_lossy(&sent)
                );
            }
        }

        // `argo-` might start the credential; `argo-cd` does not.
        let mut held = Vec::new();
        let first = scan_for_credential(&mut held, b"{\"app\":\"argo-", credential).unwrap();
        assert_eq!(&first[..], b"{\"app\":\"");
        let second = scan_for_credential(&mut held, b"cd\"}\n", credential).unwrap();
        assert_eq!(&second[..], b"argo-cd\"}\n");
        assert!(held.is_empty());
    }

    /// git-bug 4711823 (3): every Content-Encoding header and every value
    /// in one is checked.
    #[test]
    fn every_content_encoding_value_is_checked() {
        let headers = |values: &[&'static str]| {
            let mut h = HeaderMap::new();
            for v in values {
                h.append(header::CONTENT_ENCODING, HeaderValue::from_static(v));
            }
            h
        };
        assert!(!response_is_encoded(&headers(&[])));
        assert!(!response_is_encoded(&headers(&["identity"])));
        assert!(!response_is_encoded(&headers(&["Identity"])));
        assert!(response_is_encoded(&headers(&["gzip"])));
        assert!(response_is_encoded(&headers(&["identity", "gzip"])));
        assert!(response_is_encoded(&headers(&["identity, gzip"])));
        assert!(response_is_encoded(&headers(&["br"])));
    }

    /// The cut flag decides how the body ends, whatever was buffered: a
    /// Plugin that drains the buffer after a cut still ends on an error.
    #[tokio::test]
    async fn a_cut_stream_ends_in_an_error_after_the_buffer_drains() {
        for was_cut in [false, true] {
            let (tx, rx) = mpsc::channel(STREAM_BUFFER_CHUNKS);
            for _ in 0..STREAM_BUFFER_CHUNKS {
                tx.try_send(Ok(Bytes::from_static(b"x"))).unwrap();
            }
            let cut = Arc::new(AtomicBool::new(false));
            cut.store(was_cut, Ordering::SeqCst);
            drop(tx);
            let items: Vec<_> = body_stream(rx, cut).collect().await;
            assert_eq!(
                items.iter().filter(|i| i.is_ok()).count(),
                STREAM_BUFFER_CHUNKS
            );
            assert_eq!(
                items.last().is_some_and(Result::is_err),
                was_cut,
                "cut = {was_cut}"
            );
        }
    }
}
