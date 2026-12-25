//! A stub of the server for the tests of a lost answer (`rerun.rs`,
//! `start.rs`): it answers each request as the test says, or closes the
//! connection, which the real server in process cannot be told to do.
// Each test binary uses a part of it.
#![allow(dead_code)]

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// One request, read whole.
pub struct Request {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
    pub body: String,
}

impl Request {
    /// The value of the header `name`, in any case.
    pub fn header(&self, name: &str) -> Option<String> {
        let (_, value) = self
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))?;
        Some(value.clone())
    }

    /// `None` when the client went away first.
    async fn read(stream: &mut TcpStream) -> Option<Self> {
        let mut bytes = Vec::new();
        let head_len = loop {
            if let Some(at) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            more(stream, &mut bytes).await?;
        };
        let head = String::from_utf8(bytes[..head_len].to_vec()).unwrap();
        let mut lines = head.lines();
        let mut words = lines.next().unwrap().split_whitespace();
        let mut request = Request {
            method: words.next().unwrap().into(),
            path: words.next().unwrap().into(),
            headers: lines
                .filter_map(|line| line.split_once(':'))
                .map(|(n, v)| (n.to_string(), v.trim().to_string()))
                .collect(),
            body: String::new(),
        };
        let length = request.header("content-length");
        let length: usize = length.map_or(0, |l| l.parse().unwrap());
        while bytes.len() < head_len + length {
            more(stream, &mut bytes).await?;
        }
        request.body = String::from_utf8(bytes.split_off(head_len)).unwrap();
        Some(request)
    }
}

async fn more(stream: &mut TcpStream, bytes: &mut Vec<u8>) -> Option<()> {
    let mut buf = [0; 4096];
    let n = stream.read(&mut buf).await.ok().filter(|n| *n > 0)?;
    bytes.extend_from_slice(&buf[..n]);
    Some(())
}

/// What the stub writes back before it closes the connection.
#[derive(Debug, Clone)]
pub struct Reply(String);

impl Reply {
    pub fn new(status: u16, kind: &str, body: &str) -> Self {
        Self::with_header(status, kind, "", body)
    }

    pub fn json(status: u16, body: Value) -> Self {
        Self::new(status, "application/json", &body.to_string())
    }

    /// [`Reply::new`] with one more header line, `name: value\r\n`.
    pub fn with_header(status: u16, kind: &str, line: &str, body: &str) -> Self {
        Reply(format!(
            "HTTP/1.1 {status} x\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n{line}\
             connection: close\r\n\r\n{body}",
            body.len()
        ))
    }

    /// Nothing: the connection closes without an answer.
    pub fn close() -> Self {
        Reply(String::new())
    }

    /// The head of an answer, and a body that is cut off.
    pub fn cut_off(status: u16) -> Self {
        Reply(format!(
            "HTTP/1.1 {status} x\r\ncontent-type: application/json\r\ncontent-length: 100\r\n\r\n{{"
        ))
    }
}

/// Serve on a port of its own, one request per connection, answered by
/// `answer`: the server's URL, and the task to abort at the end.
pub async fn serve(
    mut answer: impl FnMut(Request) -> Reply + Send + 'static,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            if let Some(request) = Request::read(&mut stream).await {
                let Reply(bytes) = answer(request);
                let _ = stream.write_all(bytes.as_bytes()).await;
            }
        }
    });
    (url, task)
}
