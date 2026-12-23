//! Reading GitHub API responses: the body cap, error text, pagination links,
//! and the JSON of an App, a collaborator or a permission level mapped to the
//! port's types.

use scarab_forge::{preflight::ForgeCapabilities, Collaborator, ForgeError, Permissions};
use serde_json::Value;

/// Extract the `rel="next"` URL from a `Link` header, if any.
pub(crate) fn next_link(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let link = headers.get(reqwest::header::LINK)?.to_str().ok()?;
    link.split(',').find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        rel.contains("rel=\"next\"").then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_string()
        })
    })
}

/// The body of `resp`, read as a stream through a
/// [`CappedBody`](scarab_forge::CappedBody) and stopped once it passes `cap`
/// bytes: `Ok(None)` then, and the part read is dropped, never parsed.
pub(crate) async fn read_capped(
    mut resp: reqwest::Response,
    cap: usize,
) -> Result<Option<Vec<u8>>, ForgeError> {
    let mut body = scarab_forge::CappedBody::new(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| ForgeError::Api(e.to_string()))?
    {
        if !body.push(&chunk) {
            return Ok(None);
        }
    }
    Ok(Some(body.into_bytes()))
}

/// The whole body of `resp` up to
/// [`FORGE_BODY_MAX_BYTES`](scarab_forge::FORGE_BODY_MAX_BYTES); a longer one
/// is [`body_too_large`](scarab_forge::body_too_large) (git-bug bfa8dfd).
pub(crate) async fn read_body(resp: reqwest::Response) -> Result<Vec<u8>, ForgeError> {
    let status = resp.status();
    read_capped(resp, scarab_forge::FORGE_BODY_MAX_BYTES)
        .await?
        .ok_or_else(|| {
            scarab_forge::body_too_large(status.as_u16(), scarab_forge::FORGE_BODY_MAX_BYTES)
        })
}

/// The body of a failed answer as text for an error message, read under the
/// same cap; empty when it cannot be read or is over the cap.
pub(crate) async fn error_text(resp: reqwest::Response) -> String {
    match read_capped(resp, scarab_forge::FORGE_BODY_MAX_BYTES).await {
        Ok(Some(body)) => String::from_utf8_lossy(&body).into_owned(),
        _ => String::new(),
    }
}

/// Fail non-2xx with the response body in the error; parse JSON otherwise.
/// The body is read under the cap ([`read_body`]).
pub(crate) async fn ok_json(resp: reqwest::Response) -> Result<Value, ForgeError> {
    let status = resp.status();
    let body = read_body(resp).await?;
    if !status.is_success() {
        return Err(ForgeError::Api(format!(
            "{status}: {}",
            scarab_forge::error_body(&body)
        )));
    }
    serde_json::from_slice(&body).map_err(|e| ForgeError::Api(format!("bad JSON: {e}")))
}

/// Read an App's granted permissions and subscribed events out of a `GET /app`
/// body (ADR-0060 preflight).
///
/// Pure, and free-standing for the same reason [`normalize`](crate::normalize) is: the mapping is
/// the part that can be wrong, and it should be testable without a network. A
/// non-string permission level or a non-string event is skipped rather than
/// failing the whole read — a preflight that refuses to report anything because
/// GitHub added a field is worse than one that reports what it understood.
pub fn capabilities_from_app(body: &Value) -> ForgeCapabilities {
    let permissions = body
        .get("permissions")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let events = body
        .get("events")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|e| Some(e.as_str()?.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let app_page = body
        .get("html_url")
        .and_then(Value::as_str)
        .map(|u| u.trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty());
    ForgeCapabilities {
        permissions,
        events,
        app_page,
    }
}

/// One `GET /repos/{o}/{r}/collaborators` item → [`Collaborator`]. GitHub
/// reports access as a `permissions` object (`admin`/`maintain`/`push`/
/// `triage`/`pull`) — the effective level, team and org-base access included
/// under `affiliation=all`. An item with no numeric `id` cannot be pinned, so
/// it is an error rather than a skipped row: skipping would let a re-sync
/// revoke someone the forge says still has access.
/// The account an App installation GitHub answered (`GET
/// /app/installations/{id}`, or an item of the list) is on: its login (empty
/// when GitHub sent none) and its id.
pub(crate) fn installation_account_of(installation: &Value) -> (String, Option<u64>) {
    let login = installation
        .pointer("/account/login")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    (
        login,
        installation.pointer("/account/id").and_then(Value::as_u64),
    )
}

pub(crate) fn collaborator_from(item: &Value) -> Result<Collaborator, ForgeError> {
    let external_id = item
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| ForgeError::Api("collaborator.id missing".into()))?
        .to_string();
    let login = item
        .get("login")
        .and_then(Value::as_str)
        .ok_or_else(|| ForgeError::Api("collaborator.login missing".into()))?
        .to_string();
    let p = |k: &str| {
        item.pointer(&format!("/permissions/{k}"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let level = if p("admin") {
        "admin"
    } else if p("maintain") || p("push") {
        "write"
    } else if p("triage") || p("pull") {
        "read"
    } else {
        "none"
    };
    Ok(Collaborator {
        external_id,
        login,
        permissions: permissions_from_str(level),
    })
}

/// Map GitHub's collaborator permission token to the agnostic flags.
pub(crate) fn permissions_from_str(p: &str) -> Permissions {
    match p {
        "admin" => Permissions {
            read: true,
            write: true,
            admin: true,
        },
        "write" | "maintain" => Permissions {
            read: true,
            write: true,
            admin: false,
        },
        "read" | "triage" => Permissions {
            read: true,
            write: false,
            admin: false,
        },
        _ => Permissions {
            read: false,
            write: false,
            admin: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// ADR-0069: a collaborator is pinned by GitHub's numeric id, its
    /// effective level read from the `permissions` object, and an item that
    /// cannot be pinned fails the whole listing instead of vanishing from it.
    #[test]
    fn collaborators_map_to_pinned_ids_and_effective_levels() {
        let item = |id: Value, perms: Value| serde_json::json!({ "id": id, "login": "alice", "permissions": perms });
        let level = |perms: Value| {
            collaborator_from(&item(serde_json::json!(1001), perms))
                .unwrap()
                .permissions
        };
        let c = collaborator_from(&item(
            serde_json::json!(1001),
            serde_json::json!({ "admin": true }),
        ))
        .unwrap();
        assert_eq!(
            (c.external_id.as_str(), c.login.as_str()),
            ("1001", "alice")
        );
        assert!(c.permissions.admin);
        let maintain = level(serde_json::json!({ "maintain": true, "push": true, "pull": true }));
        assert!(maintain.write && !maintain.admin);
        let triage = level(serde_json::json!({ "triage": true, "pull": true }));
        assert!(triage.read && !triage.write);
        assert!(!level(serde_json::json!({})).read);
        assert!(collaborator_from(&serde_json::json!({ "login": "ghost" })).is_err());
    }

    #[test]
    fn permission_tokens_map_to_agnostic_flags() {
        assert!(permissions_from_str("admin").admin);
        let w = permissions_from_str("write");
        assert!(w.read && w.write && !w.admin);
        let r = permissions_from_str("read");
        assert!(r.read && !r.write);
        let none = permissions_from_str("none");
        assert!(!none.read && !none.write && !none.admin);
    }

    #[test]
    fn link_header_pagination_finds_next() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::LINK,
            "<https://api.github.com/x?page=2>; rel=\"next\", <https://api.github.com/x?page=9>; rel=\"last\""
                .parse()
                .unwrap(),
        );
        assert_eq!(
            next_link(&headers).as_deref(),
            Some("https://api.github.com/x?page=2")
        );
        // Last page: no rel="next".
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::LINK,
            "<https://api.github.com/x?page=1>; rel=\"prev\""
                .parse()
                .unwrap(),
        );
        assert_eq!(next_link(&headers), None);
        assert_eq!(next_link(&reqwest::header::HeaderMap::new()), None);
    }

    #[test]
    fn app_capabilities_are_read_off_the_app_record() {
        // A realistic `GET /app` body, trimmed. The two things a preflight cares
        // about are a map and a list; everything else is noise.
        let caps = capabilities_from_app(&json!({
            "id": 4323648,
            "slug": "scarab-ci",
            "html_url": "https://github.com/apps/scarab-ci",
            "permissions": { "contents": "read", "statuses": "write", "metadata": "read" },
            "events": ["push", "pull_request"]
        }));
        assert_eq!(
            caps.app_page.as_deref(),
            Some("https://github.com/apps/scarab-ci")
        );
        assert_eq!(
            caps.permissions.get("statuses").map(String::as_str),
            Some("write")
        );
        assert!(caps.events.contains("push") && caps.events.contains("pull_request"));

        // The silent-failure shape: an App with no event subscription. GitHub
        // omits `events` entirely rather than sending `[]`, and that must read
        // as "subscribed to nothing" — not as a parse failure.
        let none = capabilities_from_app(&json!({
            "permissions": { "contents": "read" }
        }));
        assert!(none.events.is_empty());
        assert_eq!(none.permissions.len(), 1);
        assert_eq!(none.app_page, None);

        // A field GitHub added since must not take the whole readout down.
        let odd = capabilities_from_app(&json!({
            "permissions": { "contents": "read", "weird": 7 },
            "events": ["push", 42]
        }));
        assert_eq!(odd.permissions.len(), 1, "the non-string level is skipped");
        assert_eq!(odd.events.len(), 1, "the non-string event is skipped");
    }
}
