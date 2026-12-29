//! The declarative `connections:` block (ADR-0060 part D).

use crate::base::config::declared::connections::connections_from_env;
use crate::base::config::error::ConfigError;
use crate::base::config::*;

use crate::base::config::tests::{cli, dev_env};

// --- declarative connections (ADR-0060 part D) --------------------------
//
// The block is the IaC half of "a connection has exactly one owner", so its
// parsing is a *gate*, not a convenience: every one of these cases would
// otherwise surface as a connection that silently cannot authenticate.

const FORGEJO_BLOCK: &str = r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git.example.com/
    credential:
      env: FORGEJO_CI_TOKEN
    repos:
      - acme/widgets
      - acme/gadgets
"#;

#[test]
fn no_connections_declared_by_default() {
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
    assert!(cfg.connections.is_none());
}

#[test]
fn config_declared_connection_resolves_its_credential_from_an_env_var() {
    let cfg = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[
            ("SCARAB_CONNECTIONS", FORGEJO_BLOCK),
            ("FORGEJO_CI_TOKEN", "tok-abc123"),
        ]),
    )
    .unwrap();
    let conn = &cfg.connections.as_ref().unwrap()[0];
    assert_eq!(conn.id, "forgejo-main");
    assert_eq!(conn.kind, scarab_forge::ForgeKind::Forgejo);
    // The trailing slash is normalized away — the adapter joins paths onto it.
    assert_eq!(conn.base_url, "https://git.example.com");
    // The material is in hand: no SecretProvider round-trip will be needed.
    assert_eq!(
        conn.credential_material.as_ref().map(Redacted::expose),
        Some("tok-abc123")
    );
    assert_eq!(conn.credential_source, "env FORGEJO_CI_TOKEN");
    assert_eq!(
        conn.repos,
        vec![
            scarab_forge::RepoRef {
                owner: "acme".into(),
                name: "widgets".into()
            },
            scarab_forge::RepoRef {
                owner: "acme".into(),
                name: "gadgets".into()
            },
        ]
    );
}

#[test]
fn credential_material_never_appears_in_debug_or_the_startup_report() {
    let cfg = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[
            ("SCARAB_CONNECTIONS", FORGEJO_BLOCK),
            ("FORGEJO_CI_TOKEN", "tok-abc123"),
        ]),
    )
    .unwrap();
    // `Config` is Debug and gets logged/panicked with; the token must not
    // ride along.
    let debug = format!("{cfg:?}");
    assert!(!debug.contains("tok-abc123"), "{debug}");
    let report = cfg.startup_report().join("\n");
    assert!(!report.contains("tok-abc123"), "{report}");
    // What the operator DOES get: which connections config owns, and where
    // each credential comes from.
    assert!(report.contains("config-owned connections: 1"), "{report}");
    assert!(
        report.contains("connection forgejo-main: forgejo https://git.example.com"),
        "{report}"
    );
    assert!(
        report.contains("credential: env FORGEJO_CI_TOKEN"),
        "{report}"
    );
    assert!(report.contains("2 repo(s)"), "{report}");
}

#[test]
fn a_promised_credential_env_var_that_is_unset_refuses_to_boot() {
    // The whole value of the declarative path is that a deploy either has
    // working connections or does not come up (ADR-0048). Booting with an
    // empty token would fail at the first webhook instead.
    let err = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[("SCARAB_CONNECTIONS", FORGEJO_BLOCK)]),
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
    assert!(msg.contains("FORGEJO_CI_TOKEN"), "{msg}");
    assert!(msg.contains("connection 1:"), "{msg}");
}

#[test]
fn an_empty_credential_env_var_is_treated_as_unset() {
    let err = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[
            ("SCARAB_CONNECTIONS", FORGEJO_BLOCK),
            ("FORGEJO_CI_TOKEN", "   "),
        ]),
    )
    .unwrap_err();
    assert!(matches!(err, ConfigError::InvalidConnections(_)), "{err}");
}

#[test]
fn a_secret_ref_credential_carries_no_override_material() {
    // The other half of the one resolution path: no override, so the handle
    // is resolved from SecretProvider at use-time exactly as a DB-owned
    // connection's is. Absence there is DEGRADED, not a boot refusal — only
    // the running server can PUT it.
    let cfg = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[(
            "SCARAB_CONNECTIONS",
            r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential:
      secret_ref: forgejo-token
"#,
        )]),
    )
    .unwrap();
    let conn = &cfg.connections.as_ref().unwrap()[0];
    assert!(conn.credential_material.is_none());
    assert_eq!(conn.credential_ref, "forgejo-token");
    assert_eq!(conn.credential_source, "secret forgejo-token");
}

#[test]
fn a_connection_needs_exactly_one_credential_source() {
    for (block, expect) in [
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential: {}
"#,
            "none",
        ),
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential:
      env: A
      secret_ref: b
"#,
            "env + secret_ref",
        ),
    ] {
        let env = move |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_CONNECTIONS" => Some(block.to_string()),
            _ => None,
        };
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
        assert!(msg.contains(expect), "{msg}");
    }
}

#[test]
fn invalid_entries_refuse_to_boot_with_the_entry_and_field_named() {
    // Each case is a misconfiguration that would otherwise become a
    // connection that cannot work, or (for the typo) be silently ignored.
    let cases: [(&str, &str); 4] = [
        (
            r#"
connections:
  - id: c
    kind: gitlob
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
            "connection 1: `kind` must be `github` or `forgejo`",
        ),
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: git.example.com
    credential: { secret_ref: t }
"#,
            "absolute http(s) URL",
        ),
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential: { secret_ref: t }
    repos: [ widgets ]
"#,
            "connection 1: `repos` entry 1 must be written `owner/name`",
        ),
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_urls: https://git.example.com
    credential: { secret_ref: t }
"#,
            "unknown field (name not shown), expected one of",
        ),
    ];
    for (block, expect) in cases {
        let env = move |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_CONNECTIONS" => Some(block.to_string()),
            _ => None,
        };
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
        assert!(msg.contains(expect), "want {expect:?} in: {msg}");
    }
}

#[test]
fn a_duplicate_connection_id_refuses_to_boot() {
    // Two entries with one id would race into the same row every boot, last
    // one silently winning — the drift the single-owner rule forbids.
    let err = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[(
            "SCARAB_CONNECTIONS",
            r#"
connections:
  - id: dup
    kind: forgejo
    org: acme
    base_url: https://a.example.com
    credential: { secret_ref: t }
  - id: dup
    kind: forgejo
    org: acme
    base_url: https://b.example.com
    credential: { secret_ref: t }
"#,
        )]),
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("connections 1 and 2 have the same `id`"),
        "{msg}"
    );
}

/// git-bug 19b0a45: a connection serves one Org. `org:` names it, or
/// the one owner of its repos does; every declared repo is that Org's.
#[test]
fn a_connection_serves_one_org_and_its_repos_are_that_orgs() {
    let resolve = |block: &'static str| {
        let env = move |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            "SCARAB_CONNECTIONS" => Some(block.to_string()),
            _ => None,
        };
        Config::resolve_from(&cli(Some("postgres://l/scarab")), env)
    };
    // Absent: taken from the one owner of its repos.
    let cfg = resolve(
        r#"
connections:
  - id: c
    kind: forgejo
    base_url: https://git.example.com
    credential: { secret_ref: t }
    repos: [ initech/tps, initech/memo ]
"#,
    )
    .unwrap();
    assert_eq!(cfg.connections.as_ref().unwrap()[0].org, "initech");

    for (block, expect) in [
        // A declared repo of another owner.
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential: { secret_ref: t }
    repos: [ acme/web, globex/web ]
"#,
            "connection 1: `repos` entry 2 is not owned by `org`",
        ),
        // Several owners and no `org:` to choose between them.
        (
            r#"
connections:
  - id: c
    kind: forgejo
    base_url: https://git.example.com
    credential: { secret_ref: t }
    repos: [ acme/web, globex/web ]
"#,
            "connection 1: `repos` have several owners",
        ),
        // Nothing to take it from.
        (
            r#"
connections:
  - id: c
    kind: forgejo
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
            "set `org`",
        ),
        // One of Scarab's own names.
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: _forge
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
            "reserved org name",
        ),
        // The API's org-name rule applies to config too (git-bug
        // 19b0a45): before, config checked only empty and reserved.
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: a/b
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
            "may not contain `/` or spaces",
        ),
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: ".."
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
            "a URL cannot address it",
        ),
        (
            r#"
connections:
  - id: c
    kind: forgejo
    org: settings
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#,
            "first part of a Scarab web address",
        ),
    ] {
        let err = resolve(block).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
        assert!(msg.contains(expect), "want {expect:?} in: {msg}");
    }
}

/// A config-declared base URL passes the checks a connection created through
/// the API does: one host, no credentials, query or fragment. A URL with
/// `user:pass@` would be stored, shown on the org page and sent on every
/// request; the refusal does not print the password.
#[test]
fn a_base_url_with_credentials_a_query_or_no_host_refuses_to_boot() {
    for (base_url, expect) in [
        ("https://ci:hunter2@git.example.com", "credentials"),
        ("https://git.example.com/?token=x", "query or a fragment"),
        ("https://git.example.com/#top", "query or a fragment"),
        ("https://", "base_url"),
    ] {
        let block = format!(
            "connections:\n  - id: c\n    kind: forgejo\n    org: acme\n    \
             base_url: \"{base_url}\"\n    credential: {{ secret_ref: t }}\n"
        );
        let err = connections_from_env(&move |k: &str| match k {
            "SCARAB_CONNECTIONS" => Some(block.clone()),
            _ => None,
        })
        .unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
        assert!(
            msg.contains(expect),
            "{base_url}: want {expect:?} in: {msg}"
        );
        assert!(
            !msg.contains("hunter2"),
            "the refusal prints the password: {msg}"
        );
    }
}

/// git-bug 19b0a45: in App mode a config-declared GitHub connection is
/// pinned to one installation. `installation_id:` names it, or a
/// `github-install-<id>` id does; without either the boot is refused,
/// since the connection would list every installation's repositories.
/// Token mode needs neither.
#[test]
fn an_app_mode_github_connection_names_its_installation() {
    let specs = |block: &'static str, app_mode: bool| {
        connections_from_env(&move |k: &str| match k {
            "SCARAB_CONNECTIONS" => Some(block.to_string()),
            "SCARAB_GITHUB_APP_ID" if app_mode => Some("4323648".to_string()),
            _ => None,
        })
    };
    let unnamed = r#"
connections:
  - id: github-main
    kind: github
    org: acme
    base_url: https://api.github.com
    credential: { secret_ref: github-app }
"#;
    let err = specs(unnamed, true).unwrap_err().to_string();
    assert!(err.contains("set `installation_id`"), "{err}");
    assert_eq!(
        specs(unnamed, false).unwrap().unwrap()[0].installation_id,
        None
    );

    let declared = r#"
connections:
  - id: github-main
    kind: github
    org: acme
    installation_id: 55
    base_url: https://api.github.com
    credential: { secret_ref: github-app }
"#;
    assert_eq!(
        specs(declared, true).unwrap().unwrap()[0].installation_id,
        Some(55)
    );

    let named = r#"
connections:
  - id: github-install-77
    kind: github
    org: acme
    base_url: https://api.github.com
    credential: { secret_ref: github-app }
"#;
    assert_eq!(
        specs(named, true).unwrap().unwrap()[0].installation_id,
        Some(77)
    );

    let disagree = r#"
connections:
  - id: github-install-77
    kind: github
    org: acme
    installation_id: 5
    base_url: https://api.github.com
    credential: { secret_ref: github-app }
"#;
    let err = specs(disagree, true).unwrap_err().to_string();
    assert!(
        err.contains("is not the installation its `id` names"),
        "{err}"
    );

    let forgejo = r#"
connections:
  - id: c
    kind: forgejo
    org: acme
    installation_id: 5
    base_url: https://git.example.com
    credential: { secret_ref: t }
"#;
    let err = specs(forgejo, true).unwrap_err().to_string();
    assert!(err.contains("for `kind: github` connections only"), "{err}");
}

#[test]
fn the_block_can_come_from_a_file_and_inline_wins_over_it() {
    let dir = std::env::temp_dir().join(format!("scarab-conn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("connections.yaml");
    std::fs::write(
        &path,
        r#"
connections:
  - id: from-file
    kind: forgejo
    org: acme
    base_url: https://file.example.com
    credential: { secret_ref: t }
"#,
    )
    .unwrap();
    let path_s = path.to_string_lossy().to_string();

    // File only: parsed (the GitOps shape — a mounted ConfigMap).
    let p = path_s.clone();
    let env = move |k: &str| match k {
        "SCARAB_DEV_INSECURE" => Some("1".to_string()),
        "SCARAB_CONNECTIONS_FILE" => Some(p.clone()),
        _ => None,
    };
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert_eq!(cfg.connections.as_ref().unwrap()[0].id, "from-file");

    // Inline wins, mirroring SCARAB_GITHUB_APP_PEM vs ..._FILE.
    let p = path_s.clone();
    let env = move |k: &str| match k {
        "SCARAB_DEV_INSECURE" => Some("1".to_string()),
        "SCARAB_CONNECTIONS_FILE" => Some(p.clone()),
        "SCARAB_CONNECTIONS" => Some(
            r#"
connections:
  - id: from-inline
    kind: forgejo
    org: acme
    base_url: https://inline.example.com
    credential: { secret_ref: t }
"#
            .to_string(),
        ),
        _ => None,
    };
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    let declared = cfg.connections.unwrap();
    assert_eq!(declared.len(), 1);
    assert_eq!(declared[0].id, "from-inline");

    std::fs::remove_dir_all(&dir).ok();
}

/// An empty placeholder file, a file with every entry commented out, an
/// inline value of comments only and a key without a value give no list, so
/// the boot goes on and releases nothing. Only `[]` is an empty list.
#[test]
fn only_a_list_that_is_there_and_empty_declares_no_connections() {
    let dir = std::env::temp_dir().join(format!("scarab-conn-empty-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, text) in [
        ("empty.yaml", ""),
        (
            "comments.yaml",
            "# connections:\n#   - id: forgejo-main\n#     kind: forgejo\n",
        ),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        let path = path.to_string_lossy().to_string();
        let specs = connections_from_env(&move |k: &str| match k {
            "SCARAB_CONNECTIONS_FILE" => Some(path.clone()),
            _ => None,
        })
        .unwrap();
        assert!(specs.is_none(), "{name}: {specs:?}");
    }
    std::fs::remove_dir_all(&dir).ok();

    for (text, declared) in [
        ("# connections: []\n", None),
        ("connections:\n", None),
        ("{}", None),
        ("connections: []\n", Some(0)),
    ] {
        let specs = connections_from_env(&|k: &str| match k {
            "SCARAB_CONNECTIONS" => Some(text.to_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(specs.map(|s| s.len()), declared, "{text:?}");
    }
}

#[test]
fn an_unreadable_connections_file_refuses_to_boot() {
    // Mirrors SCARAB_GITHUB_APP_PEM_FILE: a path that
    // does not exist is a misconfiguration, not "no connections".
    let env = dev_env(&[("SCARAB_CONNECTIONS_FILE", "/nope/connections.yaml")]);
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
    let msg = err.to_string();
    assert!(matches!(err, ConfigError::InvalidConnections(_)), "{msg}");
    assert!(msg.contains("/nope/connections.yaml"), "{msg}");
}

#[test]
fn a_file_credential_is_read_at_boot_and_a_bad_path_refuses() {
    let dir = std::env::temp_dir().join(format!("scarab-cred-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("token");
    std::fs::write(&path, "file-token\n").unwrap();
    let block = format!(
        r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential:
      file: {}
"#,
        path.to_string_lossy()
    );
    let b = block.clone();
    let env = move |k: &str| match k {
        "SCARAB_DEV_INSECURE" => Some("1".to_string()),
        "SCARAB_CONNECTIONS" => Some(b.clone()),
        _ => None,
    };
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert_eq!(
        cfg.connections.as_ref().unwrap()[0]
            .credential_material
            .as_ref()
            .map(Redacted::expose),
        Some("file-token\n")
    );

    let env = dev_env(&[(
        "SCARAB_CONNECTIONS",
        r#"
connections:
  - id: forgejo-main
    kind: forgejo
    org: acme
    base_url: https://git.example.com
    credential:
      file: /nope/token
"#,
    )]);
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env)
        .unwrap_err()
        .to_string();
    // The error names the entry and the problem, never the path.
    assert!(
        err.contains("connection 1: cannot read credential file"),
        "{err}"
    );
    assert!(!err.contains("/nope/token"), "{err}");

    std::fs::remove_dir_all(&dir).ok();
}

/// CodeQL #275 follow-up: a boot error goes to the Pod log, so a block quoted
/// by mistake (one YAML string), a token pasted where the credential's
/// variable name belongs, and a token written as an `id`, a `kind`, a `repos`
/// entry or a key are refused without repeating them.
#[test]
fn a_misplaced_value_is_not_repeated_in_the_refusal() {
    for (block, expect) in [
        (
            "\"connections: [{id: c, kind: forgejo, credential: {env: tok-9a1f}}]\"",
            "want a mapping with a `connections:` list, found a string",
        ),
        (
            "connections:\n  - id: c\n    kind: forgejo\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: { env: tok-9a1f }\n",
            "credential env var is not set",
        ),
        (
            // A token written where the credential mapping belongs.
            "connections:\n  - id: c\n    kind: forgejo\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: tok-9a1f\n",
            "connections[0].credential: unexpected event: expected mapping start",
        ),
        (
            "connections:\n  - id: c\n    kind: forgejo\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: { file: tok-9a1f }\n",
            "cannot read credential file:",
        ),
        (
            "connections:\n  - id: \"tok-9a1f x\"\n    kind: forgejo\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: { secret_ref: t }\n",
            "connection 1: `id` must not contain whitespace",
        ),
        (
            "connections:\n  - id: c\n    kind: tok-9a1f\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: { secret_ref: t }\n",
            "connection 1: `kind` must be",
        ),
        (
            "connections:\n  - id: c\n    kind: forgejo\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: { secret_ref: t }\n    \
             repos: [ tok-9a1f ]\n",
            "connection 1: `repos` entry 1 must be written `owner/name`",
        ),
        (
            "connections:\n  - id: c\n    kind: forgejo\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: { secret_ref: t }\n    \
             repos: [ tok-9a1f/web ]\n",
            "connection 1: `repos` entry 1 is not owned by `org`",
        ),
        (
            "connections:\n  - id: c\n    kind: forgejo\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: { secret_ref: t }\n    \
             tok-9a1f: x\n",
            "unknown field (name not shown)",
        ),
        (
            "connections:\n  - id: tok-9a1f\n    kind: forgejo\n    org: acme\n    \
             base_url: https://a.example.com\n    credential: { secret_ref: t }\n  \
             - id: tok-9a1f\n    kind: forgejo\n    org: acme\n    \
             base_url: https://b.example.com\n    credential: { secret_ref: t }\n",
            "connections 1 and 2 have the same `id`",
        ),
        (
            "connections:\n  - id: c\n    kind: forgejo\n    org: tok-9a1f/x\n    \
             base_url: https://git.example.com\n    credential: { secret_ref: t }\n",
            "`org` is not an org name",
        ),
        (
            // No `org`: the repos' owner is the org, and it is reserved.
            "connections:\n  - id: c\n    kind: forgejo\n    \
             base_url: https://git.example.com\n    credential: { secret_ref: t }\n    \
             repos: [ _tok-9a1f/web ]\n",
            "`org` is a reserved org name",
        ),
        (
            // A path that starts with `/`, as a base64 secret can.
            "connections:\n  - id: c\n    kind: forgejo\n    org: acme\n    \
             base_url: https://git.example.com\n    credential: { file: /tok-9a1f }\n",
            "cannot read credential file:",
        ),
    ] {
        let err = connections_from_env(&move |k: &str| match k {
            "SCARAB_CONNECTIONS" => Some(block.to_string()),
            _ => None,
        })
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(expect), "want {expect:?} in: {msg}");
        assert!(
            !msg.contains("tok-9a1f"),
            "the refusal repeats a value: {msg}"
        );
    }
}
