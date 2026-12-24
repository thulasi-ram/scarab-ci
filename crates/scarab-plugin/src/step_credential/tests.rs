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

// --- the host template, setting values, patterns and response headers ------

const HOST: &str = "sessions.{region}.vendor.example";
const TEMPLATE: &str = "https://sessions.{region}.vendor.example";

/// The fixture, with `host` declared.
fn with_host(host: &str) -> StepCredentialRegistration {
    let mut reg = registration();
    reg.exchange.host = Some(host.into());
    reg
}

/// The fixture's one exchange request.
fn rule(reg: &mut StepCredentialRegistration) -> &mut ExchangeRequestRule {
    reg.exchange.requests.get_mut("create_session").unwrap()
}

/// Why `reg` is refused.
fn refusal(reg: &StepCredentialRegistration) -> String {
    match reg.validate(&[passthrough("sessions")]) {
        Ok(()) => panic!("accepted: {reg:?}"),
        Err(e) => e.to_string(),
    }
}

/// Each row changes one thing in the accepted host `sessions.{region}.vendor
/// .example`, and the message names the rule it breaks.
///
/// Kills: a template that can name a host outside the vendor's domain (two
/// blanks, a blank that is a part of a label, one literal label after it), an
/// IP address, or a destination with a scheme, port or path of its own.
#[test]
fn a_host_is_one_blank_label_under_a_fixed_domain() {
    let long = "a".repeat(63);
    let no_label = "neither a DNS label";
    for (host, why) in [
        (
            "sessions.{region}.{role}.vendor.example",
            "exactly one `{setting}`",
        ),
        ("sessions.eu.vendor.example", "exactly one `{setting}`"),
        ("sessions-{region}.vendor.example", no_label),
        ("sessions.{}.vendor.example", no_label),
        ("sessions.{region}.vendor.example:8443", no_label),
        ("https://sessions.{region}.vendor.example", no_label),
        ("sessions.{region}.vendor.example/x", no_label),
        ("Sessions.{region}.vendor.example", no_label),
        (
            "sessions.{zone}.vendor.example",
            "setting `zone`, which is not declared",
        ),
        (
            "sessions.{profile}.vendor.example",
            "`profile`, which is optional",
        ),
        ("sessions.{region}.example", "at least two literal labels"),
        (
            "sessions.{region}.vendor.1",
            "last label starts with a letter",
        ),
        (
            &format!("{long}.{long}.{long}.{{region}}.vendor.example"),
            "longer than 253 characters",
        ),
    ] {
        let refused = refusal(&with_host(host));
        assert!(
            refused.contains("the exchange's host") && refused.contains(why),
            "{host}: {refused}"
        );
    }
    let mut any = with_host(HOST);
    any.settings.get_mut("region").unwrap().pattern = ".*".into();
    let refused = refusal(&any);
    assert!(
        refused.contains("the exchange's host") && refused.contains("admits any value"),
        "{refused}"
    );

    // 253 characters with a 63-character label in the blank, the most DNS has.
    let longest = format!("{long}.{{region}}.{long}.{}.example", "a".repeat(53));
    for host in [HOST, "{region}.vendor.example", &longest] {
        with_host(host)
            .validate(&[passthrough("sessions")])
            .unwrap_or_else(|e| panic!("{host}: {e}"));
    }
    let too_long = longest.replace("example", "examples");
    assert!(refusal(&with_host(&too_long)).contains("longer than 253"));

    let with = with_host(HOST).describe();
    let added: Vec<_> = with
        .iter()
        .filter(|line| !registration().describe().contains(line))
        .collect();
    assert_eq!(
        added,
        [
            "exchange host = https://sessions.{region}.vendor.example, {region} = setting region \
          (one DNS label)"
        ]
    );
}

/// The two places that read a setting for the host refuse the same values:
/// the check of an identity, when it is defined and at each launch, and the
/// host itself, for each request. Neither message holds the value.
///
/// Kills: one of them checking less than the other; a value that leaves the
/// approved domain; an identity's setting in an error more people read.
#[test]
fn a_setting_fills_the_host_only_as_one_label_its_pattern_admits() {
    const REGION: &str = "[a-z]{2}-[a-z]+-[0-9]";
    // Admits all below, so that the refusal is the label rule's.
    const LOOSE: &str = "[^/]{0,80}";
    const LABEL: &str = "must be one DNS label";
    let sixty_four = "a".repeat(64);
    for (pattern, value, why) in [
        (LOOSE, json!("acct.two"), LABEL),
        (LOOSE, json!("ACCT"), LABEL),
        (LOOSE, json!(sixty_four), LABEL),
        (LOOSE, json!("-acct"), LABEL),
        (LOOSE, json!("acct-"), LABEL),
        (LOOSE, json!(""), LABEL),
        (LOOSE, json!("acct@two"), LABEL),
        (LOOSE, json!("acct\u{ff0e}two"), LABEL),
        (LOOSE, json!("acct%2etwo"), LABEL),
        (LOOSE, json!(7), "must be a string"),
        (LOOSE, Value::Null, "must be a string"),
        (REGION, json!("eu-west-1x"), "does not match"),
        (REGION, json!("xeu-west-1"), "does not match"),
        (REGION, json!("acct"), "does not match"),
    ] {
        let mut reg = with_host(HOST);
        reg.settings.get_mut("region").unwrap().pattern = pattern.into();
        let mut identity = settings();
        identity.insert("region".into(), value.clone());
        let checked = reg.check_identity_settings(&identity).unwrap_err();
        let filled = reg.exchange_base_url(TEMPLATE, &identity).unwrap_err();
        for refused in [checked.to_string(), filled.to_string()] {
            assert!(
                refused.contains("setting `region`") && refused.contains(why),
                "{value}: {refused}"
            );
            let shown = value
                .as_str()
                .is_some_and(|v| !v.is_empty() && refused.contains(v));
            assert!(!shown, "the value is in the message: {refused}");
        }
    }

    let reg = with_host(HOST);
    let mut absent = settings();
    absent.remove("region");
    assert!(reg.check_identity_settings(&absent).is_err());
    assert!(reg.exchange_base_url(TEMPLATE, &absent).is_err());

    assert!(reg.check_identity_settings(&settings()).is_ok());
    assert_eq!(
        reg.exchange_base_url(TEMPLATE, &settings()).unwrap(),
        "https://sessions.eu-west-1.vendor.example"
    );
}

/// A connection keeps what an admin bound: a fixed destination as it is, and
/// a template only while it is the one the manifest declares.
///
/// Kills: an upgrade that sends the exchange to a host nobody bound.
#[test]
fn a_binding_is_a_fixed_host_or_the_template_declared_now() {
    let fixed = "https://proxy.example:8443";
    let other = "https://other.{region}.vendor.example";
    for (reg, bound, expected) in [
        (with_host(HOST), fixed, Ok(fixed.to_string())),
        (registration(), fixed, Ok(fixed.to_string())),
        (
            with_host(HOST),
            other,
            Err(ExchangeDestinationRefusal::TemplateChanged),
        ),
        (
            registration(),
            TEMPLATE,
            Err(ExchangeDestinationRefusal::TemplateChanged),
        ),
    ] {
        assert_eq!(
            reg.exchange.admits_base_url(bound),
            expected.is_ok(),
            "{bound}"
        );
        assert_eq!(
            reg.exchange_base_url(bound, &settings()),
            expected,
            "{bound}"
        );
    }
}

/// A pattern stands on its own inside core's anchors, for a setting and for
/// a header alike. An alternation inside it is anchored whole. A pattern an
/// older server approved is an error when the identity is checked, and the
/// part of the message that everyone who can view a Run reads does not quote
/// it.
///
/// Kills: `^(?:` + `a)|(?:b` + `)$` (5abb965b7), which admits any role that
/// ends in `b`, and any header.
#[test]
fn a_pattern_cannot_close_the_anchors() {
    let refused_at = "is not a regular expression core can use";
    for escape in ["a)|(?:b", "role/x)|(?:.*", "a\\", "(?x)a #"] {
        let mut setting = registration();
        setting.settings.get_mut("role").unwrap().pattern = escape.into();
        let mut header = registration();
        rule(&mut header)
            .headers
            .insert("x-date".into(), ValueBinding::Pattern(escape.into()));
        for (at, reg) in [("setting `role`", setting), ("header `x-date`", header)] {
            let refused = refusal(&reg);
            assert!(
                refused.contains(at) && refused.contains(refused_at),
                "{escape} in {at}: {refused}"
            );
            let stored = reg.check_identity_settings(&settings()).unwrap_err();
            assert!(
                stored.reason().contains(at) && !stored.reason().contains(escape),
                "{}",
                stored.reason()
            );
            assert!(stored.to_string().contains(escape), "{stored}");
        }
    }

    let mut reg = registration();
    reg.settings.get_mut("role").unwrap().pattern = "a|b".into();
    rule(&mut reg)
        .headers
        .insert("x-date".into(), ValueBinding::Pattern("a|b".into()));
    reg.validate(&[passthrough("sessions")]).unwrap();
    for (value, admitted) in [("a", true), ("b", true), ("ab", false), ("xb", false)] {
        let mut identity = settings();
        identity.insert("role".into(), json!(value));
        assert_eq!(
            reg.check_identity_settings(&identity).is_ok(),
            admitted,
            "{value}"
        );

        let bindings = ExchangeBindings {
            settings: &identity,
            issued_certificate: Some("CERT"),
        };
        let mut sent = headers("CERT");
        sent.retain(|(name, _)| name != "x-date");
        sent.push(("x-date".into(), value.into()));
        let body = json!({"roleArn": value, "durationSeconds": 900}).to_string();
        let matched = match_exchange_request(
            &reg,
            &bindings,
            "POST",
            "/sessions",
            None,
            &sent,
            body.as_bytes(),
        );
        assert_eq!(matched.is_ok(), admitted, "{value}: {matched:?}");
    }
}

/// Which response headers a manifest may ask for. Each row adds what it
/// says to an accepted rule, and the message names the header and the rule.
///
/// Kills: a credential, a cookie or a challenge handed to the plugin outside
/// the JSON body, whose strings core records; a declared `x-scarab-connection`,
/// with which a cloud could mark its own answer.
#[test]
fn a_response_header_names_an_error_and_never_carries_a_credential() {
    let with = |names: &[&str]| {
        let mut reg = registration();
        rule(&mut reg).response_headers = names.iter().map(|n| n.to_string()).collect();
        reg
    };
    let sixty_five = "x".repeat(65);
    let authenticates = "sets a cookie, redirects or authenticates";
    for (name, why) in [
        ("X-Vendor-Error", "must be 1-64 of"),
        ("x_vendor", "must be 1-64 of"),
        ("", "must be 1-64 of"),
        (&sixty_five, "must be 1-64 of"),
        ("content-length", "describes one HTTP hop"),
        ("connection", "describes one HTTP hop"),
        ("x-scarab-connection", "is the broker's to set"),
        ("set-cookie", authenticates),
        ("www-authenticate", authenticates),
        ("location", authenticates),
        ("alt-svc", authenticates),
        ("content-encoding", authenticates),
        ("x-vendor-security-token", "holds the word `token`"),
        ("x-vendor-secret", "holds the word `secret`"),
        ("x-vendor-credentials", "holds the word `credential`"),
        ("x-vendor-cookie", "holds the word `cookie`"),
        ("x-vendor-password", "holds the word `password`"),
        ("x-vendor-session-id", "holds the word `session`"),
        ("x-auth", "holds the word `auth`"),
        ("x-amzn-remapped-authorization", "holds the word `auth`"),
        ("x-api-key", "holds the word `key`"),
        ("x-jwt-assertion", "holds the word `jwt`"),
        ("x-vendor-bearer", "holds the word `bearer`"),
        ("x-vendor-signature", "holds the word `signature`"),
    ] {
        let refused = refusal(&with(&["x-vendor-errortype", name]));
        assert!(
            refused.contains(&format!("response header `{name}` ")) && refused.contains(why),
            "{name}: {refused}"
        );
    }
    let twice = refusal(&with(&["x-vendor-errortype", "x-vendor-errortype"]));
    assert!(
        twice.contains("`x-vendor-errortype` is declared twice"),
        "{twice}"
    );
    let names: Vec<String> = (0..9).map(|n| format!("x-vendor-{n}")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    assert!(refusal(&with(&names)).contains("at most 8 response headers"));

    with(&names[..8])
        .validate(&[passthrough("sessions")])
        .unwrap();
    with(&["x".repeat(64).as_str()])
        .validate(&[passthrough("sessions")])
        .unwrap();
    // The headers clouds name an error in pass.
    with(&[
        "x-amzn-errortype",
        "x-ms-error-code",
        "x-vendor-error-message",
        "x-request-id",
    ])
    .validate(&[passthrough("sessions")])
    .unwrap();
    let mut reg = with(&["x-vendor-errortype", "x-vendor-reason"]);
    rule(&mut reg).error_type_header = Some("x-vendor-errortype".into());
    reg.validate(&[passthrough("sessions")]).unwrap();
    let line = reg.describe().join("\n");
    assert!(
        line.contains("; the Run page shows the error type in header x-vendor-errortype"),
        "{line}"
    );
    rule(&mut reg).error_type_header = Some("x-vendor-other".into());
    assert!(refusal(&reg)
        .contains("error_type_header `x-vendor-other` is not one of its response_headers"));
    let asks = with(&["x-vendor-errortype", "x-vendor-reason"]).describe();
    let line = asks
        .iter()
        .find(|l| l.starts_with("exchange create_session: "))
        .unwrap();
    assert!(
        line.ends_with("; returns header x-vendor-errortype; returns header x-vendor-reason"),
        "{line}"
    );
}

/// What each side reads of the other's refusal, whichever is older. Kills: a
/// Plugin's words lost for a reason core does not know, or for none; a
/// reason's name on the wire changed.
#[test]
fn a_refusals_reason_is_one_core_knows_or_none() {
    use StepCredentialRefusalReason::*;
    for (reason, read) in [
        (json!("role_refused"), Some(RoleRefused)),
        (json!("profile_not_found"), Some(ProfileNotFound)),
        (
            json!("ca_registration_not_found"),
            Some(CaRegistrationNotFound),
        ),
        (json!("a newer reason"), None),
        (json!({"text": "a newer shape"}), None),
        (json!(null), None),
    ] {
        let sent = json!({"error": "why", "reason": reason});
        let got: StepCredentialRefusal = serde_json::from_value(sent).unwrap();
        assert_eq!((got.error.as_str(), got.reason), ("why", read), "{reason}");
    }
    let old: StepCredentialRefusal = serde_json::from_value(json!({"error": "why"})).unwrap();
    assert_eq!(old.reason, None);
}
