//! `scarab-credential-server`: see the library docs.
//!
//! ```text
//! scarab-credential-server --port 29090 --token-file /scarab/identity/.server-token \
//!     --serve aws=/scarab/identity/aws/credentials.json
//! scarab-credential-server probe --port 29090
//! ```
//!
//! `probe` is the Pod's startup probe: it asks the server in the same
//! container for [`HEALTH_PATH`] and exits 0 on a `200`. An `httpGet` probe
//! cannot do it, as the kubelet sends that to the Pod's IP and the server
//! listens on `127.0.0.1` only.

use std::convert::Infallible;
use std::net::Ipv4Addr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use scarab_credential_server::{respond, Served, HEALTH_PATH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::signal::unix::{signal, SignalKind};

const NAME: &str = "scarab-credential-server";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("probe") {
        args.remove(0);
        return probe(args).await;
    }
    let served = match Served::from_args(args) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("{NAME}: {e}");
            return ExitCode::from(2);
        }
    };
    let listener = match TcpListener::bind((Ipv4Addr::LOCALHOST, served.port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("{NAME}: cannot listen on 127.0.0.1:{}: {e}", served.port);
            return ExitCode::FAILURE;
        }
    };
    // PID 1 in its container: without a handler SIGTERM is ignored, and the
    // Pod would wait out its grace period at the end of every Step.
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{NAME}: cannot handle SIGTERM: {e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!(
        "{NAME}: listening on 127.0.0.1:{}, serving {}",
        served.port,
        served.files.keys().cloned().collect::<Vec<_>>().join(", ")
    );
    loop {
        tokio::select! {
            _ = terminate.recv() => return ExitCode::SUCCESS,
            accepted = listener.accept() => {
                let stream = match accepted {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        // Out of file descriptors, most likely: wait for
                        // some to close rather than spin.
                        eprintln!("{NAME}: accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let served = served.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req| {
                        let served = served.clone();
                        async move { Ok::<_, Infallible>(respond(&served, &req).await) }
                    });
                    // A connection that breaks is the caller's to retry.
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        }
    }
}

/// Ask the server on `--port <port>` for [`HEALTH_PATH`]: exit 0 on a `200`
/// within two seconds, 1 otherwise.
async fn probe(args: Vec<String>) -> ExitCode {
    let port = match args.as_slice() {
        [flag, port] if flag == "--port" => port.parse::<u16>().ok(),
        _ => None,
    };
    let Some(port) = port else {
        eprintln!("{NAME}: usage: {NAME} probe --port <port>");
        return ExitCode::from(2);
    };
    let ask = async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        stream
            .write_all(
                format!(
                    "GET {HEALTH_PATH} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let mut head = [0u8; 12];
        stream.read_exact(&mut head).await?;
        Ok::<_, std::io::Error>(head)
    };
    match tokio::time::timeout(Duration::from_secs(2), ask).await {
        Ok(Ok(head)) if head.starts_with(b"HTTP/1.1 200") => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}
