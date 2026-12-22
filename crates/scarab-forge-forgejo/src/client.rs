//! The HTTP side of [`ForgejoForge`]: the client, the token on every
//! request, `429` back-off, paged and conditional GETs, and reading an
//! answer under the body cap into a [`ForgeError`] that quotes nothing the
//! instance sent.

use scarab_forge::ForgeError;
use serde_json::Value;

use crate::ForgejoForge;

/// The page size the adapter requests when walking a paginated collection.
/// Forgejo's default `MAX_RESPONSE_ITEMS` is 50 and every list endpoint clamps
/// `limit` to it.
pub(crate) const PAGE: usize = 50;

/// Stop condition for a paged walk: an **empty** page, never a *short* one.
///
/// A short page is not end-of-collection on Forgejo — `limit` is clamped to the
/// instance's `[api] MAX_RESPONSE_ITEMS`, so an operator who lowered it below
/// [`PAGE`] makes page 1 come back short while more pages exist. Treating that as
/// the end truncates the bind pick-list to the first page with no error anywhere.
/// The extra request an empty-page walk costs is worth a pick-list that is whole.
pub(crate) const MAX_PAGES: usize = 500;

/// Whether to fetch page `page + 1` after a page that returned `returned` items.
/// The page ceiling is a runaway guard: an instance that ignored `page=` would
/// otherwise serve the same first page forever.
pub(crate) fn more_pages(page: usize, returned: usize) -> bool {
    returned > 0 && page < MAX_PAGES
}

/// Max attempts per request when the instance answers `429`.
const MAX_HTTP_ATTEMPTS: u32 = 3;
/// Cap a server-suggested `Retry-After` sleep.
const MAX_BACKOFF_SECS: u64 = 60;

/// The HTTP client for forge API calls: a request that hangs fails instead
/// of holding the scheduler driver (git-bug afa9f07). The calls read small
/// JSON documents and files, so a total cap is safe.
fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        // `Client::new()` panics on the same failure (no TLS backend).
        .expect("build the forge HTTP client")
}

impl ForgejoForge {
    /// Construct against a Forgejo/Codeberg instance root with an access
    /// token. No network I/O until first use.
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            client: http_client(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            token: token.into(),
            etags: Default::default(),
        }
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}/api/v1{path}", self.base_url)
    }

    /// Every page of a paged list (ADR-0069): walked to an EMPTY page, and an
    /// error — never a shorter list — if the runaway ceiling is hit first. A
    /// re-sync deletes the roles of everyone absent from what this returns.
    pub(crate) async fn get_all_pages(&self, path: &str) -> Result<Vec<Value>, ForgeError> {
        self.get_pages(path, usize::MAX, MAX_HTTP_ATTEMPTS, refused)
            .await
    }

    /// The items of a paged list about teams, until there are more than
    /// `most`. Asked once, with no back-off; a refusal says what the token
    /// needs ([`team_refused`]).
    pub(crate) async fn get_team_pages(
        &self,
        path: &str,
        most: usize,
    ) -> Result<Vec<Value>, ForgeError> {
        self.get_pages(path, most, 1, team_refused).await
    }

    /// `GET /teams/{id}`, asked and refused as
    /// [`get_team_pages`](Self::get_team_pages).
    pub(crate) async fn get_team(&self, id: u64) -> Result<Value, ForgeError> {
        let url = self.url(&format!("/teams/{id}"));
        let resp = self.send_within(|| self.client.get(&url), 1).await?;
        json_or(resp, team_refused).await
    }

    async fn get_pages(
        &self,
        path: &str,
        most: usize,
        attempts: u32,
        refusal: fn(reqwest::StatusCode, &[u8]) -> ForgeError,
    ) -> Result<Vec<Value>, ForgeError> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut out = Vec::new();
        for page in 1..=MAX_PAGES {
            let url = self.url(&format!("{path}{sep}page={page}&limit={PAGE}"));
            let resp = self.send_within(|| self.client.get(&url), attempts).await?;
            let body = json_or(resp, refusal).await?;
            let items = body
                .as_array()
                .ok_or_else(|| ForgeError::Api(format!("{path}: expected a list")))?;
            if items.is_empty() {
                return Ok(out);
            }
            out.extend(items.iter().cloned());
            if out.len() > most {
                return Ok(out);
            }
        }
        Err(ForgeError::Api(format!(
            "{path}: more than {MAX_PAGES} pages — refusing to treat a truncated list as whole"
        )))
    }

    /// One un-paged list endpoint (Forgejo returns these whole).
    pub(crate) async fn get_list(&self, path: &str) -> Result<Vec<Value>, ForgeError> {
        let url = self.url(path);
        let body = ok_json(self.send(|| self.client.get(&url)).await?).await?;
        body.as_array()
            .cloned()
            .ok_or_else(|| ForgeError::Api(format!("{path}: expected a list")))
    }

    /// Issue `req` with the token. Forgejo has no rate limit of its own unless
    /// an admin sets one, but a proxy in front of it may answer `429`: back
    /// off as `Retry-After` says and retry, bounded by [`MAX_HTTP_ATTEMPTS`],
    /// then report [`RateLimited`](ForgeError::RateLimited).
    pub(crate) async fn send(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ForgeError> {
        self.send_within(build, MAX_HTTP_ATTEMPTS).await
    }

    /// [`send`](Self::send) with at most `attempts` attempts: 1 for a call
    /// somebody waits for, which reports a rate limit at once.
    async fn send_within(
        &self,
        build: impl Fn() -> reqwest::RequestBuilder,
        attempts: u32,
    ) -> Result<reqwest::Response, ForgeError> {
        let mut attempt = 0;
        loop {
            attempt += 1;
            let resp = build()
                .header("authorization", format!("token {}", self.token))
                .header("accept", "application/json")
                .header("user-agent", "scarab")
                .send()
                .await
                .map_err(unreachable)?;
            if resp.status() != reqwest::StatusCode::TOO_MANY_REQUESTS {
                return Ok(resp);
            }
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            if attempt >= attempts {
                return Err(ForgeError::RateLimited {
                    retry_after_secs: retry_after,
                    detail: format!("429 after {attempt} attempts"),
                });
            }
            let wait = retry_after
                .unwrap_or(2 * attempt as u64)
                .min(MAX_BACKOFF_SECS);
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
        }
    }

    /// A GET through the [`EtagCache`](scarab_forge::conditional::EtagCache):
    /// sends the kept `ETag` as `If-None-Match` and serves the kept body on a
    /// `304`. Returns the status (a `304` reads as `200`) and the body.
    pub(crate) async fn get_conditional(
        &self,
        url: &str,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), ForgeError> {
        let cached = self.etags.get(url);
        let etag = cached.as_ref().map(|(tag, _)| tag.clone());
        let resp = self
            .send(|| {
                let req = self.client.get(url);
                match &etag {
                    Some(tag) => req.header("if-none-match", tag),
                    None => req,
                }
            })
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            if let Some((_, body)) = cached {
                return Ok((reqwest::StatusCode::OK, body));
            }
        }
        let new_etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let body = read_body(resp).await?;
        match (status.is_success(), new_etag) {
            (true, Some(tag)) => self.etags.store(url, &tag, &body),
            _ => self.etags.forget(url),
        }
        Ok((status, body))
    }

    /// [`get_conditional`](Self::get_conditional) for a JSON body.
    pub(crate) async fn get_json_conditional(&self, url: &str) -> Result<Value, ForgeError> {
        let (status, body) = self.get_conditional(url).await?;
        if !status.is_success() {
            return Err(refused(status, &body));
        }
        serde_json::from_slice(&body).map_err(not_json)
    }
}

/// The body of `resp`, read as a stream through a
/// [`CappedBody`](scarab_forge::CappedBody) and stopped once it passes `cap`
/// bytes: `Ok(None)` then, and the part read is dropped, never parsed.
pub(crate) async fn read_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> Result<Option<Vec<u8>>, ForgeError> {
    let mut body = scarab_forge::CappedBody::new(cap);
    while let Some(chunk) = resp.chunk().await.map_err(unreachable)? {
        if !body.push(&chunk) {
            return Ok(None);
        }
    }
    Ok(Some(body.into_bytes()))
}

/// The whole body of `resp` up to
/// [`FORGE_BODY_MAX_BYTES`](scarab_forge::FORGE_BODY_MAX_BYTES); a longer one
/// is [`body_too_large`](scarab_forge::body_too_large) (git-bug bfa8dfd).
async fn read_body(resp: reqwest::Response) -> Result<Vec<u8>, ForgeError> {
    let status = resp.status();
    read_capped(resp, scarab_forge::FORGE_BODY_MAX_BYTES)
        .await?
        .ok_or_else(|| {
            scarab_forge::body_too_large(status.as_u16(), scarab_forge::FORGE_BODY_MAX_BYTES)
        })
}

/// How many bytes of a failed answer's body the DEBUG log keeps.
const LOGGED_BODY_BYTES: usize = 512;

/// The error for a non-2xx answer: a fixed reason, never its body (flow
/// audit B12), and the exact status only where it tells an admin what to fix
/// in the token (401, 403, 404); any other status is named by its class
/// (flow audit L30). An org admin chooses a connection's base URL and the
/// error text reaches the org page, so a quoted body or status would let
/// them read what any address the server can reach answers. The status and
/// the start of the body go to the DEBUG log.
pub(crate) fn refused(status: reqwest::StatusCode, body: &[u8]) -> ForgeError {
    let shown = &body[..body.len().min(LOGGED_BODY_BYTES)];
    tracing::debug!(
        %status,
        body = %String::from_utf8_lossy(shown),
        "Forgejo refused a request"
    );
    ForgeError::Api(
        match status.as_u16() {
            401 => "Forgejo answered 401: the token was refused",
            403 => "Forgejo answered 403: the token lacks a permission this needs",
            404 => "Forgejo answered 404: not found, or the token cannot see it",
            400..=499 => "Forgejo refused the request",
            _ => "Forgejo answered with an error",
        }
        .into(),
    )
}

/// [`refused`] for a request about a team: what is missing, or what the token
/// lacks, in fixed words too. Forgejo lets a site admin, an owner of the
/// organization and a member of the team itself read who is in it, and
/// answers `403` "Must be a team member" to the organization's other members.
fn team_refused(status: reqwest::StatusCode, body: &[u8]) -> ForgeError {
    let answer = refused(status, body);
    match status.as_u16() {
        404 => ForgeError::NotFound(
            "Forgejo answered 404: no such team, or the token cannot see it".into(),
        ),
        403 if String::from_utf8_lossy(body).contains("Must be a team member") => {
            ForgeError::Forbidden(
                "the token's owner must be a site admin, an owner of the organization, or a \
                 member of the team"
                    .into(),
            )
        }
        403 => ForgeError::Forbidden("the token needs the scope read:organization".into()),
        _ => answer,
    }
}

/// The error for a request that got no answer (flow audit L30): the
/// address, the operating system's reason and any TLS detail go to the WARN
/// log, not into the text that reaches the org page.
fn unreachable(e: reqwest::Error) -> ForgeError {
    tracing::warn!(error = %e, "Forgejo could not be reached");
    ForgeError::Api("Forgejo could not be reached; the server log says why".into())
}

/// The error for an answer that is not JSON (flow audit L30): the parser's
/// detail goes to the DEBUG log.
pub(crate) fn not_json(e: serde_json::Error) -> ForgeError {
    tracing::debug!(error = %e, "Forgejo's answer is not JSON");
    ForgeError::Api("Forgejo's answer is not the JSON its API sends".into())
}

/// [`refused`] for an answer whose body is not read yet: read under the cap,
/// for the log.
pub(crate) async fn refused_answer(resp: reqwest::Response) -> ForgeError {
    let status = resp.status();
    let body = read_capped(resp, scarab_forge::FORGE_BODY_MAX_BYTES)
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    refused(status, &body)
}

/// Fail non-2xx with its status ([`refused`]); parse JSON otherwise. The body
/// is read under the cap ([`read_body`]).
pub(crate) async fn ok_json(resp: reqwest::Response) -> Result<Value, ForgeError> {
    json_or(resp, refused).await
}

/// [`ok_json`] whose error for a non-2xx answer is `refusal`'s.
async fn json_or(
    resp: reqwest::Response,
    refusal: fn(reqwest::StatusCode, &[u8]) -> ForgeError,
) -> Result<Value, ForgeError> {
    let status = resp.status();
    let body = read_body(resp).await?;
    if !status.is_success() {
        return Err(refusal(status, &body));
    }
    serde_json::from_slice(&body).map_err(not_json)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the paging stop condition. `GET /user/repos` takes `page` + `limit`
    /// (both in the published schema), and every Forgejo list endpoint clamps
    /// `limit` to `[api] MAX_RESPONSE_ITEMS` (50 by default). So a SHORT page is
    /// not proof of the end — only an empty one is.
    #[test]
    fn paging_stops_on_an_empty_page_not_a_short_one() {
        // A clamped instance (MAX_RESPONSE_ITEMS below our PAGE) hands back a
        // short first page while more repos exist; stopping there would truncate
        // the bind pick-list with no error anywhere.
        assert!(more_pages(1, 30), "a short page must not end the walk");
        assert!(more_pages(1, PAGE));
        assert!(!more_pages(1, 0), "an empty page is the end");
        // Runaway guard: an instance ignoring `page=` would serve page 1 forever.
        assert!(!more_pages(MAX_PAGES, PAGE));
    }
}
