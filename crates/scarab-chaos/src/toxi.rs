//! toxiproxy, through its HTTP API. In chaos mode the servers and the Depot
//! each reach Postgres through a proxy of their own
//! (deploy/kind/toxiproxy.yaml).
//!
//! A cut drops every byte in both directions and closes nothing: a caller
//! waits for an answer that does not come, as when a network drops packets.
//! [`Toxi::heal`] closes the connections that were open during the cut. One
//! left open would carry on in the middle of a message, with the bytes the
//! cut dropped missing.

use std::sync::Mutex;
use std::time::Duration;

use serde::Deserialize;

/// The server replicas' way to Postgres.
pub const SERVERS_PROXY: &str = "postgres";
/// The Depot replicas' way to Postgres.
pub const DEPOT_PROXY: &str = "postgres-depot";

/// The API as the recipe forwards it (`http://127.0.0.1:<port>`).
const API_VAR: &str = "SCARAB_CHAOS_TOXIPROXY";

/// The toxic that drops bytes: `timeout` at 0 never closes the connection.
const DROP_BYTES: &str = "timeout";

#[derive(Debug, Deserialize)]
struct Proxy {
    enabled: bool,
    #[serde(default)]
    toxics: Vec<Toxic>,
}

#[derive(Debug, Deserialize)]
struct Toxic {
    name: String,
}

impl Proxy {
    /// It passes everything through.
    fn clear(&self) -> bool {
        self.enabled && self.toxics.is_empty()
    }
}

pub struct Toxi {
    api: String,
    http: reqwest::Client,
}

impl Toxi {
    pub fn from_env() -> Result<Self, String> {
        let api = std::env::var(API_VAR)
            .map_err(|_| format!("{API_VAR} is not set (run through `just test chaos`)"))?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            api: api.trim_end_matches('/').to_string(),
            http,
        })
    }

    /// Clear every proxy and check that both Postgres proxies pass everything
    /// through: a toxic an earlier run left would be this one's fault too.
    pub async fn start_clear(&self) -> Result<(), String> {
        self.send(self.http.post(self.at("/reset"))).await?;
        for name in [SERVERS_PROXY, DEPOT_PROXY] {
            let proxy = self.proxy(name).await?;
            if !proxy.clear() {
                return Err(format!("toxiproxy: {name} is not clear: {proxy:?}"));
            }
        }
        Ok(())
    }

    /// Drop every byte through `proxy`, both ways. An error when toxiproxy
    /// does not list both toxics afterwards.
    pub async fn cut(&self, proxy: &str) -> Result<(), String> {
        for stream in ["upstream", "downstream"] {
            let toxic = serde_json::json!({
                "name": format!("cut-{stream}"),
                "type": DROP_BYTES,
                "stream": stream,
                "toxicity": 1.0,
                "attributes": { "timeout": 0 },
            });
            let url = self.at(&format!("/proxies/{proxy}/toxics"));
            self.send(self.http.post(url).json(&toxic)).await?;
        }
        let now = self.proxy(proxy).await?;
        if now.toxics.len() != 2 {
            return Err(format!("toxiproxy: {proxy} is not cut: {now:?}"));
        }
        Ok(())
    }

    /// End the cut: close every connection through `proxy`, then pass
    /// everything through again.
    pub async fn heal(&self, proxy: &str) -> Result<(), String> {
        // Closed while the toxics still drop bytes, so none gets the tail of
        // a message.
        self.enable(proxy, false).await?;
        for toxic in self.proxy(proxy).await?.toxics {
            let url = self.at(&format!("/proxies/{proxy}/toxics/{}", toxic.name));
            self.send(self.http.delete(url)).await?;
        }
        self.enable(proxy, true).await?;
        let now = self.proxy(proxy).await?;
        if !now.clear() {
            return Err(format!("toxiproxy: {proxy} is still cut: {now:?}"));
        }
        Ok(())
    }

    async fn enable(&self, proxy: &str, enabled: bool) -> Result<(), String> {
        let url = self.at(&format!("/proxies/{proxy}"));
        let body = serde_json::json!({ "enabled": enabled });
        self.send(self.http.post(url).json(&body)).await.map(|_| ())
    }

    async fn proxy(&self, name: &str) -> Result<Proxy, String> {
        let text = self
            .send(self.http.get(self.at(&format!("/proxies/{name}"))))
            .await?;
        serde_json::from_str(&text).map_err(|e| format!("toxiproxy: {name}: {e}: {text}"))
    }

    fn at(&self, path: &str) -> String {
        format!("{}{path}", self.api)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<String, String> {
        let resp = request
            .send()
            .await
            .map_err(|e| format!("toxiproxy: {e}"))?;
        let (status, url) = (resp.status(), resp.url().clone());
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("toxiproxy: {url}: {status}: {text}"));
        }
        Ok(text)
    }
}

/// The API of the toxiproxy a live [`HealGuard`] may have cut, for the signal
/// handler, which exits without running `Drop`.
static CUT_API: Mutex<Option<String>> = Mutex::new(None);

fn set_cut(api: Option<String>) -> Option<String> {
    std::mem::replace(&mut *CUT_API.lock().unwrap_or_else(|p| p.into_inner()), api)
}

/// Clears every proxy when dropped, unless disarmed: an error or a panic
/// during the cut must not leave the release without its database. A signal
/// that kills the process skips `Drop`: [`heal_on_signal`] covers SIGINT and
/// SIGTERM, and `chaos.sh` clears toxiproxy when it exits.
pub struct HealGuard(());

impl HealGuard {
    /// Arm before the cut, so half a cut is undone too.
    pub fn arm(toxi: &Toxi) -> Self {
        set_cut(Some(toxi.api.clone()));
        Self(())
    }

    /// The cut has ended (checked): nothing is left to undo.
    pub fn disarm(self) {
        set_cut(None);
    }
}

impl Drop for HealGuard {
    fn drop(&mut self) {
        undo("cleanup");
    }
}

/// On SIGINT or SIGTERM: clear the toxiproxy a live [`HealGuard`] holds, then
/// exit.
pub fn heal_on_signal() -> Result<(), String> {
    crate::node::undo_on_signal(|| undo("signal"))
}

fn undo(why: &str) {
    if let Some(api) = set_cut(None) {
        let res = reset_blocking(&api);
        eprintln!("scarab-chaos: {why}: toxiproxy reset: {res:?}");
    }
}

/// `POST /reset` without the async runtime, for `Drop` and the signal
/// handler: it enables every proxy and removes every toxic. Returns the
/// status line.
fn reset_blocking(api: &str) -> std::io::Result<String> {
    use std::io::{BufRead as _, Write as _};
    let addr = api.trim_start_matches("http://");
    let mut conn = std::net::TcpStream::connect(addr)?;
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    conn.set_write_timeout(Some(Duration::from_secs(5)))?;
    write!(
        conn,
        "POST /reset HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    )?;
    let mut status = String::new();
    std::io::BufReader::new(conn).read_line(&mut status)?;
    Ok(status.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shapes toxiproxy 2.12 answers `GET /proxies/<name>` with.
    #[test]
    fn a_proxy_is_clear_when_enabled_with_no_toxic() {
        for (json, clear) in [
            (r#"{"name":"postgres","enabled":true,"toxics":[]}"#, true),
            (r#"{"name":"postgres","enabled":false,"toxics":[]}"#, false),
            (
                r#"{"name":"postgres","enabled":true,"toxics":[{"attributes":{"timeout":0},
                    "name":"cut-upstream","type":"timeout","stream":"upstream","toxicity":1}]}"#,
                false,
            ),
        ] {
            let proxy: Proxy = serde_json::from_str(json).unwrap();
            assert_eq!(proxy.clear(), clear, "{json}");
        }
    }

    /// A guard that is dropped resets toxiproxy; a disarmed one has nothing to
    /// undo.
    #[test]
    fn a_dropped_guard_resets_toxiproxy_once() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let toxi = Toxi {
            api: format!("http://{}", listener.local_addr().unwrap()),
            http: reqwest::Client::new(),
        };
        let served = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut request = [0; 512];
            let n = conn.read(&mut request).unwrap();
            conn.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
            String::from_utf8_lossy(&request[..n]).to_string()
        });
        HealGuard::arm(&toxi).disarm();
        assert_eq!(set_cut(None), None, "nothing is left to undo");
        drop(HealGuard::arm(&toxi));
        assert!(served.join().unwrap().starts_with("POST /reset "));
        assert_eq!(set_cut(None), None, "undone once");
    }
}
