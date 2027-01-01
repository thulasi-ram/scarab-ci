//! The plugin runtime's knobs and the broker listener.

use crate::base::config::cli::Role;
use crate::base::config::declared::connections::is_provider_id;
use crate::base::config::error::ConfigError;
use crate::base::config::plugins::{
    listeners_clash, PluginsConfig, DEFAULT_BROKER_ADDR, DEFAULT_PLUGIN_NAMESPACE,
};
use crate::base::config::*;

use crate::base::config::tests::{cli, dev_env};

/// The plugin knobs from a fixed env (ADR-0072), with or without the dev
/// escape hatch.
fn plugins_from(
    pairs: &'static [(&'static str, &'static str)],
    dev_insecure: bool,
) -> Result<PluginsConfig, ConfigError> {
    let env = |k: &str| {
        pairs
            .iter()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| v.to_string())
    };
    PluginsConfig::resolve(&env, dev_insecure, "0.0.0.0:8080", "scarab")
}

#[test]
fn plugins_are_off_unless_asked_for_and_reported_either_way() {
    let off = plugins_from(&[], false).unwrap();
    assert!(!off.enabled);
    assert_eq!(off.broker_addr, DEFAULT_BROKER_ADDR);
    assert_eq!(off.namespace, DEFAULT_PLUGIN_NAMESPACE);
    assert!(
        plugins_from(&[("SCARAB_PLUGINS", "on")], false)
            .unwrap()
            .enabled
    );

    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
    let report = cfg.startup_report().join("\n");
    assert!(report.contains("plugins: off"), "{report}");
    let cfg = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[("SCARAB_PLUGINS", "on")]),
    )
    .unwrap();
    let report = cfg.startup_report().join("\n");
    assert!(report.contains("plugins: ON"), "{report}");
    assert!(
        report.contains("every broker call is refused"),
        "no verifier is said out loud: {report}"
    );
    assert!(
        report.contains("broker peer UNSET"),
        "a runtime that will refuse its namespace is said out loud: {report}"
    );
}

#[test]
fn junk_plugin_knobs_refuse_boot() {
    for pairs in [
        &[("SCARAB_PLUGINS", "yes")][..],
        &[("SCARAB_BROKER_ADDR", "localhost")],
        &[
            ("SCARAB_PLUGINS", "on"),
            ("SCARAB_BROKER_ADDR", "0.0.0.0:8080"),
        ],
        // The API's port on a narrower or IPv6 address is still its
        // socket: a string compare let these through (red-team F-8).
        &[
            ("SCARAB_PLUGINS", "on"),
            ("SCARAB_BROKER_ADDR", "127.0.0.1:8080"),
        ],
        &[
            ("SCARAB_PLUGINS", "on"),
            ("SCARAB_BROKER_ADDR", "[::]:8080"),
        ],
        &[("SCARAB_PLUGIN_NAMESPACE", "Scarab_Plugins")],
        // A namespace of its own: never the step namespace
        // (SCARAB_NAMESPACE, `scarab` here), never Kubernetes'.
        &[
            ("SCARAB_PLUGINS", "on"),
            ("SCARAB_PLUGIN_NAMESPACE", "scarab"),
        ],
        &[
            ("SCARAB_PLUGINS", "on"),
            ("SCARAB_PLUGIN_NAMESPACE", "default"),
        ],
        &[
            ("SCARAB_PLUGINS", "on"),
            ("SCARAB_PLUGIN_NAMESPACE", "kube-system"),
        ],
        &[("SCARAB_PLUGIN_BROKER_URL", "scarab-broker:8090")],
        &[("SCARAB_PLUGIN_BROKER_URL", "http://user:pw@broker:8090")],
        &[("SCARAB_PLUGIN_BROKER_PEER", "10.0.0.1/32")],
        // The one egress allowance must name the broker, not a network
        // or every Pod of a namespace (ADR-0072 §9).
        &[("SCARAB_PLUGIN_BROKER_PEER", "cidr:0.0.0.0/0")],
        &[("SCARAB_PLUGIN_BROKER_PEER", "pods:scarab:")],
        &[("SCARAB_DEV_PLUGIN_TOKENS", "not-an-id=tok")],
        &[("SCARAB_DEV_PLUGIN_TOKENS", "0123456789=")],
        &[("SCARAB_DEV_PLUGIN_TOKENS", "0123456789=a,abcdefabcd=a")],
        &[("SCARAB_DEV_PLUGIN_ALLOW_TAG", "maybe")],
        // A misspelled toleration field would be dropped and every
        // plugin Pod left Pending (git-bug 1b8202c).
        &[(
            "SCARAB_PLUGIN_PLACEMENT",
            r#"{"tolerations":[{"key":"k","efect":"NoSchedule"}]}"#,
        )],
        &[("SCARAB_PLUGIN_PLACEMENT", "tolerations: []")],
    ] {
        assert!(
            matches!(
                plugins_from(pairs, true),
                Err(ConfigError::InvalidPlugins(_))
            ),
            "{pairs:?}"
        );
    }
}

#[test]
fn the_dev_plugin_knobs_exist_only_under_dev_insecure_and_are_loud() {
    for pairs in [
        &[("SCARAB_DEV_PLUGIN_TOKENS", "0123456789=secret")][..],
        &[("SCARAB_DEV_PLUGIN_ALLOW_TAG", "1")],
    ] {
        assert!(
            matches!(
                plugins_from(pairs, false),
                Err(ConfigError::InvalidPlugins(_))
            ),
            "{pairs:?}"
        );
    }
    let dev = plugins_from(
        &[
            (
                "SCARAB_DEV_PLUGIN_TOKENS",
                "0123456789=secret, abcdefabcd=other",
            ),
            ("SCARAB_DEV_PLUGIN_ALLOW_TAG", "1"),
        ],
        true,
    )
    .unwrap();
    assert!(dev.dev_allow_tag);
    let ids: Vec<&str> = dev.dev_tokens.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, vec!["0123456789", "abcdefabcd"]);

    let cfg = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[
            ("SCARAB_DEV_PLUGIN_TOKENS", "0123456789=dev-tok-7f3c9a1e"),
            ("SCARAB_DEV_PLUGIN_ALLOW_TAG", "1"),
        ]),
    )
    .unwrap();
    let warnings = cfg.boot_warnings().join("\n");
    assert!(warnings.contains("DEV PLUGIN TOKENS"), "{warnings}");
    assert!(warnings.contains("PLUGIN TAG INSTALLS"), "{warnings}");
    assert!(
        // A distinctive value: "secret" alone also matches field NAMES
        // such as `github_webhook_secret` in the Debug output.
        !format!("{cfg:?}").contains("dev-tok-7f3c9a1e"),
        "a dev token never reaches Debug output"
    );
}

#[test]
fn listeners_clash_by_socket_not_by_string() {
    for (broker, api) in [
        ("0.0.0.0:8080", "0.0.0.0:8080"),
        ("127.0.0.1:8080", "0.0.0.0:8080"),
        ("0.0.0.0:8080", "127.0.0.1:8080"),
        ("[::]:8080", "0.0.0.0:8080"),
        ("10.0.0.5:8080", "10.0.0.5:8080"),
    ] {
        assert!(listeners_clash(broker, api), "{broker} vs {api}");
    }
    for (broker, api) in [
        ("0.0.0.0:8090", "0.0.0.0:8080"),
        ("127.0.0.1:8080", "10.0.0.5:8080"),
        ("[::1]:8080", "127.0.0.1:8080"),
    ] {
        assert!(!listeners_clash(broker, api), "{broker} vs {api}");
    }
}

#[test]
fn only_the_api_roles_serve_the_broker() {
    assert!(Role::Converged.serves_broker());
    assert!(Role::Api.serves_broker());
    for role in [
        Role::Scheduler,
        Role::Executor,
        Role::Webhook,
        Role::Workspace,
    ] {
        assert!(!role.serves_broker(), "{role:?}");
    }
}

#[test]
fn no_login_provider_may_mint_plugin_or_service_account_handles() {
    assert!(!is_provider_id("plugin"));
    assert!(!is_provider_id("service"));
    assert!(is_provider_id("plugins"));
}

#[test]
fn the_frame_origin_is_a_bare_origin_or_unset() {
    assert_eq!(plugins_from(&[], false).unwrap().frame_origin, None);
    for (raw, want) in [
        ("https://frames.example.com", "https://frames.example.com"),
        ("https://frames.example.com/", "https://frames.example.com"),
        ("http://localhost:8080", "http://localhost:8080"),
        (
            "HTTPS://Frames.Example.com:443",
            "https://frames.example.com",
        ),
    ] {
        let pairs: &'static [(&'static str, &'static str)] =
            Box::leak(Box::new([("SCARAB_PLUGIN_FRAME_ORIGIN", raw)]));
        assert_eq!(
            plugins_from(pairs, false).unwrap().frame_origin.as_deref(),
            Some(want),
            "{raw}"
        );
    }
    for raw in [
        "frames.example.com",
        "ftp://frames.example.com",
        "https://frames.example.com/v1",
        "https://frames.example.com/?a",
        "https://frames.example.com/#a",
        "https://u:p@frames.example.com",
    ] {
        let pairs: &'static [(&'static str, &'static str)] =
            Box::leak(Box::new([("SCARAB_PLUGIN_FRAME_ORIGIN", raw)]));
        let refused = plugins_from(pairs, false);
        assert!(
            matches!(&refused, Err(ConfigError::InvalidPlugins(_))),
            "{raw}"
        );
        // The value can carry credentials, and a boot error goes to the Pod log.
        let msg = refused.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!msg.contains(raw), "the refusal repeats the value: {msg}");
    }
}
