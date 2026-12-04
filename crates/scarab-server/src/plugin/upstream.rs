//! How core reaches an installation's own HTTP server: the endpoint
//! extension point ([`crate::plugin::endpoint`]) and the framed UI
//! ([`crate::plugin::frame`]) both forward to it, at the installation's
//! Service in the plugin namespace on [`scarab_plugin::PLUGIN_ENDPOINT_PORT`].
//!
//! One client for both: no redirects, no proxy, bounded connect and request
//! time. An answer is read whole, within a cap the caller sets, before
//! anything of it is passed on.

use std::sync::OnceLock;

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};

use crate::plugin::endpoint::{ENDPOINT_CONNECT_TIMEOUT, ENDPOINT_REQUEST_TIMEOUT};

/// Where every installation's HTTP server is reached.
#[derive(Debug, Clone)]
pub(crate) struct PluginUpstream {
    /// Tests only: the base URL every installation is reached at instead of
    /// its Service.
    base_override: Option<String>,
    /// The namespace the installations' Services are in.
    namespace: String,
}

/// What an installation answered, read whole within the caller's cap.
#[derive(Debug)]
pub(crate) struct UpstreamAnswer {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl UpstreamAnswer {
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    /// The answer's header `name`.
    pub(crate) fn header(&self, name: &str) -> Option<HeaderValue> {
        self.headers.get(name).cloned()
    }

    /// Is the answer's media type `media` (parameters ignored, any case)?
    pub(crate) fn is_media_type(&self, media: &str) -> bool {
        self.header("content-type")
            .as_ref()
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|m| m.trim().eq_ignore_ascii_case(media))
    }

    pub(crate) fn body(&self) -> &[u8] {
        &self.body
    }

    pub(crate) fn into_body(self) -> Vec<u8> {
        self.body
    }
}

impl PluginUpstream {
    pub(crate) fn new(base_override: Option<String>, namespace: impl Into<String>) -> Self {
        Self {
            base_override,
            namespace: namespace.into(),
        }
    }

    /// The URL of `path_and_query` (no leading `/`) on installation
    /// `installation_id`'s server.
    pub(crate) fn url(&self, installation_id: &str, path_and_query: &str) -> String {
        match &self.base_override {
            Some(base) => format!("{}/{path_and_query}", base.trim_end_matches('/')),
            None => format!(
                "http://{}.{}.svc:{}/{path_and_query}",
                scarab_plugin_k8s::objects::endpoint_service_name(installation_id),
                self.namespace,
                scarab_plugin::PLUGIN_ENDPOINT_PORT
            ),
        }
    }

    /// Send `method` to `path_and_query` of installation `installation_id`
    /// with `headers` and `body`, and read the answer within `max_body`
    /// bytes. `Err` says why there is no answer; it names the installation's
    /// address inside the cluster, so it belongs in a log, not an answer.
    pub(crate) async fn call(
        &self,
        method: Method,
        installation_id: &str,
        path_and_query: &str,
        headers: HeaderMap,
        body: Option<Vec<u8>>,
        max_body: usize,
    ) -> Result<UpstreamAnswer, String> {
        let url = self.url(installation_id, path_and_query);
        let mut req = client()?.request(method, &url).headers(headers);
        if let Some(body) = body {
            req = req.body(body);
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| format!("{url} could not be reached: {e}"))?;
        let too_large = || format!("{url} answered with more than {max_body} bytes");
        if resp.content_length().is_some_and(|n| n > max_body as u64) {
            return Err(too_large());
        }
        let status =
            StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let headers = resp.headers().clone();
        let mut out = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("reading the answer of {url}: {e}"))?
        {
            if out.len() + chunk.len() > max_body {
                return Err(too_large());
            }
            out.extend_from_slice(&chunk);
        }
        Ok(UpstreamAnswer {
            status,
            headers,
            body: out,
        })
    }
}

/// The client every call to an installation's server goes through.
fn client() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .no_proxy()
                .connect_timeout(ENDPOINT_CONNECT_TIMEOUT)
                .timeout(ENDPOINT_REQUEST_TIMEOUT)
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| format!("the plugin client could not be built: {e}"))
}
