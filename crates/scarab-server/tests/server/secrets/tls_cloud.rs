//! A fake cloud with a host per region, over real TLS: what a host template
//! of an exchange (ADR-0090) reaches.
//!
//! Each host is a listener of its own on 127.0.0.1 with a certificate for
//! that name alone, from a CA the test puts in the connection's `ca_pem`. A
//! request sent to the wrong listener, or for a name the broker did not
//! check, never arrives.

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::http::{header, HeaderMap, Uri};
use axum::serve::{IncomingStream, Listener};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

/// One request as a host received it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Received {
    /// The host the client asked the handshake for (SNI).
    pub sni: String,
    /// The protocol the handshake settled on (ALPN). The host prefers `h2`.
    pub alpn: String,
    /// The `Host` header.
    pub host: String,
    pub path: String,
    pub body: String,
}

struct Host {
    port: u16,
    received: Arc<Mutex<Vec<Received>>>,
}

pub struct TlsCloud {
    /// The CA of every host's certificate, for the connection's `ca_pem`.
    pub ca_pem: String,
    hosts: BTreeMap<String, Host>,
}

impl TlsCloud {
    pub async fn new(hosts: &[&str]) -> Self {
        let mut ca = CertificateParams::default();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
        let mut cloud = Self {
            ca_pem: ca.pem(),
            hosts: BTreeMap::new(),
        };
        for name in hosts {
            let key = KeyPair::generate().unwrap();
            let leaf = CertificateParams::new(vec![name.to_string()])
                .unwrap()
                .signed_by(&key, &ca)
                .unwrap();
            let provider = rustls::crypto::aws_lc_rs::default_provider();
            let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![leaf.into()], key.into())
                .unwrap();
            tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
            cloud.hosts.insert(name.to_string(), serve(tls).await);
        }
        cloud
    }

    /// Where each host listens, for [`super::exchange_stack::Stack::new`].
    pub fn ports(&self) -> BTreeMap<String, u16> {
        let ports = self.hosts.iter();
        ports.map(|(name, h)| (name.clone(), h.port)).collect()
    }

    /// The requests that reached `host`, in order.
    pub fn received(&self, host: &str) -> Vec<Received> {
        self.hosts[host].received.lock().unwrap().clone()
    }

    /// What `host` answers every request with, a 200: a credential no other
    /// host gives.
    pub fn session_of(host: &str) -> String {
        json!({ "SessionToken": format!("session-of-{host}") }).to_string()
    }
}

/// Serve one host, which answers with [`TlsCloud::session_of`] the name it
/// was asked for.
async fn serve(tls: rustls::ServerConfig) -> Host {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = Host {
        port: tcp.local_addr().unwrap().port(),
        received: Default::default(),
    };
    let received = host.received.clone();
    let app = axum::Router::new().fallback(
        |ConnectInfo(Handshake { sni, alpn }), uri: Uri, headers: HeaderMap, body: Bytes| async move {
            let session = TlsCloud::session_of(&sni);
            received.lock().unwrap().push(Received {
                sni,
                alpn,
                host: headers[header::HOST].to_str().unwrap().to_string(),
                path: uri.to_string(),
                body: String::from_utf8(body.to_vec()).unwrap(),
            });
            session
        },
    );
    let tls = TlsAcceptor::from(Arc::new(tls));
    let app = app.into_make_service_with_connect_info::<Handshake>();
    tokio::spawn(async move { axum::serve(TlsListener { tcp, tls }, app).await });
    host
}

/// What a client and a host agreed on before the first request.
#[derive(Debug, Clone)]
struct Handshake {
    sni: String,
    alpn: String,
}

struct TlsListener {
    tcp: TcpListener,
    tls: TlsAcceptor,
}

impl Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = Handshake;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (tcp, _) = self.tcp.accept().await.unwrap();
            // A client that does not trust the certificate hangs up.
            let Ok(stream) = self.tls.accept(tcp).await else {
                continue;
            };
            let agreed = stream.get_ref().1;
            let handshake = Handshake {
                sni: agreed.server_name().unwrap_or_default().to_string(),
                alpn: String::from_utf8_lossy(agreed.alpn_protocol().unwrap_or_default())
                    .into_owned(),
            };
            return (stream, handshake);
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl Connected<IncomingStream<'_, TlsListener>> for Handshake {
    fn connect_info(stream: IncomingStream<'_, TlsListener>) -> Self {
        stream.remote_addr().clone()
    }
}
