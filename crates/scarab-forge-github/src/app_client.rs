//! Calls a GitHub App makes as itself, with its JWT: what the App is
//! (`GET /app`), which installations it has, and its webhook configuration.
//! The server uses them to register an App an Org admin brings, to believe
//! an installation delivery only after GitHub confirms the installation is
//! the App's, and to set the App's webhook URL and secret (git-bug 0765b19).
//!
//! Not part of the [`ForgePort`](scarab_forge::ForgePort): an App is a
//! GitHub notion, and these calls are made before any connection exists.

use scarab_forge::ForgeError;
use serde_json::Value;

use crate::app_jwt::{sign_app_jwt, GithubApp};
use crate::request::{github_request, http_client, now_unix_secs};
use crate::responses::{installation_account_of, read_body};

/// What GitHub says an App is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppRecord {
    pub id: u64,
    pub slug: String,
    pub name: String,
    pub owner_login: String,
    /// GitHub's id of the account that owns the App.
    pub owner_id: u64,
    pub html_url: String,
}

/// An App installation, as GitHub names it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppInstallation {
    pub id: u64,
    pub account_login: String,
    pub account_id: u64,
}

/// How a call GitHub answered went: a definite answer, or one whose outcome
/// is not known (a transport error, a timeout, a 5xx): the request may have
/// been applied.
#[derive(Debug)]
pub enum AppCallError {
    /// GitHub answered with this 4xx status and body: nothing was applied.
    Refused { status: u16, body: String },
    /// No answer, or a 5xx: the request may or may not have been applied.
    Unknown(String),
    /// The App's key could not sign a JWT.
    Key(String),
}

impl std::fmt::Display for AppCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppCallError::Refused { status, body } => write!(f, "GitHub answered {status}: {body}"),
            AppCallError::Unknown(why) => write!(f, "GitHub's answer is not known: {why}"),
            AppCallError::Key(why) => write!(f, "{why}"),
        }
    }
}

impl From<AppCallError> for ForgeError {
    fn from(e: AppCallError) -> Self {
        ForgeError::Api(e.to_string())
    }
}

/// A client that acts as one GitHub App.
pub struct GithubAppClient {
    client: reqwest::Client,
    base_url: String,
    app: GithubApp,
}

impl GithubAppClient {
    /// `base_url` is the API root (`https://api.github.com`).
    pub fn new(base_url: impl Into<String>, app: GithubApp) -> Self {
        Self {
            client: http_client(),
            base_url: base_url.into().trim_end_matches('/').to_string(),
            app,
        }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, AppCallError> {
        // The key's parse error is not echoed: it can quote the key.
        let jwt = sign_app_jwt(&self.app, now_unix_secs()).map_err(|_| {
            AppCallError::Key("the private key is not a valid RSA private key in PEM form".into())
        })?;
        let url = format!("{}{path}", self.base_url);
        let resp = github_request(
            || {
                let req = self.client.request(method.clone(), &url);
                match &body {
                    Some(body) => req.json(body),
                    None => req,
                }
            },
            &jwt,
        )
        .await
        .map_err(|e| match e {
            // GitHub refused the request for now: nothing was applied.
            ForgeError::RateLimited { detail, .. } => AppCallError::Refused {
                status: 429,
                body: detail,
            },
            e => AppCallError::Unknown(e.to_string()),
        })?;
        let status = resp.status();
        let bytes = read_body(resp)
            .await
            .map_err(|e| AppCallError::Unknown(e.to_string()))?;
        if status.is_server_error() {
            return Err(AppCallError::Unknown(format!(
                "{status}: {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        if !status.is_success() {
            return Err(AppCallError::Refused {
                status: status.as_u16(),
                body: String::from_utf8_lossy(&bytes).into_owned(),
            });
        }
        if bytes.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&bytes).map_err(|e| AppCallError::Unknown(format!("bad JSON: {e}")))
    }

    /// `GET /app`: the App the key belongs to.
    pub async fn app(&self) -> Result<AppRecord, AppCallError> {
        let body = self.call(reqwest::Method::GET, "/app", None).await?;
        let text = |ptr: &str| {
            body.pointer(ptr)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        let id = body
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| AppCallError::Unknown("GitHub's App record has no id".into()))?;
        let owner_id = body
            .pointer("/owner/id")
            .and_then(Value::as_u64)
            .ok_or_else(|| AppCallError::Unknown("GitHub's App record has no owner id".into()))?;
        Ok(AppRecord {
            id,
            owner_id,
            slug: text("/slug"),
            name: text("/name"),
            owner_login: text("/owner/login"),
            html_url: text("/html_url"),
        })
    }

    /// `GET /app/installations/{id}`: the installation, when it is this
    /// App's. `Ok(None)` when GitHub answers 404: it is not.
    pub async fn installation(&self, id: u64) -> Result<Option<AppInstallation>, AppCallError> {
        match self
            .call(
                reqwest::Method::GET,
                &format!("/app/installations/{id}"),
                None,
            )
            .await
        {
            Ok(body) => Ok(installation_from(&body)),
            Err(AppCallError::Refused { status: 404, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `GET /app/installations`, every page (100 a page, at most 50 pages).
    pub async fn installations(&self) -> Result<Vec<AppInstallation>, AppCallError> {
        let mut out = Vec::new();
        for page in 1..=50 {
            let body = self
                .call(
                    reqwest::Method::GET,
                    &format!("/app/installations?per_page=100&page={page}"),
                    None,
                )
                .await?;
            let items = body.as_array().cloned().unwrap_or_default();
            let last = items.len() < 100;
            out.extend(items.iter().filter_map(installation_from));
            if last {
                break;
            }
        }
        Ok(out)
    }

    /// `GET /app/hook/config`: the URL the App's webhook posts to (empty
    /// when it has none).
    pub async fn hook_url(&self) -> Result<String, AppCallError> {
        let body = self
            .call(reqwest::Method::GET, "/app/hook/config", None)
            .await?;
        Ok(body
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// `PATCH /app/hook/config`: sign deliveries with `secret`, and, with a
    /// `url`, post them as JSON there.
    pub async fn set_hook(&self, url: Option<&str>, secret: &str) -> Result<(), AppCallError> {
        let mut config = serde_json::json!({ "secret": secret });
        if let Some(url) = url {
            config["url"] = url.into();
            config["content_type"] = "json".into();
            config["insecure_ssl"] = "0".into();
        }
        self.call(reqwest::Method::PATCH, "/app/hook/config", Some(config))
            .await
            .map(|_| ())
    }
}

fn installation_from(body: &Value) -> Option<AppInstallation> {
    let (login, account_id) = installation_account_of(body);
    Some(AppInstallation {
        id: body.get("id").and_then(Value::as_u64)?,
        account_login: Some(login).filter(|l| !l.is_empty())?,
        account_id: account_id?,
    })
}
