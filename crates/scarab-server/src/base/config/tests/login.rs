//! Login providers, step-up enforcement and the UI URL.

use crate::base::config::error::ConfigError;
use crate::base::config::*;

use crate::base::config::tests::{cli, dev_env, key_b64};

/// ADR-0049 amendment: `SCARAB_OAUTH_ISSUER` is an optional *mode* on top of
/// the five-knob provider — with them it turns on id_token verification;
/// alone it is partial config, never a silent no-op. Owners parse as
/// subject-or-email entries.
/// ADR-0069 §4: several providers. The legacy five knobs are the bare-id
/// provider and come first; `SCARAB_OAUTH_PROVIDERS` adds named ones whose
/// secret may come from another env var (Helm's `secretKeyRef`). Every
/// configuration that would let one typed string mean two people is a
/// boot refusal, not a runtime surprise.
#[test]
fn several_login_providers_and_what_refuses_boot() {
    const LEGACY: &[(&str, &str)] = &[
        ("SCARAB_OAUTH_CLIENT_ID", "cid"),
        ("SCARAB_OAUTH_CLIENT_SECRET", "sekret"),
        (
            "SCARAB_OAUTH_AUTHORIZE_URL",
            "https://github.com/login/oauth/authorize",
        ),
        (
            "SCARAB_OAUTH_TOKEN_URL",
            "https://github.com/login/oauth/access_token",
        ),
        ("SCARAB_OAUTH_USERINFO_URL", "https://api.github.com/user"),
        ("SCARAB_OAUTH_FORGE_URL", "https://api.github.com/"),
        ("SCARAB_OAUTH_OWNERS", "alice,okta:ada@example.com"),
        ("OKTA_SECRET", "s3"),
        (
            "SCARAB_OAUTH_PROVIDERS",
            r#"[{"id":"okta","name":"Okta","client_id":"o","client_secret_env":"OKTA_SECRET",
                    "authorize_url":"https://okta.example/authorize","token_url":"https://okta.example/token",
                    "userinfo_url":"https://okta.example/userinfo","issuer":"https://okta.example"}]"#,
        ),
    ];
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(LEGACY)).unwrap();
    let ids: Vec<_> = cfg.oauth.iter().map(|o| o.provider_id.as_str()).collect();
    assert_eq!(ids, ["default", "okta"]);
    assert!(cfg.oauth[0].unqualified_ids && !cfg.oauth[1].unqualified_ids);
    assert_eq!(
        cfg.oauth[0].forge_url.as_deref(),
        Some("https://api.github.com")
    );
    assert_eq!(
        cfg.oauth[1].client_secret, "s3",
        "secret resolved from the named env var"
    );
    assert_eq!(
        cfg.oauth[1].owners, cfg.oauth[0].owners,
        "owners are install-wide"
    );

    const BARE_EMAIL_TWO_PROVIDERS: &[(&str, &str)] = &[
        (
            "SCARAB_OAUTH_PROVIDERS",
            r#"[{"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"},
                    {"id":"b","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"}]"#,
        ),
        ("SCARAB_OAUTH_OWNERS", "ada@example.com"),
    ];
    const TWO_UNQUALIFIED: &[(&str, &str)] = &[(
        "SCARAB_OAUTH_PROVIDERS",
        r#"[{"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u","unqualified_ids":true},
                {"id":"b","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u","unqualified_ids":true}]"#,
    )];
    const ONE_FORGE_TWICE: &[(&str, &str)] = &[(
        "SCARAB_OAUTH_PROVIDERS",
        r#"[{"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u","forge_url":"https://git.example"},
                {"id":"b","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u","forge_url":"https://git.example/"}]"#,
    )];
    const DUP_ID: &[(&str, &str)] = &[(
        "SCARAB_OAUTH_PROVIDERS",
        r#"[{"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"},
                {"id":"a","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"}]"#,
    )];
    const BAD_ID: &[(&str, &str)] = &[(
        "SCARAB_OAUTH_PROVIDERS",
        r#"[{"id":"Git:Hub","client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"}]"#,
    )];
    for (env, needle) in [
        (BARE_EMAIL_TWO_PROVIDERS, "bare email"),
        (TWO_UNQUALIFIED, "both unqualified_ids"),
        (ONE_FORGE_TWICE, "both claim forge_url"),
        (DUP_ID, "configured twice"),
        (BAD_ID, "provider 1: `id` must be lowercase"),
    ] {
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(env))
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "want `{needle}` in: {err}");
    }
}

/// CodeQL #275: a bad `SCARAB_OAUTH_PROVIDERS` refuses the boot, and the
/// boot error, which reaches the Pod log, names the place and the shape but
/// never repeats a value. A list quoted by mistake parses as one string, and
/// serde_yaml's own message quoted that whole string, inline secret included.
#[test]
fn a_bad_provider_list_refuses_boot_without_echoing_its_values() {
    const SECRET: &str = "sekret-6f1c";
    let cases: [(String, &str); 6] = [
        (
            format!(
                r#""[{{\"id\":\"okta\",\"client_id\":\"o\",\"client_secret\":\"{SECRET}\"}}]""#
            ),
            "want a list of providers, found a string",
        ),
        (
            format!("[{{\"id\": \"okta\", \"client_secret\": \"{SECRET}\", "),
            "not valid YAML or JSON (line 1, column",
        ),
        (
            format!(
                r#"[{{"id":"okta","client_id":"o","client_secret":["{SECRET}"],"authorize_url":"u","token_url":"u","userinfo_url":"u"}}]"#
            ),
            "provider 1 field `client_secret` is a list, want a string",
        ),
        (
            format!(
                r#"[{{"id":"okta","client_id":"o","client_secret":"x","authorize_url":"u","token_url":"u","userinfo_url":"u","{SECRET}":"x"}}]"#
            ),
            "provider 1 has a field that is not one of id, name,",
        ),
        (
            format!(
                r#"[{{"id":"okta","client_secret":"{SECRET}","authorize_url":"u","token_url":"u","userinfo_url":"u"}}]"#
            ),
            "provider 1 is missing field `client_id`",
        ),
        (
            // The secret pasted where the variable's name belongs.
            format!(
                r#"[{{"id":"okta","client_id":"o","client_secret_env":"{SECRET}","authorize_url":"u","token_url":"u","userinfo_url":"u"}}]"#
            ),
            "client_secret_env names a variable that is unset",
        ),
    ];
    for (value, needle) in cases {
        // `dev_env` takes a static table; a few leaked bytes in a test are fine.
        let value: &'static str = Box::leak(value.into_boxed_str());
        let env: &'static [(&str, &str)] = Box::leak(Box::new([("SCARAB_OAUTH_PROVIDERS", value)]));
        let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(env))
            .unwrap_err()
            .to_string();
        assert!(err.contains(needle), "want `{needle}` in: {err}");
        assert!(!err.contains(SECRET), "the error repeats a value: {err}");
    }

    // serde_yaml still decides what is accepted: an unquoted number in a
    // string field (Helm's `toJson` of a numeric client id) boots as before.
    const NUMERIC_CLIENT_ID: &[(&str, &str)] = &[(
        "SCARAB_OAUTH_PROVIDERS",
        r#"[{"id":"okta","client_id":12345,"client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u"}]"#,
    )];
    let cfg = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(NUMERIC_CLIENT_ID),
    )
    .unwrap();
    assert_eq!(cfg.oauth[0].client_id, "12345");
}

/// Issue 308: `login: false` makes a provider link-only. Default `true`, so
/// an install that never sets it is unchanged; the legacy single provider
/// reads `SCARAB_OAUTH_LOGIN`. Refused at boot: a set nobody can sign in
/// with, and an email owners entry only a link-only provider could match.
/// Allowed: a Principal-id owners entry on a link-only provider, and
/// `unqualified_ids` with `login: false`.
#[test]
fn link_only_providers_and_what_refuses_boot() {
    const ENTRY: &str = r#""client_id":"x","client_secret":"y","authorize_url":"u","token_url":"u","userinfo_url":"u""#;
    let providers = |list: &str| -> Vec<(&'static str, String)> {
        vec![("SCARAB_OAUTH_PROVIDERS", list.to_string())]
    };
    let resolve = |env: Vec<(&'static str, String)>| {
        Config::resolve_from(&cli(Some("postgres://l/scarab")), move |k: &str| {
            if k == "SCARAB_DEV_INSECURE" {
                return Some("1".to_string());
            }
            env.iter()
                .find(|(key, _)| *key == k)
                .map(|(_, v)| v.clone())
        })
    };

    let cfg = resolve(providers(&format!(
        r#"[{{"id":"okta",{ENTRY}}},{{"id":"github",{ENTRY},"login":false,"unqualified_ids":true}}]"#
    )))
    .expect("unqualified_ids with login: false boots");
    let login: Vec<_> = cfg
        .oauth
        .iter()
        .map(|o| (o.provider_id.as_str(), o.login))
        .collect();
    assert_eq!(login, [("okta", true), ("github", false)], "default true");

    const LEGACY: &[(&str, &str)] = &[
        ("SCARAB_OAUTH_CLIENT_ID", "cid"),
        ("SCARAB_OAUTH_CLIENT_SECRET", "sekret"),
        (
            "SCARAB_OAUTH_AUTHORIZE_URL",
            "https://github.com/login/oauth/authorize",
        ),
        (
            "SCARAB_OAUTH_TOKEN_URL",
            "https://github.com/login/oauth/access_token",
        ),
        ("SCARAB_OAUTH_USERINFO_URL", "https://api.github.com/user"),
    ];
    let legacy = |login: Option<&str>| {
        let mut env: Vec<(&'static str, String)> =
            LEGACY.iter().map(|(k, v)| (*k, v.to_string())).collect();
        if let Some(v) = login {
            env.push(("SCARAB_OAUTH_LOGIN", v.to_string()));
        }
        env.extend(providers(&format!(r#"[{{"id":"okta",{ENTRY}}}]"#)));
        resolve(env)
    };
    assert!(legacy(None).unwrap().oauth[0].login, "legacy default true");
    assert!(legacy(Some("true")).unwrap().oauth[0].login);
    assert!(!legacy(Some("False")).unwrap().oauth[0].login);
    let err = legacy(Some("no")).unwrap_err().to_string();
    assert!(err.contains("SCARAB_OAUTH_LOGIN"), "{err}");
    // Without the legacy provider it would mean nothing: partial config.
    let mut lone = providers(&format!(r#"[{{"id":"okta",{ENTRY}}}]"#));
    lone.push(("SCARAB_OAUTH_LOGIN", "false".into()));
    assert!(matches!(
        resolve(lone).unwrap_err(),
        ConfigError::PartialOAuth(_)
    ));

    // A Principal-id owners entry on a link-only provider still names
    // that person.
    let mut env = providers(&format!(
        r#"[{{"id":"okta",{ENTRY}}},{{"id":"github",{ENTRY},"login":false}}]"#
    ));
    env.push((
        "SCARAB_OAUTH_OWNERS",
        "github:alice,okta:ada@example.com".into(),
    ));
    assert!(resolve(env).is_ok());

    let mut email_on_link_only = providers(&format!(
        r#"[{{"id":"okta",{ENTRY}}},{{"id":"github",{ENTRY},"login":false}}]"#
    ));
    email_on_link_only.push(("SCARAB_OAUTH_OWNERS", "github:ada@example.com".into()));
    for (env, needle) in [
        (
            providers(&format!(r#"[{{"id":"github",{ENTRY},"login":false}}]"#)),
            "nobody could sign in",
        ),
        (email_on_link_only, "which is link-only"),
    ] {
        let err = resolve(env).unwrap_err().to_string();
        assert!(err.contains(needle), "want `{needle}` in: {err}");
    }
}

/// A production env: OAuth login + a master key, no dev escape hatch,
/// plus `extra` (which wins).
fn prod_env(extra: Vec<(&'static str, String)>) -> impl Fn(&str) -> Option<String> {
    move |k: &str| {
        if let Some((_, v)) = extra.iter().find(|(key, _)| *key == k) {
            return Some(v.clone());
        }
        Some(
            match k {
                "SCARAB_MASTER_KEY" => key_b64(),
                "SCARAB_OAUTH_CLIENT_ID" => "cid".into(),
                "SCARAB_OAUTH_CLIENT_SECRET" => "sekret".into(),
                "SCARAB_OAUTH_AUTHORIZE_URL" => "https://idp.example/authorize".into(),
                "SCARAB_OAUTH_TOKEN_URL" => "https://idp.example/token".into(),
                "SCARAB_OAUTH_USERINFO_URL" => "https://idp.example/userinfo".into(),
                "SCARAB_PUBLIC_URL" => "https://ci.example.com".into(),
                _ => return None,
            }
            .to_string(),
        )
    }
}

/// ADR-0073 §8: production is `enforce`; there is no other mode.
#[test]
fn step_up_is_enforced_unless_dev_insecure_and_nothing_else_boots() {
    let cli = cli(Some("postgres://l/scarab"));
    let resolve = |extra| Config::resolve_from(&cli, prod_env(extra));

    let unset = resolve(vec![]).expect("a production config boots");
    assert_eq!(unset.step_up, StepUpMode::Enforce, "unset = enforce");
    assert_eq!(
        resolve(vec![("SCARAB_STEP_UP", "  ".into())])
            .unwrap()
            .step_up,
        StepUpMode::Enforce,
        "blank = enforce"
    );
    assert_eq!(
        resolve(vec![("SCARAB_STEP_UP", "enforce".into())])
            .unwrap()
            .step_up,
        StepUpMode::Enforce
    );
    for bad in ["off", "log", "false", "0", "enforced"] {
        assert_eq!(
            resolve(vec![("SCARAB_STEP_UP", bad.into())]).unwrap_err(),
            ConfigError::InvalidStepUpMode(bad.into()),
            "{bad}"
        );
    }
    let msg = ConfigError::InvalidStepUpMode("off".into()).to_string();
    assert!(msg.contains("no `off` or `log` mode"), "{msg}");

    // The dev escape hatch implies off — with an explicit opt back in.
    let dev = |v: Option<&str>| StepUpMode::resolve(v, true).unwrap();
    assert_eq!(dev(None), StepUpMode::Off);
    assert_eq!(dev(Some("off")), StepUpMode::Off);
    assert_eq!(dev(Some("log")), StepUpMode::Off);
    assert_eq!(dev(Some("enforce")), StepUpMode::Enforce);
    let devcfg = Config::resolve_from(&cli, dev_env(&[])).unwrap();
    assert_eq!(devcfg.step_up, StepUpMode::Off);
    assert!(devcfg
        .startup_report()
        .contains(&"step-up: OFF — SCARAB_DEV_INSECURE".to_string()));
    assert!(devcfg
        .boot_warnings()
        .iter()
        .any(|w| w.contains("STEP-UP OFF")));
}

/// Passkeys are bound to the public URL's origin, which must be https —
/// or plain http on a loopback host (a dev box opting in).
#[test]
fn enforced_step_up_needs_an_https_or_loopback_public_url() {
    let cli = cli(Some("postgres://l/scarab"));
    let with_url = |url: &str| {
        Config::resolve_from(&cli, prod_env(vec![("SCARAB_PUBLIC_URL", url.to_string())]))
    };
    assert_eq!(
        with_url("http://ci.example.com").unwrap_err(),
        ConfigError::StepUpNeedsHttpsUiUrl("http://ci.example.com".into())
    );
    assert!(matches!(
        with_url("ftp://ci.example.com").unwrap_err(),
        ConfigError::StepUpNeedsHttpsUiUrl(_)
    ));
    for ok in [
        "https://ci.example.com",
        "https://ci.example.com:8443/scarab",
        "http://localhost:8080",
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
    ] {
        assert!(with_url(ok).is_ok(), "{ok}");
    }
    let cfg = with_url("https://ci.example.com:8443").unwrap();
    assert!(
            cfg.startup_report().contains(
                &"step-up: enforced (ADR-0073; rpId=ci.example.com, origin=https://ci.example.com:8443)"
                    .to_string()
            ),
            "{:?}",
            cfg.startup_report()
        );
    assert!(!cfg.boot_warnings().iter().any(|w| w.contains("STEP-UP")));
}

/// `SCARAB_UI_URL` defaults to the public URL, and an explicit one is
/// what passkeys bind to: a staging stack whose public hostname serves
/// only `/webhooks/` signs in on `http://localhost:<port>`.
#[test]
fn the_ui_url_defaults_to_the_public_url_and_can_be_set() {
    let cli = cli(Some("postgres://l/scarab"));
    let resolve = |extra| Config::resolve_from(&cli, prod_env(extra));

    let default = resolve(vec![]).unwrap();
    assert_eq!(default.ui_url, "https://ci.example.com");
    let trailing = resolve(vec![(
        "SCARAB_PUBLIC_URL",
        "https://ci.example.com/".into(),
    )])
    .unwrap();
    assert_eq!(
        trailing.ui_url, "https://ci.example.com",
        "no trailing slash"
    );
    assert!(default.startup_report().contains(
        &"ui url: the public url (login callback, passkeys, confirmation links)".to_string()
    ));

    let local = resolve(vec![("SCARAB_UI_URL", "http://localhost:8080/".into())]).unwrap();
    assert_eq!(local.ui_url, "http://localhost:8080");
    assert_eq!(
        local.public_url, "https://ci.example.com",
        "webhooks stay public"
    );
    let report = local.startup_report();
    assert!(
        report.contains(
            &"ui url: http://localhost:8080 (login callback, passkeys, confirmation links)"
                .to_string()
        ),
        "{report:?}"
    );
    // The passkey origin is the UI URL's, not the public URL's.
    assert!(
        report.contains(
            &"step-up: enforced (ADR-0073; rpId=localhost, origin=http://localhost:8080)"
                .to_string()
        ),
        "{report:?}"
    );

    // A blank value is unset.
    assert_eq!(
        resolve(vec![("SCARAB_UI_URL", "  ".into())])
            .unwrap()
            .ui_url,
        "https://ci.example.com"
    );
}

/// An explicit `SCARAB_UI_URL` must be an http(s) URL with no query or
/// fragment, and with step-up enforced an https or loopback one — the
/// public URL being https does not rescue a plain-http UI URL.
#[test]
fn a_bad_ui_url_refuses_the_boot() {
    let cli = cli(Some("postgres://l/scarab"));
    let with_ui =
        |url: &str| Config::resolve_from(&cli, prod_env(vec![("SCARAB_UI_URL", url.to_string())]));
    for bad in [
        "localhost:8080",
        "ftp://ci.example.com",
        "https://user@ci.example.com",
        "https://ci.example.com/?next=/",
        "https://ci.example.com/#x",
    ] {
        assert!(
            matches!(with_ui(bad).unwrap_err(), ConfigError::InvalidUiUrl(ref v, _) if v == bad),
            "{bad}"
        );
    }
    assert_eq!(
        with_ui("http://ci.example.com").unwrap_err(),
        ConfigError::StepUpNeedsHttpsUiUrl("http://ci.example.com".into())
    );
    let msg = ConfigError::StepUpNeedsHttpsUiUrl("http://x".into()).to_string();
    assert!(msg.contains("SCARAB_UI_URL"), "{msg}");
    // Under the dev escape hatch step-up is off, so plain http boots.
    let dev = Config::resolve_from(
        &cli,
        dev_env(&[("SCARAB_UI_URL", "http://ci.example.com:8080")]),
    )
    .unwrap();
    assert_eq!(dev.ui_url, "http://ci.example.com:8080");
}

/// Without OAuth and without the dev escape hatch there is no boot at all
/// (ADR-0048 auth default-deny), so production never reaches the
/// dev-insecure synthetic Owner with step-up silently unwired.
#[test]
fn no_login_means_no_production_boot_so_step_up_cannot_be_bypassed_that_way() {
    let cli = cli(Some("postgres://l/scarab"));
    let env = |k: &str| (k == "SCARAB_MASTER_KEY").then(key_b64);
    assert_eq!(
        Config::resolve_from(&cli, env).unwrap_err(),
        ConfigError::NoAuthenticator
    );
    // A dev box that asked for enforce without login is told it is inert.
    let cfg = Config::resolve_from(&cli, dev_env(&[("SCARAB_STEP_UP", "enforce")])).unwrap();
    assert_eq!(cfg.step_up, StepUpMode::Enforce);
    assert!(cfg
        .boot_warnings()
        .iter()
        .any(|w| w.contains("STEP-UP INACTIVE")));
}

#[test]
fn oauth_issuer_is_optional_but_never_silently_ignored() {
    const FIVE: &[(&str, &str)] = &[
        ("SCARAB_OAUTH_CLIENT_ID", "cid"),
        ("SCARAB_OAUTH_CLIENT_SECRET", "sekret"),
        (
            "SCARAB_OAUTH_AUTHORIZE_URL",
            "https://idp.example/authorize",
        ),
        ("SCARAB_OAUTH_TOKEN_URL", "https://idp.example/token"),
        ("SCARAB_OAUTH_USERINFO_URL", "https://idp.example/userinfo"),
        ("SCARAB_OAUTH_OWNERS", " ada@example.com ,8f3c-opaque "),
    ];
    const WITH_ISSUER: &[(&str, &str)] = &[
        ("SCARAB_OAUTH_CLIENT_ID", "cid"),
        ("SCARAB_OAUTH_CLIENT_SECRET", "sekret"),
        (
            "SCARAB_OAUTH_AUTHORIZE_URL",
            "https://idp.example/authorize",
        ),
        ("SCARAB_OAUTH_TOKEN_URL", "https://idp.example/token"),
        ("SCARAB_OAUTH_USERINFO_URL", "https://idp.example/userinfo"),
        ("SCARAB_OAUTH_ISSUER", "https://dex.example/"),
    ];
    const ISSUER_ONLY: &[(&str, &str)] = &[("SCARAB_OAUTH_ISSUER", "https://dex.example")];

    // Plain OAuth2 (the GitHub shape): no issuer, so no id_token is trusted.
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(FIVE)).unwrap();
    let oauth = cfg.oauth.first().expect("five knobs enable login");
    assert_eq!(oauth.oidc_issuer, None);
    assert_eq!(oauth.owners, vec!["ada@example.com", "8f3c-opaque"]);

    // OIDC mode.
    let cfg =
        Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(WITH_ISSUER)).unwrap();
    assert_eq!(
        cfg.oauth[0].oidc_issuer.as_deref(),
        Some("https://dex.example/")
    );

    // The issuer alone cannot quietly do nothing.
    let err =
        Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(ISSUER_ONLY)).unwrap_err();
    let msg = err.to_string();
    for key in [
        "SCARAB_OAUTH_CLIENT_ID",
        "SCARAB_OAUTH_CLIENT_SECRET",
        "SCARAB_OAUTH_AUTHORIZE_URL",
        "SCARAB_OAUTH_TOKEN_URL",
        "SCARAB_OAUTH_USERINFO_URL",
    ] {
        assert!(msg.contains(key), "{msg}");
    }
}

#[test]
fn no_warnings_without_the_dev_flag_path() {
    // A dev boot with a persistent key still warns about auth, but not KEK.
    let k = key_b64();
    let env = move |key: &str| match key {
        "SCARAB_DEV_INSECURE" => Some("1".to_string()),
        "SCARAB_MASTER_KEY" => Some(k.clone()),
        _ => None,
    };
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    let warnings = cfg.boot_warnings().join("\n");
    assert!(warnings.contains("AUTH DISABLED"), "{warnings}");
    assert!(!warnings.contains("EPHEMERAL SECRET KEY"), "{warnings}");
}
