//! How a request reaches GitHub's REST API, for the forge adapter and the
//! App client alike: one HTTP client with timeouts, the headers every call
//! carries, and the backoff on a secondary rate limit.

use scarab_forge::ForgeError;

use crate::responses::error_text;

/// Max attempts per request under secondary-rate-limit backoff.
const MAX_HTTP_ATTEMPTS: u32 = 3;
/// Cap a server-suggested Retry-After sleep (never wedge the driver).
const MAX_BACKOFF_SECS: u64 = 60;

pub(crate) fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The HTTP client for forge API calls: a request that hangs fails instead
/// of holding the scheduler driver (git-bug afa9f07). The calls read small
/// JSON documents and files, so a total cap is safe.
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        // `Client::new()` panics on the same failure (no TLS backend).
        .expect("build the forge HTTP client")
}

/// Issue the request `build` makes with the standard headers and `bearer`,
/// honoring secondary rate limits: on 403/429 with `Retry-After` (or an
/// exhausted rate-limit window) back off and retry, bounded by
/// [`MAX_HTTP_ATTEMPTS`]. Out of retries, [`ForgeError::RateLimited`]. No
/// answer at all is [`ForgeError::Api`].
pub(crate) async fn github_request(
    build: impl Fn() -> reqwest::RequestBuilder,
    bearer: &str,
) -> Result<reqwest::Response, ForgeError> {
    github_request_within(build, bearer, MAX_HTTP_ATTEMPTS).await
}

/// [`github_request`] with at most `attempts` attempts: 1 for a call somebody
/// waits for, which reports a rate limit at once.
pub(crate) async fn github_request_within(
    build: impl Fn() -> reqwest::RequestBuilder,
    bearer: &str,
    attempts: u32,
) -> Result<reqwest::Response, ForgeError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let resp = build()
            .header("authorization", format!("Bearer {bearer}"))
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", "2022-11-28")
            .header("user-agent", "scarab")
            .send()
            .await
            .map_err(|e| ForgeError::Api(e.to_string()))?;

        let status = resp.status();
        let rate_limited = status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || (status == reqwest::StatusCode::FORBIDDEN
                && resp
                    .headers()
                    .get("x-ratelimit-remaining")
                    .and_then(|v| v.to_str().ok())
                    == Some("0"))
            || (status == reqwest::StatusCode::FORBIDDEN
                && resp.headers().contains_key("retry-after"));
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        if rate_limited && attempt < attempts {
            let wait = retry_after
                .unwrap_or(2 * attempt as u64)
                .min(MAX_BACKOFF_SECS);
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            continue;
        }
        if rate_limited {
            // Out of retries: say so as a rate limit, so no caller reads it
            // as a missing file. An exhausted primary window says when it
            // resets; `retry-after` wins when both are sent.
            let reset_in = resp
                .headers()
                .get("x-ratelimit-reset")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<i64>().ok())
                .map(|reset| (reset - now_unix_secs()).max(1) as u64);
            let body = error_text(resp).await;
            return Err(ForgeError::RateLimited {
                retry_after_secs: retry_after.or(reset_in),
                detail: format!(
                    "{status} after {attempt} attempts: {}",
                    scarab_forge::error_body(body.as_bytes())
                ),
            });
        }
        return Ok(resp);
    }
}
