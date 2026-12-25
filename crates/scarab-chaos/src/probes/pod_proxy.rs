//! One Pod's HTTP port, asked through the API server's Pod proxy: a Service
//! answers from any one replica, and a port-forward does not survive a
//! kubelet restart.

use std::time::Duration;

use kube::api::GetParams;
use kube::client::Body;

/// `GET <path>` on port 8080 of `pod`, with `header` when given: its status
/// and its body.
pub async fn get(
    kube: &kube::Client,
    namespace: &str,
    pod: &str,
    path: &str,
    header: Option<(&'static str, &str)>,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), String> {
    let what = format!("GET {path} on {pod}");
    let url = format!("/api/v1/namespaces/{namespace}/pods/{pod}:8080/proxy{path}");
    // kube builds the request, so this crate needs no `http` of its own.
    let mut req = kube::core::Request::new("/api/v1/pods")
        .get(pod, &GetParams::default())
        .map_err(|e| format!("{what}: {e}"))?;
    *req.uri_mut() = url.parse().map_err(|e| format!("{what}: {e}"))?;
    if let Some((name, value)) = header {
        let value = value.parse().map_err(|e| format!("{what}: {e}"))?;
        req.headers_mut().insert(name, value);
    }
    in_time(&what, timeout, async {
        let resp = kube.send(req.map(Body::from)).await?;
        let status = resp.status().as_u16();
        let body = resp.into_body().collect_bytes().await?;
        Ok::<_, kube::Error>((status, body.to_vec()))
    })
    .await
}

/// `f`, or an error naming `what` when it fails or takes longer than
/// `timeout`.
pub async fn in_time<T>(
    what: &str,
    timeout: Duration,
    f: impl std::future::Future<Output = Result<T, kube::Error>>,
) -> Result<T, String> {
    match tokio::time::timeout(timeout, f).await {
        Ok(r) => r.map_err(|e| format!("{what}: {e}")),
        Err(_) => Err(format!("{what}: no answer in {} s", timeout.as_secs())),
    }
}
