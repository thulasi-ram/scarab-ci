//! The step credential rules that need no I/O: what a registration may
//! declare, an identity's settings against it, the Step's environment, and
//! which exchange requests the broker forwards.

use serde_json::{json, Map, Value};

use super::*;
use crate::ConnectionSlot;

/// A registration shaped like a cloud's certificate-for-session exchange:
/// three settings, one request whose every header and body field is bound,
/// and two environment variables.
fn registration() -> StepCredentialRegistration {
    serde_json::from_value(json!({
        "settings": {
            "role": {"pattern": "role/[a-z0-9-]+"},
            "region": {"pattern": "[a-z]{2}-[a-z]+-[0-9]"},
            "profile": {"pattern": "profile/[a-z0-9-]+", "optional": true}
        },
        "exchange": {
            "connection": "sessions",
            "requests": {
                "create_session": {
                    "method": "POST",
                    "path": "/sessions",
                    "headers": {
                        "content-type": {"constant": "application/json"},
                        "x-cert": "issued_certificate",
                        "x-date": {"pattern": "[0-9]{8}T[0-9]{6}Z"},
                        "authorization": {"pattern": "SIG [A-Za-z0-9/+=]+"}
                    },
                    "body": {
                        "roleArn": {"setting": "role"},
                        "durationSeconds": {"constant": 900}
                    }
                }
            }
        },
        "env": {
            "CLOUD_CREDENTIALS_URI": "credential_server_url",
            "CLOUD_TOKEN_FILE": "credential_server_token_file",
            "CLOUD_REGION": {"setting": "region"}
        }
    }))
    .unwrap()
}

fn passthrough(name: &str) -> ConnectionSlot {
    ConnectionSlot {
        name: name.into(),
        auth_schemes: vec!["none".into()],
        read_rules: Vec::new(),
        multiple: false,
    }
}

fn settings() -> Map<String, Value> {
    json!({"role": "role/deploy", "region": "eu-west-1"})
        .as_object()
        .unwrap()
        .clone()
}

fn headers(cert: &str) -> Vec<(String, String)> {
    vec![
        ("host".into(), "broker:8443".into()),
        ("content-length".into(), "40".into()),
        (PLUGIN_BROKER_TOKEN_HEADER.into(), "sa-token".into()),
        (PLUGIN_EXCHANGE_TOKEN_HEADER.into(), "xt".into()),
        ("content-type".into(), "application/json".into()),
        ("x-cert".into(), cert.into()),
        ("x-date".into(), "20261209T101500Z".into()),
        ("authorization".into(), "SIG abc/def+=".into()),
    ]
}

const BODY: &[u8] = br#"{"roleArn":"role/deploy","durationSeconds":900}"#;

fn try_match(
    headers: &[(String, String)],
    body: &[u8],
    issued: Option<&str>,
) -> Result<String, ExchangeRefusal> {
    let reg = registration();
    let settings = settings();
    let bindings = ExchangeBindings {
        settings: &settings,
        issued_certificate: issued,
    };
    match_exchange_request(&reg, &bindings, "POST", "/sessions", None, headers, body)
        .map(|m| m.name.to_string())
}

#[test]
fn a_registration_with_every_part_bound_is_valid() {
    registration().validate(&[passthrough("sessions")]).unwrap();
}

#[test]
fn the_exchange_needs_a_passthrough_slot_and_every_passthrough_slot_an_exchange() {
    let reg = registration();
    let bearer = ConnectionSlot {
        name: "sessions".into(),
        auth_schemes: vec!["bearer".into()],
        read_rules: Vec::new(),
        multiple: false,
    };
    assert!(reg.validate(&[bearer]).is_err());
    assert!(reg.validate(&[]).is_err());
    assert!(reg
        .validate(&[passthrough("sessions"), passthrough("other")])
        .is_err());
}

#[test]
fn a_binding_must_name_a_declared_setting() {
    let mut reg = registration();
    reg.env
        .insert("CLOUD_ROLE".into(), EnvBinding::Setting("nope".into()));
    assert!(reg.validate(&[passthrough("sessions")]).is_err());

    let mut reg = registration();
    reg.exchange
        .requests
        .get_mut("create_session")
        .unwrap()
        .body
        .insert("x".into(), ValueBinding::Setting("nope".into()));
    assert!(reg.validate(&[passthrough("sessions")]).is_err());
}

#[test]
fn a_rule_may_not_declare_a_transport_or_scarab_header() {
    for header in ["host", "content-length", "x-scarab-exchange-token"] {
        let mut reg = registration();
        reg.exchange
            .requests
            .get_mut("create_session")
            .unwrap()
            .headers
            .insert(header.into(), ValueBinding::Constant(json!("x")));
        assert!(
            reg.validate(&[passthrough("sessions")]).is_err(),
            "{header}"
        );
    }
}

#[test]
fn a_header_constant_is_a_string_and_a_pattern_compiles() {
    let mut reg = registration();
    let rule = reg.exchange.requests.get_mut("create_session").unwrap();
    rule.headers
        .insert("x-n".into(), ValueBinding::Constant(json!(1)));
    assert!(reg.validate(&[passthrough("sessions")]).is_err());

    let mut reg = registration();
    reg.settings.insert(
        "bad".into(),
        SettingRule {
            pattern: "(".into(),
            optional: false,
        },
    );
    assert!(reg.validate(&[passthrough("sessions")]).is_err());
}

/// Kills: a body field the Plugin fills as it likes (the role, the
/// account), which the ADR binds to a setting, the certificate or a
/// constant.
#[test]
fn a_body_field_is_never_bound_to_a_pattern() {
    let mut reg = registration();
    reg.exchange
        .requests
        .get_mut("create_session")
        .unwrap()
        .body
        .insert(
            "signature".into(),
            ValueBinding::Pattern("[0-9a-f]{64}".into()),
        );
    let err = reg.validate(&[passthrough("sessions")]).unwrap_err();
    assert!(
        err.to_string().contains("a pattern binds a header only"),
        "{err}"
    );
}

/// Kills: a header pattern that pins nothing, so a Plugin could put any
/// value (another account's signature scope, a second credential) in it.
#[test]
fn a_header_pattern_that_admits_any_value_is_refused() {
    for loose in [
        ".*",
        ".+",
        "^.*$",
        "^.+$",
        "(?s).*",
        "[ -~]{1,300}",
        "[^\\n]{1,500}",
        "[0-9]*",
        "x?",
    ] {
        let mut reg = registration();
        reg.exchange
            .requests
            .get_mut("create_session")
            .unwrap()
            .headers
            .insert("x-loose".into(), ValueBinding::Pattern(loose.into()));
        let err = reg.validate(&[passthrough("sessions")]).unwrap_err();
        assert!(
            err.to_string().contains("admits any value"),
            "{loose}: {err}"
        );
    }
    // The fixture's own: a date and a signature.
    assert!(registration().validate(&[passthrough("sessions")]).is_ok());
}

#[test]
fn an_exchange_path_is_literal_and_cannot_be_read_two_ways() {
    for bad in [
        "sessions", "/a//b", "/a/../b", "/a/./b", "/a?b", "/a%2Fb", "/a/*",
    ] {
        let mut reg = registration();
        reg.exchange
            .requests
            .get_mut("create_session")
            .unwrap()
            .path = bad.into();
        assert!(reg.validate(&[passthrough("sessions")]).is_err(), "{bad}");
    }
}

#[test]
fn names_that_change_a_tools_code_trust_or_traffic_are_refused() {
    for name in [
        "LD_PRELOAD",
        "DYLD_INSERT_LIBRARIES",
        "HTTPS_PROXY",
        "https_proxy",
        "NODE_OPTIONS",
        "BASH_ENV",
        "ENV",
        "PYTHONPATH",
        "PERL5OPT",
        "RUBYOPT",
        "JAVA_TOOL_OPTIONS",
        "AWS_ENDPOINT_URL",
        "AWS_ENDPOINT_URL_STS",
        "AWS_CA_BUNDLE",
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
        "PATH",
        "HOME",
        "SCARAB_RUN",
        "SCARAB_ANYTHING",
        "GIT_SSH_COMMAND",
        "DOCKER_CONFIG",
        "SSH_ASKPASS",
        "1BAD",
        "A-B",
        // Code a tool runs or loads.
        "NODE_EXTRA_CA_CERTS",
        "npm_config_registry",
        "YARN_RC_FILENAME",
        "PIP_INDEX_URL",
        "UV_INDEX_URL",
        "GOFLAGS",
        "GOPROXY",
        "GONOSUMDB",
        "GOPRIVATE",
        "CGO_LDFLAGS",
        "RUSTFLAGS",
        "RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "MAVEN_OPTS",
        "GRADLE_OPTS",
        "CLASSPATH",
        "RUBYLIB",
        "GEM_HOME",
        "BUNDLE_GEMFILE",
        "PERLLIB",
        "HELM_PLUGINS",
        "CLOUDSDK_CORE_PROJECT",
        "TF_PLUGIN_CACHE_DIR",
        "TF_CLI_ARGS",
        // Configuration files.
        "TF_CLI_CONFIG_FILE",
        "AWS_CONFIG_FILE",
        "BOTO_CONFIG",
        "CURL_HOME",
        "WGETRC",
        "XDG_CONFIG_HOME",
        // TLS trust.
        "OPENSSL_CONF",
        "SSLKEYLOGFILE",
        "VAULT_CACERT",
        "REDIS_CAFILE",
        "VAULT_SKIP_VERIFY",
        "GIT_SSL_NO_VERIFY",
        "NODE_TLS_REJECT_UNAUTHORIZED",
        "TLS_VERIFY",
        "HELM_INSECURE",
        "MY_INSECURE_REGISTRIES",
        "CURL_CAPATH",
        // Where traffic goes.
        "AWS_EC2_METADATA_SERVICE_ENDPOINT",
        "ENDPOINT",
        "HOSTALIASES",
        "LOCALDOMAIN",
        "RES_OPTIONS",
        "VAULT_ADDR",
        // Programs a tool starts, and runtime start-up hooks (flow audit
        // 0.18.0 L17c).
        "PAGER",
        "AWS_PAGER",
        "MANPAGER",
        "EDITOR",
        "KUBE_EDITOR",
        "VISUAL",
        "BROWSER",
        "LESSOPEN",
        "LESSCLOSE",
        "DOTNET_STARTUP_HOOKS",
        "CORECLR_PROFILER_PATH",
        "PHPRC",
        "LUA_INIT",
        "ERL_AFLAGS",
        "ZDOTDIR",
        // Servers and sockets a client connects to.
        "KUBERNETES_SERVICE_HOST",
        "KUBERNETES_SERVICE_PORT",
        "PGHOST",
        "PGSERVICEFILE",
        "PGPASSFILE",
        "MYSQL_UNIX_PORT",
        "SSH_AUTH_SOCK",
        "CONSUL_HTTP_ADDR",
        "REDIS_HOST",
    ] {
        assert!(step_env_name_refusal(name).is_some(), "{name}");
    }
    for name in [
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
        "AWS_REGION",
        "AWS_ROLE_ARN",
        "GOOGLE_CLOUD_PROJECT",
        "CLOUD_REGION",
        "CLOUD_CREDENTIALS_URI",
        "PGP_KEY_ID",
    ] {
        assert_eq!(step_env_name_refusal(name), None, "{name}");
    }
    let mut reg = registration();
    reg.env
        .insert("LD_PRELOAD".into(), EnvBinding::CredentialServerTokenFile);
    assert!(reg.validate(&[passthrough("sessions")]).is_err());
}

#[test]
fn identity_settings_are_checked_against_the_declared_ones() {
    let reg = registration();
    let check = |v: Value| reg.check_identity_settings(v.as_object().unwrap());
    assert!(check(json!({"role": "role/deploy", "region": "eu-west-1"})).is_ok());
    assert!(
        check(json!({"role": "role/deploy", "region": "eu-west-1", "profile": "profile/ci"}))
            .is_ok()
    );
    // Unknown key, missing required key, a value its pattern does not
    // match whole, a value that is not a string.
    assert!(check(json!({"role": "role/deploy", "region": "eu-west-1", "x": "y"})).is_err());
    assert!(check(json!({"role": "role/deploy"})).is_err());
    assert!(check(json!({"role": "role/deploy evil", "region": "eu-west-1"})).is_err());
    assert!(check(json!({"role": "xrole/deploy", "region": "eu-west-1"})).is_err());
    assert!(check(json!({"role": 7, "region": "eu-west-1"})).is_err());
}

#[test]
fn the_steps_environment_is_resolved_from_core_values_and_settings() {
    let env = registration()
        .resolve_env("deploy-aws", &settings())
        .unwrap();
    assert_eq!(
        env,
        vec![
            (
                "CLOUD_CREDENTIALS_URI".to_string(),
                format!(
                    "http://127.0.0.1:{}/deploy-aws",
                    scarab_pipeline::CLOUD_IDENTITY_CREDENTIAL_SERVER_PORT
                )
            ),
            ("CLOUD_REGION".to_string(), "eu-west-1".to_string()),
            (
                "CLOUD_TOKEN_FILE".to_string(),
                scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE.to_string()
            ),
        ]
    );
}

#[test]
fn a_request_with_every_binding_held_is_forwarded_with_its_declared_headers() {
    let reg = registration();
    let settings = settings();
    let bindings = ExchangeBindings {
        settings: &settings,
        issued_certificate: Some("CERT"),
    };
    let sent = headers("CERT");
    let m =
        match_exchange_request(&reg, &bindings, "POST", "/sessions", None, &sent, BODY).unwrap();
    assert_eq!(m.name, "create_session");
    let names: Vec<&str> = m.headers.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["content-type", "x-cert", "x-date", "authorization"]);
}

#[test]
fn the_certificate_must_be_the_one_issued_for_this_exchange() {
    assert!(try_match(&headers("CERT"), BODY, Some("CERT")).is_ok());
    assert!(try_match(&headers("OTHER"), BODY, Some("CERT")).is_err());
    assert!(try_match(&headers("CERT"), BODY, None).is_err());
}

#[test]
fn a_header_not_declared_missing_or_twice_is_refused() {
    let mut extra = headers("CERT");
    extra.push(("accept-encoding".into(), "gzip".into()));
    assert!(matches!(
        try_match(&extra, BODY, Some("CERT")),
        Err(ExchangeRefusal::Header { .. })
    ));
    let missing: Vec<_> = headers("CERT")
        .into_iter()
        .filter(|(n, _)| n != "x-date")
        .collect();
    assert!(try_match(&missing, BODY, Some("CERT")).is_err());
    let mut twice = headers("CERT");
    twice.push(("x-date".into(), "20261209T101500Z".into()));
    assert!(try_match(&twice, BODY, Some("CERT")).is_err());
    let mut bad_pattern = headers("CERT");
    bad_pattern.retain(|(n, _)| n != "x-date");
    bad_pattern.push(("x-date".into(), "yesterday".into()));
    assert!(try_match(&bad_pattern, BODY, Some("CERT")).is_err());
}

#[test]
fn a_body_field_that_breaks_its_binding_or_is_not_declared_is_refused() {
    let ok = |body: &[u8]| try_match(&headers("CERT"), body, Some("CERT"));
    // Another account's role, the constant changed, a field more, a field
    // less, a key twice (another reader may take the second), not JSON.
    for body in [
        br#"{"roleArn":"role/other","durationSeconds":900}"#.as_slice(),
        br#"{"roleArn":"role/deploy","durationSeconds":43200}"#,
        br#"{"roleArn":"role/deploy","durationSeconds":900,"x":1}"#,
        br#"{"roleArn":"role/deploy"}"#,
        br#"{"roleArn":"role/deploy","durationSeconds":900,"roleArn":"role/other"}"#,
        br#"["role/deploy"]"#,
        b"",
    ] {
        assert!(
            matches!(ok(body), Err(ExchangeRefusal::Body { .. })),
            "{}",
            String::from_utf8_lossy(body)
        );
    }
}

#[test]
fn another_method_path_or_any_query_is_refused() {
    let reg = registration();
    let settings = settings();
    let bindings = ExchangeBindings {
        settings: &settings,
        issued_certificate: Some("CERT"),
    };
    let sent = headers("CERT");
    for (method, path) in [
        ("GET", "/sessions"),
        ("POST", "/sessions/"),
        ("POST", "/Sessions"),
    ] {
        assert!(matches!(
            match_exchange_request(&reg, &bindings, method, path, None, &sent, BODY),
            Err(ExchangeRefusal::NoRule(_))
        ));
    }
    assert_eq!(
        match_exchange_request(
            &reg,
            &bindings,
            "POST",
            "/sessions",
            Some("a=b"),
            &sent,
            BODY
        ),
        Err(ExchangeRefusal::Query)
    );
}

#[test]
fn the_registration_describes_every_binding() {
    let lines = registration().describe();
    assert!(lines.iter().any(|l| l
        .starts_with("exchange create_session: POST /sessions on connection sessions")
        && l.contains("header x-cert = the issued certificate")
        && l.contains("body \"roleArn\" = setting role")));
    assert!(lines
        .iter()
        .any(|l| l == "env CLOUD_TOKEN_FILE = the credential server's token file"));
    assert_eq!(
        registration().plugin_chosen_values(),
        [
            "exchange create_session: header authorization",
            "exchange create_session: header x-date"
        ]
    );
}
