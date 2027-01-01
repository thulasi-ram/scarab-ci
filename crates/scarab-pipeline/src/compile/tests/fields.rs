//! Step fields: secrets, security, placement and retention profiles.

use super::{compile, errors, parse_error};
use crate::ir::{PipelineIr, IR_VERSION_IDENTITY_TARGETS};
use crate::step::{
    default_profile, profile_named, validate_profile_registry, PlacementProfile, RetentionProfile,
    SecretRef, MAX_STEP_TIMEOUT_SECS,
};
use crate::validate::checks::{mentions_shell_var, secret_env_warnings};
use crate::validate::lint::lint;
use serde_json::json;

/// Flow audit S2: `secrets:` in a Pipeline that names no `environment:` is
/// refused, naming the Step (a matrix Step once, a library's Step by its
/// compiled id), since only a Run an Environment governs is given secrets.
#[test]
fn secrets_without_an_environment_are_refused() {
    let e = errors(
        "steps:\n  - id: s\n    image: busybox\n    secrets: [TOKEN]\n    matrix: { dimensions: { os: [a, b] } }\n  - { id: plain, image: busybox }\n",
    );
    let hits: Vec<_> = e
        .iter()
        .filter(|d| d.contains("declares `secrets:`"))
        .collect();
    assert_eq!(hits.len(), 1, "{e:?}");
    assert!(
        hits[0].starts_with("step `s`:") && hits[0].contains("add `environment: <name>`"),
        "{e:?}"
    );
    let mut libs = std::collections::BTreeMap::new();
    libs.insert(
        ".scarab/lib/deploy.yaml".to_string(),
        "kind: library\nsteps:\n  - { id: up, image: busybox, secrets: [KUBECONFIG] }\n"
            .to_string(),
    );
    let e = super::errors_with(
        "steps:\n  - { id: deploy, invoke: file:.scarab/lib/deploy.yaml }\n",
        &libs,
    );
    assert!(
        e.iter()
            .any(|d| d.starts_with("step `deploy/up`: declares `secrets:`")),
        "{e:?}"
    );
    // With an Environment, the same Pipeline compiles.
    compile("environment: prod\nsteps:\n  - { id: s, image: busybox, secrets: [TOKEN] }\n");
}

/// git-bug bcf2c11: `secrets:` mixes bare names (a file only) with
/// `{ name, env: true }` entries (a file and an env var). A bare-name list
/// serializes as it did before the map form existed.
#[test]
fn secrets_accept_names_and_env_entries_mixed() {
    let ir = compile(
        "environment: prod\nsteps:\n  - id: s\n    image: busybox\n    secrets: [DB_PASSWORD, { name: ARGOCD_AUTH_TOKEN, env: true }, { name: plain-file }]\n",
    );
    assert_eq!(
        ir.steps[0].secrets,
        vec![
            SecretRef::file("DB_PASSWORD"),
            SecretRef::file_and_env("ARGOCD_AUTH_TOKEN"),
            SecretRef::file("plain-file"),
        ]
    );
    assert_eq!(
        serde_json::to_value(&ir.steps[0].secrets).unwrap(),
        json!(["DB_PASSWORD", { "name": "ARGOCD_AUTH_TOKEN", "env": true }, "plain-file"])
    );
    // A stored IR written with bare names reads back as file-only.
    let old: Vec<SecretRef> = serde_json::from_value(json!(["A", "b-c"])).unwrap();
    assert_eq!(old, vec![SecretRef::file("A"), SecretRef::file("b-c")]);
}

#[test]
fn bad_secret_entries_are_refused() {
    for (entry, expect) in [
        ("forge-token", "would replace /scarab/secrets/forge-token"),
        (
            "forge-username",
            "would replace /scarab/secrets/forge-username",
        ),
        ("\"../etc\"", "cannot be a file name"),
        ("\"a/b\"", "cannot be a file name"),
        ("\".hidden\"", "cannot be a file name"),
        ("\"\"", "cannot be a file name"),
        (
            "{ name: db-pass, env: true }",
            "is not an environment variable name",
        ),
        (
            "{ name: SCARAB_RUN, env: true }",
            "Scarab sets `SCARAB_RUN` itself",
        ),
        ("{ name: MODE, env: true }", "`env:` also sets `MODE`"),
    ] {
        let e = errors(&format!(
            "steps:\n  - {{ id: s, image: busybox, env: [[MODE, x]], secrets: [{entry}] }}\n"
        ));
        assert!(e.iter().any(|d| d.contains(expect)), "{entry}: {e:?}");
    }
    let e = errors("steps:\n  - { id: s, image: busybox, secrets: [A, { name: A, env: true }] }\n");
    assert!(
        e.iter().any(|d| d.contains("`A` is listed more than once")),
        "{e:?}"
    );
    for entry in [
        "{ name: A, env: yes-please }",
        "{ name: A, file: true }",
        "{ env: true }",
        "[A]",
    ] {
        parse_error(&format!(
            "steps:\n  - {{ id: s, image: busybox, secrets: [{entry}] }}\n"
        ));
    }
}

/// ADR-0090: a Step asks for cloud identities by name, with or without an
/// Environment. Each name follows the identity name rule and is listed
/// once, a Step asks for at most 8, a gate for none, and none has an `if`. A
/// library Step names an entry of its library's list (`permissions.rs`), so
/// one in a library with no list is refused; the invoke Step may name none.
#[test]
fn identities_are_names_on_a_pipeline_step() {
    let ir = compile("steps:\n  - { id: s, image: busybox, identities: [deploy-aws, sccache] }\n");
    assert_eq!(ir.steps[0].identity_names(), ["deploy-aws", "sccache"]);
    compile("environment: prod\nsteps:\n  - { id: s, image: busybox, identities: [deploy-aws] }\n");
    for (list, expect) in [
        ("[Deploy]", "must be 1-63 characters"),
        ("[\"-a\"]", "must be 1-63 characters"),
        ("[a, a]", "`a` is listed more than once"),
        ("[{ name: a, if: \"${{ inputs.p }}\" }]", "has an `if`"),
        ("[a, b, c, d, e, f, g, h, i]", "at most 8"),
    ] {
        let e = errors(&format!(
            "steps:\n  - {{ id: s, image: busybox, identities: {list} }}\n"
        ));
        assert!(e.iter().any(|d| d.contains(expect)), "{list}: {e:?}");
    }
    let e = errors("steps:\n  - { id: g, gate: manual, identities: [a] }\n");
    assert!(e.iter().any(|d| d.contains("not a gate")), "{e:?}");

    let mut libs = std::collections::BTreeMap::new();
    libs.insert(
        ".scarab/lib/deploy.yaml".to_string(),
        "kind: library\nsteps:\n  - { id: up, image: busybox, identities: [deploy-aws] }\n"
            .to_string(),
    );
    let e = super::errors_with(
        "steps:\n  - { id: deploy, invoke: file:.scarab/lib/deploy.yaml }\n",
        &libs,
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `up`: `identities` in a library")
                && d.contains("no `permissions:`")),
        "{e:?}"
    );
    let e = super::errors_with(
        "steps:\n  - { id: deploy, invoke: file:.scarab/lib/deploy.yaml, identities: [a] }\n",
        &libs,
    );
    assert!(e.iter().any(|d| d.contains("identities")), "{e:?}");
}

/// ADR 0105: a Step names a target of an identity as text, or as one matrix
/// dimension, and each instance holds the text. Anything else, and a name no
/// target can have, is refused naming the Step and the identity. An AWS
/// account id is a name, and needs no quotes.
/// Kills: a target kept as a template, which Run creation and a Policy would
/// read as text; an `inputs` target, with which whoever starts the Run
/// chooses the account; an IR version an older server would still run.
#[test]
fn a_step_names_the_target_of_an_identity_as_text_or_a_matrix_dimension() {
    let step = |target: &str, more: &str| {
        format!(
            "interface: {{ inputs: [{{ name: account, type: string, required: false, default: \
             data }}] }}\nsteps:\n  - {{ id: plan, image: busybox, results: [account] }}\n  - {{ \
             id: s, image: busybox, needs: [plan], identities: [plain, {{ name: aws, target: \
             {target} }}]{more} }}\n"
        )
    };
    let targets = |ir: &PipelineIr| -> Vec<(String, Option<String>)> {
        ir.steps
            .iter()
            .filter(|s| s.id != "plan")
            .map(|s| {
                assert_eq!(s.identity_names(), ["plain", "aws"], "{}", s.id);
                assert_eq!(s.identities[0].target, None, "{}", s.id);
                (s.id.clone(), s.identities[1].target.clone())
            })
            .collect()
    };
    let two = ", matrix: { dimensions: { account: [data, web] } }";
    for (target, more, expect) in [
        ("data", "", vec![("s", "data")]),
        ("111122223333", "", vec![("s", "111122223333")]),
        (
            "\"${{ matrix.account }}\"",
            two,
            vec![("s[account=data]", "data"), ("s[account=web]", "web")],
        ),
    ] {
        let ir = compile(&step(target, more));
        let expect: Vec<_> = expect
            .into_iter()
            .map(|(id, t)| (id.to_string(), Some(t.to_string())))
            .collect();
        assert_eq!(targets(&ir), expect, "{target}");
        assert_eq!(ir.ir_version, IR_VERSION_IDENTITY_TARGETS, "{target}");
    }
    let none = compile("steps:\n  - { id: s, image: busybox, identities: [aws] }\n");
    assert!(none.ir_version < IR_VERSION_IDENTITY_TARGETS);

    for (target, more, expect) in [
        ("\"${{ inputs.account }}\"", "", "reads an input"),
        (
            "\"${{ outputs.plan.account }}\"",
            "",
            "reads a step's output",
        ),
        (
            "\"team-${{ matrix.account }}\"",
            two,
            "write it as text, or as exactly",
        ),
        (
            "\"${{ matrix.account }}\"",
            "",
            "has no matrix dimension `account`",
        ),
        (
            "\"${{ matrix.account }}\"",
            ", matrix: { dimensions: { account: [Data] } }",
            "is `Data`; a target's name is 1-63 characters",
        ),
        ("\"\"", "", "a target's name is 1-63 characters"),
        ("-data", "", "a target's name is 1-63 characters"),
    ] {
        let e = errors(&step(target, more));
        assert!(
            e.iter().any(|d| d.starts_with("step `s")
                && d.contains("target of cloud identity `aws`")
                && d.contains(expect)),
            "{target}: {e:?}"
        );
    }
    // One identity is given once, so for one target.
    let e = errors(
        "steps:\n  - { id: s, image: busybox, identities: [{ name: aws, target: data }, { name: \
         aws, target: web }] }\n",
    );
    assert!(
        e.iter().any(|d| d.contains("listed more than once")),
        "{e:?}"
    );
    let e = errors("steps:\n  - { id: s, image: busybox, targets: { aws: data } }\n");
    assert!(
        e.iter().any(|d| d.contains("only valid on an `invoke` step")
            && d.contains("target: <target>")),
        "{e:?}"
    );
}

/// `scarab validate` / lint: a command that reads `$NAME` for a secret
/// that is a file only gets a warning; `env: true` and a name the
/// command does not read get none.
#[test]
fn a_command_reading_a_file_only_secret_as_env_warns() {
    let ir = compile(
        "environment: prod\nsteps:\n  - id: s\n    image: busybox\n    secrets: [TOKEN, { name: ARGO, env: true }, OTHER]\n    command: [sh, -c, 'curl -H \"x: ${TOKEN}\" && argocd --auth $ARGO && echo $OTHERS']\n",
    );
    let w = secret_env_warnings(&ir);
    assert_eq!(w.len(), 1, "{w:?}");
    assert!(
        w[0].contains("reads `$TOKEN`") && w[0].contains("{ name: TOKEN, env: true }"),
        "{w:?}"
    );
    assert!(lint(&ir).iter().any(|l| l.contains("reads `$TOKEN`")));
    assert!(mentions_shell_var("a $TOKEN", "TOKEN"));
    assert!(mentions_shell_var("${TOKEN:-x}", "TOKEN"));
    assert!(!mentions_shell_var("$TOKENS ${TOKEN_2}", "TOKEN"));
    assert!(!mentions_shell_var("cat /scarab/secrets/TOKEN", "TOKEN"));
}

/// Zero, misplaced, and duplicated values are refused at authoring time,
/// each with its own diagnostic.
#[test]
fn zero_misplaced_and_duplicate_fields_are_refused() {
    let cases = [
        (
            "budget: 0\nsteps: [{id: a, image: alpine}]",
            "`budget` must be greater than zero",
        ),
        (
            "concurrency: {group: ''}\nsteps: [{id: a, image: alpine}]",
            "group must not be empty",
        ),
        (
            "steps: [{id: a, image: alpine, timeout: 0}]",
            "`timeout` must be greater than zero",
        ),
        (
            "steps: [{id: g, gate: manual, timeout: 60}]",
            "must not set `timeout`",
        ),
        (
            "steps: [{id: g, gate: {kind: manual, expires_after: 0}}]",
            "`gate.expires_after` must be greater",
        ),
        (
            "steps: [{id: g, gate: manual, results: [r]}]",
            "must not declare `results`",
        ),
        (
            "steps: [{id: a, image: alpine, results: [r, r]}]",
            "declared twice",
        ),
        (
            "steps: [{id: a, image: alpine, results: ['a/b']}]",
            "non-empty file stem",
        ),
    ];
    for (yaml, want) in cases {
        let errs = errors(yaml);
        assert!(errs.iter().any(|e| e.contains(want)), "{yaml}: {errs:?}");
    }
}

/// The timeout ceiling (ticket 16a7768 item 3): a step past 23h would
/// outlive its own 24h-capped workspace drain token — refused at
/// authoring time. The ceiling itself is valid: the token still keeps its
/// full post-timeout grace there.
#[test]
fn a_timeout_past_the_drain_token_ceiling_is_refused_and_the_ceiling_is_not() {
    let ds = errors(&format!(
        "steps: [{{ id: a, image: busybox, timeout: {} }}]",
        MAX_STEP_TIMEOUT_SECS + 1
    ));
    assert!(
        ds.iter()
            .any(|d| d.contains("at most") && d.contains("drain")),
        "the refusal must say WHY (the drain credential), got: {ds:?}"
    );
    let ir = compile(&format!(
        "steps: [{{ id: a, image: busybox, timeout: {MAX_STEP_TIMEOUT_SECS} }}]"
    ));
    assert_eq!(ir.steps[0].timeout, Some(MAX_STEP_TIMEOUT_SECS));
}

#[test]
fn optional_name_parses_and_defaults_to_none() {
    let named = compile(
        r#"
            name: Continuous Integration
            steps:
              - id: build
                image: ghcr.io/acme/build@sha256:aaaa
            "#,
    );
    assert_eq!(named.name.as_deref(), Some("Continuous Integration"));

    let unnamed = compile(
        r#"
            steps:
              - id: build
                image: ghcr.io/acme/build@sha256:aaaa
            "#,
    );
    assert_eq!(
        unnamed.name, None,
        "absent name → caller falls back to the file name"
    );
}

#[test]
fn step_security_request_parses_and_round_trips() {
    let ir = compile(
        r#"
            ir_version: 1
            steps:
              - id: deploy
                image: ghcr.io/acme/deployer@sha256:aaaa
                security:
                  run_as_root: true
                  privileged: true
                  add_capabilities: [NET_ADMIN]
            "#,
    );
    let sec = ir.steps[0].security.as_ref().unwrap();
    assert!(sec.run_as_root && sec.privileged);
    assert_eq!(sec.add_capabilities, vec!["NET_ADMIN".to_string()]);
    // A baseline step omits `security` entirely (skipped on serialize).
    let ir2 = compile("steps: [{ id: a, image: busybox }]");
    assert!(ir2.steps[0].security.is_none());
    let json = serde_json::to_string(&ir2).unwrap();
    assert!(!json.contains("security"));
}

/// git-bug 1a20384: `security.run_as_user` parses and round-trips. A
/// non-zero uid is no grant; `0` is the `run-as-root` request.
#[test]
fn step_run_as_user_parses_and_zero_is_the_run_as_root_request() {
    let ir = compile("steps: [{ id: a, image: busybox, security: { run_as_user: 1000 } }]");
    let sec = ir.steps[0].security.as_ref().unwrap();
    assert_eq!(sec.run_as_user, Some(1000));
    assert!(!sec.run_as_root && !sec.runs_as_root());
    assert!(sec.is_baseline(), "a non-zero uid is not a grant");
    let json = serde_json::to_string(&ir).unwrap();
    assert!(json.contains("\"run_as_user\":1000"), "{json}");
    let back: PipelineIr = serde_json::from_str(&json).unwrap();
    assert_eq!(back.steps[0].security, ir.steps[0].security);

    let ir = compile("steps: [{ id: a, image: busybox, security: { run_as_user: 0 } }]");
    let sec = ir.steps[0].security.as_ref().unwrap();
    assert!(sec.runs_as_root(), "uid 0 is root");
    assert!(!sec.is_baseline(), "uid 0 asks for the run-as-root grant");

    let err = parse_error("steps: [{ id: a, image: x, security: { run_as_user: -1 } }]");
    assert!(!err.is_empty());
}

/// git-bug 1a20384: a non-zero `run_as_user` beside `run_as_root: true`
/// contradicts it and does not compile; `run_as_user: 0` beside it is the
/// same request and compiles as root. A uid on a gate does not compile.
#[test]
fn run_as_user_cannot_contradict_run_as_root_or_be_set_on_a_gate() {
    let ir =
        compile("steps: [{ id: a, image: x, security: { run_as_root: true, run_as_user: 0 } }]");
    let sec = ir.steps[0].security.as_ref().unwrap();
    assert!(sec.runs_as_root(), "the agreeing pair is root");
    assert_eq!(sec.non_root_uid(), None);
    let errs =
        errors("steps: [{ id: a, image: x, security: { run_as_root: true, run_as_user: 1000 } }]");
    assert!(
        errs.iter().any(|e| e.starts_with("step `a`: ")
            && e.contains("contradicts `security.run_as_root: true`")),
        "{errs:?}"
    );
    let errs = errors("steps: [{ id: g, gate: manual, security: { run_as_user: 1000 } }]");
    assert!(
        errs.iter().any(|e| e.contains("must not set `security`")),
        "{errs:?}"
    );
}

#[test]
fn placement_fields_parse_and_round_trip() {
    let ir = compile(
        r#"
            ir_version: 1
            steps:
              - id: heavy
                image: busybox
                placement_profiles: [arm64, critical]
                resources: { cpu_millis: 8000, memory_mib: 16384 }
                k8s_overlay:
                  spec:
                    schedulerName: my-scheduler
            "#,
    );
    let s = &ir.steps[0];
    assert_eq!(
        s.placement_profiles,
        vec!["arm64".to_string(), "critical".to_string()]
    );
    assert_eq!(s.resources.cpu_millis, Some(8000));
    assert_eq!(s.resources.memory_mib, Some(16384));
    assert_eq!(
        s.k8s_overlay.as_ref().unwrap()["spec"]["schedulerName"],
        json!("my-scheduler")
    );
    // A step with no placement omits the fields on serialize.
    let bare = compile("steps: [{ id: a, image: busybox }]");
    let json = serde_json::to_string(&bare).unwrap();
    assert!(!json.contains("placement_profiles"));
    assert!(!json.contains("k8s_overlay"));
}

/// GH 286: a step's limits land in the IR; a pipeline without them stores
/// no limit key, so a spec stored before limits existed is unchanged.
#[test]
fn resource_limits_parse_and_are_left_out_when_unset() {
    let ir = compile(
        r#"
            steps:
              - id: heavy
                image: busybox
                resources:
                  cpu_millis: 700
                  cpu_limit_millis: 2000
                  memory_mib: 512
                  memory_limit_mib: 512
            "#,
    );
    let r = &ir.steps[0].resources;
    assert_eq!(
        (
            r.cpu_millis,
            r.cpu_limit_millis,
            r.memory_mib,
            r.memory_limit_mib
        ),
        (Some(700), Some(2000), Some(512), Some(512))
    );

    let bare = compile("steps: [{ id: a, image: busybox, resources: { cpu_millis: 500 } }]");
    let json = serde_json::to_string(&bare).unwrap();
    assert!(!json.contains("_limit_"), "{json}");
}

/// GH 286: a limit without its request, below it, or zero is refused,
/// naming the step and the fields.
#[test]
fn a_resource_limit_must_have_its_request_and_be_at_least_it() {
    for (resources, expected) in [
        (
            "{ cpu_millis: 1000, cpu_limit_millis: 500 }",
            "step `a`: `cpu_limit_millis` (500) is below `cpu_millis` (1000)",
        ),
        (
            "{ memory_limit_mib: 512 }",
            "step `a`: `memory_limit_mib` is set without `memory_mib`; set the request too",
        ),
        (
            "{ cpu_millis: 500, cpu_limit_millis: 0 }",
            "step `a`: `cpu_limit_millis` must be greater than zero",
        ),
        (
            "{ memory_mib: 0, memory_limit_mib: 0 }",
            "step `a`: `memory_limit_mib` must be greater than zero",
        ),
    ] {
        let errs = errors(&format!(
            "steps: [{{ id: a, image: busybox, resources: {resources} }}]"
        ));
        assert!(errs.iter().any(|e| e == expected), "{resources}: {errs:?}");
    }
    compile(
        "steps: [{ id: a, image: busybox, resources: { cpu_millis: 500, cpu_limit_millis: 500 } }]",
    );
}

#[test]
fn k8s_overlay_must_be_a_mapping() {
    let errs = errors("steps: [{ id: a, image: busybox, k8s_overlay: [1, 2] }]");
    assert!(errs
        .iter()
        .any(|e| e.contains("`k8s_overlay` must be a mapping")));
}

#[test]
fn empty_placement_profile_name_is_rejected() {
    let errs = errors(r#"steps: [{ id: a, image: busybox, placement_profiles: ["", "x"] }]"#);
    assert!(errs.iter().any(|e| e.contains("empty profile name")));
}

/// ADR-0065 s2: the pipeline-level `retention_profile:` NAME rides into
/// the IR untouched (that is how it reaches `runs.ir` for sweep-time
/// resolution), is omitted from the serialized IR when absent, and an
/// empty name is rejected (it would silently resolve as "no profile").
#[test]
fn retention_profile_rides_into_the_ir_and_an_empty_name_is_rejected() {
    let ir = compile(
        r#"
            retention_profile: keep-longer
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert_eq!(ir.retention_profile.as_deref(), Some("keep-longer"));
    let json = serde_json::to_string(&ir).unwrap();
    assert!(
        json.contains(r#""retention_profile":"keep-longer""#),
        "the name must survive into the stored IR: {json}"
    );
    let bare = compile("steps: [{ id: a, image: busybox }]");
    assert!(
        !serde_json::to_string(&bare)
            .unwrap()
            .contains("retention_profile"),
        "absent means absent — no null key in every stored IR"
    );
    let errs = errors("retention_profile: \"\"\nsteps: [{ id: a, image: busybox }]");
    assert!(errs.iter().any(|e| e.contains("retention_profile")));
}

/// `display_category:` is display only. A Run's stored IR never has it, so a
/// server that predates the key still reads the Run. Kills: carrying the
/// authored value into the compiled IR, and dropping the check of the value.
#[test]
fn display_category_is_checked_and_stays_out_of_the_compiled_ir() {
    let steps = "steps: [{ id: a, image: busybox }]";
    let ir = compile(&format!("display_category: Deploys\n{steps}"));
    assert_eq!(ir, compile(steps));
    let long = "x".repeat(41);
    for (written, why) in [
        ("\"  \"", "is empty"),
        (long.as_str(), "longer than 40 characters"),
        ("\"a\\u0007b\"", "control character"),
        ("\"a\\u202Eb\"", "cannot be seen"),
    ] {
        let errs = errors(&format!("display_category: {written}\n{steps}"));
        assert!(
            errs.len() == 1 && errs[0].contains(why),
            "{written}: {errs:?}"
        );
    }
    compile(&format!("display_category: {}\n{steps}", "é".repeat(40)));
}

/// A library is no entry of the Run pipeline page, so the key would do
/// nothing there. Kills: inlining a library that sets it without a word.
#[test]
fn a_library_that_sets_display_category_is_refused() {
    let libs = super::libs(&[(
        ".scarab/lib/b.yaml",
        "display_category: Builds\nsteps: [{ id: b, image: busybox }]",
    )]);
    let errs = super::errors_with(
        "steps: [{ id: a, invoke: \"file:.scarab/lib/b.yaml\" }]",
        &libs,
    );
    assert!(
        errs.iter().any(|e| e.contains("sets `display_category`")),
        "{errs:?}"
    );
}

/// The shared named-registry machinery (ADR-0065 consequence): one
/// helper serves both operator profile kinds — lookup, the default flag,
/// and registry validation (empty/duplicate names, two defaults).
#[test]
fn the_shared_profile_registry_helper_serves_both_profile_kinds() {
    let placement = vec![
        PlacementProfile {
            name: "arm64".into(),
            default: false,
            k8s: None,
            registry_auth_only: false,
            privileged_only: false,
            allow_fork_code: None,
            only_for: None,
        },
        PlacementProfile {
            name: "big".into(),
            default: true,
            k8s: None,
            registry_auth_only: false,
            privileged_only: false,
            allow_fork_code: None,
            only_for: None,
        },
    ];
    assert_eq!(
        profile_named(&placement, "arm64").map(|p| &*p.name),
        Some("arm64")
    );
    assert!(profile_named(&placement, "nope").is_none());
    assert_eq!(default_profile(&placement).map(|p| &*p.name), Some("big"));
    assert!(validate_profile_registry(&placement, "placement").is_ok());

    let retention = vec![
        RetentionProfile {
            name: "keep".into(),
            default: true,
            ..Default::default()
        },
        RetentionProfile {
            name: "keep".into(),
            default: true,
            ..Default::default()
        },
    ];
    let err = validate_profile_registry(&retention, "retention")
        .expect_err("duplicate names must be refused");
    assert!(
        err.contains("retention"),
        "the message names the registry: {err}"
    );
}

/// `only_for` with nothing under it, as its lines commented out leave it,
/// must not read as an absent key, which opens the profile to everyone.
#[test]
fn a_placement_profiles_only_for_without_a_value_is_refused() {
    let parse = |only_for: &str| {
        scarab_yaml::from_str::<PlacementProfile>(&format!("name: gpu\n{only_for}\n"))
    };
    assert_eq!(parse("").unwrap().only_for, None);
    let listed = parse("only_for: { orgs: [acme] }").unwrap();
    assert_eq!(listed.only_for.unwrap().orgs, ["acme"]);
    for (only_for, says) in [
        ("only_for:", "`only_for` has no value"),
        ("only_for: null", "`only_for` has no value"),
        ("only_for: { orgs: }", "has no value"),
        ("only_for: { orgs: [acme], projects: ~ }", "has no value"),
        ("only_for: { orgs: acme }", ""),
        ("only_for: { org: [acme] }", "org"),
    ] {
        let refused = parse(only_for).expect_err(only_for).to_string();
        assert!(refused.contains(says), "{only_for}: {refused}");
    }
}

#[test]
fn gate_may_not_request_security() {
    let errs = errors(
        r#"
            steps:
              - id: g
                gate: manual
                security: { privileged: true }
            "#,
    );
    assert!(errs.iter().any(|e| e.contains("must not set `security`")));
}

#[test]
fn empty_capability_name_is_rejected() {
    let errs = errors(
        r#"
            steps:
              - id: s
                image: busybox
                security: { add_capabilities: [""] }
            "#,
    );
    assert!(errs.iter().any(|e| e.contains("non-empty capability")));
}
