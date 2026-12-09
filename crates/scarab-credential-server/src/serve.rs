//! The accept loop, bounded so that another container in the Pod cannot
//! use the server up. Every container in a Pod shares its loopback, so a
//! service container can connect as often as it likes; the server runs
//! under a 32 MiB memory limit, and if it dies the Step fails.
//!
//! - at most [`Limits::max_connections`] connections at once: one past that
//!   is closed as soon as it is accepted;
//! - a connection that has not sent its whole request head within
//!   [`Limits::header_read_timeout`] is closed;
//! - one request per connection (no keep-alive), its head at most
//!   [`MAX_BUF_SIZE`] bytes;
//! - a connection still open after [`Limits::connection_deadline`] is
//!   closed, whatever it is doing.

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

use crate::{respond, Served};

/// The read buffer of one connection: the smallest hyper takes. A request
/// head larger than this is refused. A credential request is a few hundred
/// bytes.
pub const MAX_BUF_SIZE: usize = 8192;

/// How far the server lets callers go.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_connections: usize,
    pub header_read_timeout: Duration,
    pub connection_deadline: Duration,
}

impl Default for Limits {
    /// 32 connections; 2 s for a request head; 10 s for a connection. An
    /// SDK asks once every few minutes, over loopback.
    fn default() -> Self {
        Self {
            max_connections: 32,
            header_read_timeout: Duration::from_secs(2),
            connection_deadline: Duration::from_secs(10),
        }
    }
}

/// Accept connections on `listener` and answer each with [`respond`] under
/// `limits`, until `shutdown` completes.
pub async fn serve(
    listener: TcpListener,
    served: Arc<Served>,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
) {
    let open = Arc::new(Semaphore::new(limits.max_connections));
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(limits.header_read_timeout)
        .max_buf_size(MAX_BUF_SIZE)
        .keep_alive(false);
    let builder = Arc::new(builder);
    tokio::pin!(shutdown);
    loop {
        let stream = tokio::select! {
            () = &mut shutdown => return,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(e) => {
                    // Out of file descriptors, most likely: wait for some to
                    // close rather than spin.
                    eprintln!("scarab-credential-server: accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        // Full: close it now. A caller that is refused retries.
        let Ok(permit) = open.clone().try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let served = served.clone();
        let builder = builder.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| {
                let served = served.clone();
                async move { Ok::<_, Infallible>(respond(&served, &req).await) }
            });
            // A connection that breaks or runs out of time is the caller's
            // to retry.
            let _ = tokio::time::timeout(
                limits.connection_deadline,
                builder.serve_connection(TokioIo::new(stream), service),
            )
            .await;
            drop(permit);
        });
    }
}
