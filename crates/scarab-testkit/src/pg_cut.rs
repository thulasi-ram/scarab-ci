//! A proxy in front of Postgres that loses the answer to one write.
//!
//! A server that sends a COMMIT and then loses its connection cannot tell
//! whether the COMMIT applied. [`PgCut`] makes that happen on purpose: it
//! passes everything through, counts the writes Postgres commits, and for the
//! write a test picked it keeps the answer and closes both connections. The
//! write is in the database and the caller sees an error.
//!
//! It reads the framing of what Postgres sends and no SQL. Every message
//! after the connection is a type byte and a length, and `ReadyForQuery` ends
//! an exchange. A write is an exchange that ended outside a transaction with
//! a `COMMIT`, or with an `INSERT`, `UPDATE` or `DELETE` of at least one row
//! that ran outside one. A `WITH` query that writes and ends in a `SELECT` is
//! tagged `SELECT` and is not counted.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

/// How much of what the client sent [`PgCut::lost`] shows.
const SENT_SHOWN: usize = 2_000;

/// A Postgres proxy that loses the answer to the write a test picks. Give the
/// pool behind [`url`](Self::url) one connection: write `n` is then the same
/// write in every run of the same work.
pub struct PgCut {
    url: String,
    shared: Arc<Shared>,
    accept: JoinHandle<()>,
}

#[derive(Default)]
struct Shared {
    /// Writes Postgres committed since the last [`PgCut::arm`].
    writes: AtomicU32,
    /// The write whose answer is lost, counted from 1. 0 = none.
    lose: AtomicU32,
    lost: Mutex<Option<String>>,
}

impl PgCut {
    /// A proxy on a free local port in front of the server and database
    /// `url` names. It loses nothing until [`arm`](Self::arm).
    pub async fn before(url: &str) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("bind the proxy");
        let port = listener.local_addr().expect("the proxy's port").port();
        let (server, url) = through(url, port);
        let shared = Arc::new(Shared::default());
        let accept = tokio::spawn({
            let shared = shared.clone();
            async move {
                // Dropped with this task, which closes every connection.
                let mut open = JoinSet::new();
                while let Ok((client, _)) = listener.accept().await {
                    open.spawn(relay(client, server.clone(), shared.clone()));
                }
            }
        });
        Self {
            url,
            shared,
            accept,
        }
    }

    /// The database's URL through the proxy, without TLS, which would hide
    /// the framing.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Count writes from zero and lose the answer to the `n`-th. `n` = 0
    /// counts and loses none.
    pub fn arm(&self, n: u32) {
        self.shared.lost.lock().unwrap().take();
        self.shared.writes.store(0, Ordering::SeqCst);
        self.shared.lose.store(n, Ordering::SeqCst);
    }

    /// Writes committed since the last [`arm`](Self::arm).
    pub fn writes(&self) -> u32 {
        self.shared.writes.load(Ordering::SeqCst)
    }

    /// The write whose answer was lost, for a failure text: its command tag
    /// and the end of what the client had sent since it was last idle.
    pub fn lost(&self) -> Option<String> {
        self.shared.lost.lock().unwrap().clone()
    }
}

impl Drop for PgCut {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// One client connection. Both sockets close when this returns.
async fn relay(client: TcpStream, server: String, shared: Arc<Shared>) {
    let Ok(server) = TcpStream::connect(&server).await else {
        return;
    };
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    let (from_client, to_client) = client.into_split();
    let (from_server, to_server) = server.into_split();
    let sent = Mutex::new(Vec::new());
    tokio::select! {
        _ = requests(from_client, to_server, &sent) => {}
        _ = answers(from_server, to_client, &sent, &shared) => {}
    }
}

/// Client to Postgres, unread, keeping a copy of what the client sent.
async fn requests(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    sent: &Mutex<Vec<u8>>,
) -> std::io::Result<()> {
    let mut buf = vec![0; 16 * 1024];
    loop {
        let n = from.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        sent.lock().unwrap().extend_from_slice(&buf[..n]);
        to.write_all(&buf[..n]).await?;
    }
}

/// Postgres to client, one exchange at a time: what Postgres sends is held
/// until its `ReadyForQuery`, so a caller never sees the rows of a write
/// whose answer is lost. A notification (`NOTIFY`) or notice that Postgres
/// sends to an idle connection is held too, until the next `ReadyForQuery`:
/// a test that listens through the proxy hears nothing until the connection
/// makes its next query.
async fn answers(
    from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    sent: &Mutex<Vec<u8>>,
    shared: &Shared,
) -> std::io::Result<()> {
    let mut from = BufReader::new(from);
    let mut held: Vec<u8> = Vec::new();
    // The transaction status of the last ReadyForQuery. `None` until the
    // first: signing in is an exchange of its own, passed on as it comes.
    let mut status: Option<u8> = None;
    let mut wrote: Option<String> = None;
    let mut failed = false;
    loop {
        let mut head = [0; 5];
        from.read_exact(&mut head).await?;
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
        let mut body = vec![0; len.saturating_sub(4)];
        from.read_exact(&mut body).await?;
        held.extend_from_slice(&head);
        held.extend_from_slice(&body);
        let mut done = status.is_none();
        match head[0] {
            b'C' => {
                let tag = String::from_utf8_lossy(&body)
                    .trim_end_matches('\0')
                    .to_string();
                if is_write(&tag, status == Some(b'I')) {
                    wrote = Some(tag);
                }
            }
            b'E' => failed = true,
            b'Z' => {
                done = true;
                status = body.first().copied();
                let idle = status == Some(b'I');
                let write = wrote.take().filter(|_| idle && !failed);
                failed = false;
                if let Some(tag) = write {
                    let n = shared.writes.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == shared.lose.load(Ordering::SeqCst) {
                        *shared.lost.lock().unwrap() =
                            Some(format!("{tag}, after {}", printable(&sent.lock().unwrap())));
                        return Ok(());
                    }
                }
                if idle {
                    sent.lock().unwrap().clear();
                }
            }
            // COPY FROM: Postgres waits for the client now.
            b'G' => done = true,
            _ => {}
        }
        if done {
            to.write_all(&held).await?;
            held.clear();
        }
    }
}

/// Whether a `CommandComplete` with `tag` ends a write. `alone`: the command
/// started outside a transaction, so it commits by itself.
fn is_write(tag: &str, alone: bool) -> bool {
    let mut words = tag.split(' ');
    match words.next() {
        Some("COMMIT") => true,
        Some("INSERT" | "UPDATE" | "DELETE") => alone && words.next_back() != Some("0"),
        _ => false,
    }
}

/// The end of `sent`, with each run of bytes that are not text as one space.
fn printable(sent: &[u8]) -> String {
    let end = &sent[sent.len().saturating_sub(SENT_SHOWN)..];
    end.split(|b| !(b' '..=b'~').contains(b))
        .filter(|text| !text.is_empty())
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The `host:port` that `url` names, and `url` with the proxy's `port` in its
/// place and TLS off.
fn through(url: &str, port: u16) -> (String, String) {
    let (scheme, rest) = url.split_once("://").expect("a postgres:// URL");
    let (base, query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, database) = base.split_once('/').expect("the URL names a database");
    let (user, host) = match authority.rsplit_once('@') {
        Some((user, host)) => (format!("{user}@"), host),
        None => (String::new(), authority),
    };
    let server = if host.contains(':') {
        host.to_string()
    } else {
        format!("{host}:5432")
    };
    let query: String = query
        .split('&')
        .filter(|p| !p.is_empty() && !p.starts_with("sslmode="))
        .map(|p| format!("{p}&"))
        .collect();
    let url = format!("{scheme}://{user}127.0.0.1:{port}/{database}?{query}sslmode=disable");
    (server, url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_is_a_commit_or_a_lone_change_of_a_row() {
        for (tag, alone, write) in [
            ("COMMIT", false, true),
            ("INSERT 0 1", true, true),
            ("UPDATE 3", true, true),
            ("DELETE 1", true, true),
            ("INSERT 0 1", false, false),
            ("INSERT 0 0", true, false),
            ("UPDATE 0", true, false),
            ("UPDATE 10", true, true),
            ("SELECT 1", true, false),
            ("BEGIN", true, false),
            ("ROLLBACK", false, false),
        ] {
            assert_eq!(is_write(tag, alone), write, "{tag}, alone: {alone}");
        }
    }

    #[test]
    fn the_url_goes_through_the_proxy_without_tls() {
        for (url, server, proxied) in [
            (
                "postgres://u:p@db.test:5433/scarab",
                "db.test:5433",
                "postgres://u:p@127.0.0.1:7/scarab?sslmode=disable",
            ),
            (
                "postgres://u:p@db.test/scarab?sslmode=require&application_name=t",
                "db.test:5432",
                "postgres://u:p@127.0.0.1:7/scarab?application_name=t&sslmode=disable",
            ),
        ] {
            assert_eq!(through(url, 7), (server.to_string(), proxied.to_string()));
        }
    }
}
