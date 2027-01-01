//! Secret inputs (ADR 0108, ADR 0109) and `format: json`.

use std::collections::BTreeMap;

use super::{compile, compile_with, errors, errors_with, installed, launch};
use crate::ir::IR_VERSION_SECRET_MODIFIER;
use crate::step::{PluginGateDef, SecretInputRef, StepSpec};
use crate::{
    compile_with_libraries, unresolved_library_stubs, unresolved_plugin_gate_stubs, Libraries,
};

fn pipeline(inputs: &str, rest: &str) -> String {
    format!("interface: {{ inputs: [{inputs}] }}\n{rest}")
}

const PW: &str = "{ name: pw, secret: true }";
const STEP: &str = "steps:\n  - { id: s, image: busybox, secrets: [{ input: pw }] }\n";

/// Kills: a typed secret left among the stored ones, where a launch would
/// look up a stored secret of that name; one that needs an Environment; an
/// older server that launches the Step without it.
#[test]
fn a_step_names_a_secret_input_beside_stored_secrets() {
    let ir = compile(&pipeline(
        PW,
        "environment: prod\nsteps:\n  - id: s\n    image: busybox\n    secrets: [TOKEN, { input: pw }, { input: pw, name: PW, env: true }]\n",
    ));
    let step = &ir.steps[0];
    assert_eq!(step.secrets, vec!["TOKEN".into()]);
    let typed = |name: &str, env| SecretInputRef {
        input: "pw".into(),
        name: name.into(),
        env,
    };
    assert_eq!(
        step.secret_inputs,
        vec![typed("pw", false), typed("PW", true)]
    );
    assert_eq!(ir.ir_version, IR_VERSION_SECRET_MODIFIER);
    // Stored and read back, it is the same Pipeline.
    let stored = serde_json::to_string(&ir).unwrap();
    assert_eq!(
        serde_json::from_str::<crate::PipelineIr>(&stored).unwrap(),
        ir
    );
    // No Environment is needed for a typed one.
    compile(&pipeline(PW, STEP));
}

/// Kills: a secret input declared or used in a way the Run could not honour.
#[test]
fn a_secret_input_that_cannot_work_is_refused() {
    let many: Vec<String> = (0..9)
        .map(|i| format!("{{ name: s{i}, secret: true }}"))
        .collect();
    for (yaml, says) in [
        (pipeline("{ name: pw, secret: true, required: false, default: x }", STEP), "must be required"),
        (pipeline("{ name: pw, secret: true, validate: \"value != ''\" }", STEP), "cannot have `options`/`validate`"),
        (pipeline(&many.join(", "), "steps:\n  - { id: s, image: busybox }\n"), "9 secret inputs"),
        (pipeline(PW, &format!("on: {{ push: {{}} }}\n{STEP}")), "trigger `push`: a pipeline with a secret input"),
        (pipeline("pw", STEP), "which is not secret"),
        (pipeline("other", STEP), "does not declare"),
        (pipeline("{ name: pw, type: boolean, secret: true }", STEP), "a `boolean`, which cannot be secret"),
        (pipeline("{ name: pw, type: choice, options: [a], secret: true }", STEP), "a `choice`, which cannot be secret"),
        (pipeline("{ name: pw, type: file, secret: true, path: a.pem }", STEP), "cannot have `path`/`max_size`"),
        (pipeline("{ name: pw, type: file, secret: true, max_size: 9 }", STEP), "cannot have `path`/`max_size`"),
        (
            pipeline("{ name: pw, type: file, secret: true }", "steps:\n  - { id: s, image: busybox, secrets: [{ input: pw, env: true }] }\n"),
            "cannot be an environment variable",
        ),
        // Refused, and the line says what to write.
        (pipeline("{ name: pw, type: secret }", STEP), "input `pw` is `type: secret`, which is now `type: string, secret: true`"),
        (
            pipeline(PW, "environment: prod\nsteps:\n  - { id: s, image: busybox, secrets: [pw, { input: pw }] }\n"),
            "secret `pw` is listed more than once",
        ),
        (
            pipeline(PW, "steps:\n  - { id: s, image: busybox, secret_inputs: [{ input: pw, name: pw }] }\n"),
            "`secret_inputs` is written by the compiler",
        ),
        (pipeline("{ name: n, type: number, format: json }", "steps:\n  - { id: s, image: busybox }\n"), "`format:`"),
        (
            pipeline("{ name: c, format: json, required: false, default: '{' }", "steps:\n  - { id: s, image: busybox }\n"),
            "parameter `c` default is not valid JSON",
        ),
    ] {
        let e = errors(&yaml);
        assert!(e.iter().any(|d| d.contains(says)), "{says}: {e:?}");
    }
}

/// Kills: an expression that reads a secret input and compiles, wherever it
/// is written.
#[test]
fn no_expression_reads_a_secret_input() {
    for (rest, place) in [
        ("steps:\n  - { id: s, image: busybox, env: [[A, \"${{ inputs.pw }}\"]] }\n", "step `s`"),
        ("steps:\n  - { id: s, image: busybox, command: [\"${{ inputs['pw'] }}\"] }\n", "step `s`"),
        ("steps:\n  - { id: s, image: busybox, when: \"inputs.pw == 'x'\" }\n", "step `s`"),
        ("steps:\n  - { id: a, image: busybox }\n  - { id: s, needs: [a], gate: { kind: manual, approve_when: \"inputs.pw == 'x'\" } }\n", "step `s`"),
        ("concurrency: { group: \"g-${{ inputs.pw }}\" }\nsteps:\n  - { id: s, image: busybox }\n", "concurrency"),
    ] {
        let e = errors(&pipeline(PW, rest));
        assert!(
            e.iter()
                .any(|d| d.starts_with(place) && d.contains("reads `inputs.pw`, a secret input")),
            "{rest}: {e:?}"
        );
    }
}

fn library(name: &str, body: &str) -> (String, String) {
    (
        format!(".scarab/lib/{name}.yaml"),
        format!("kind: library\n{body}"),
    )
}

/// The entries the compiler wrote for `id`: the Run's input, then the file.
fn given<'a>(steps: &'a [StepSpec], id: &str) -> Vec<(&'a str, &'a str)> {
    let step = steps.iter().find(|s| s.id == id).expect(id);
    let given = step.secret_inputs.iter();
    given.map(|s| (&*s.input, &*s.name)).collect()
}

/// The Run's `pw` goes through two libraries, each with its own name for it.
/// Kills: a library Step left with its library's name for the input, which
/// the Run has no value for; the name or the value of a secret in what the
/// library's Steps render, or in the `SCARAB_PARAM_*` they get.
#[test]
fn a_secret_goes_through_libraries_by_name() {
    let libs = BTreeMap::from([
        library(
            "outer",
            "interface: { inputs: [{ name: a, type: file, secret: true }, region] }\nsteps:\n  - { id: one, image: busybox, secrets: [{ input: a, name: cert }] }\n  - { id: two, invoke: file:.scarab/lib/inner.yaml, with: { b: \"${{ inputs.a }}\" } }\n",
        ),
        library(
            "inner",
            "interface: { inputs: [{ name: b, type: file, secret: true }] }\nsteps:\n  - { id: deep, image: busybox, secrets: [{ input: b }] }\n  - { id: none, image: busybox }\n",
        ),
    ]);
    let ir = compile_with(
        &pipeline(
            "{ name: pw, type: file, secret: true }",
            "steps:\n  - { id: s, invoke: file:.scarab/lib/outer.yaml, with: { a: \"${{ inputs.pw }}\", region: eu } }\n",
        ),
        &libs,
    );
    assert_eq!(given(&ir.steps, "s/one"), vec![("pw", "cert")]);
    assert_eq!(given(&ir.steps, "s/two/deep"), vec![("pw", "b")]);
    assert!(given(&ir.steps, "s/two/none").is_empty());
    let one = ir.steps.iter().find(|s| s.id == "s/one").unwrap();
    let env = launch(one, serde_json::json!({}), serde_json::json!({}))
        .unwrap()
        .env;
    assert!(
        env.iter().any(|(k, _)| k == "SCARAB_PARAM_REGION"),
        "{env:?}"
    );
    assert!(!env.iter().any(|(k, _)| k == "SCARAB_PARAM_A"), "{env:?}");
}

/// Kills: a secret that lands in an ordinary input, where the Run shows it; a
/// secret input given something else; a promise (the type, `format: json`)
/// the library relies on and nobody checked; a refusal that quotes what may
/// be a secret written in the file.
#[test]
fn a_secret_goes_only_into_a_secret_input_like_it() {
    let inputs = "{ name: pw, secret: true }, { name: n, type: number, secret: true }, plain";
    for (declared, value, says) in [
        ("p", "${{ inputs.pw }}", "it must declare `secret: true`"),
        (
            "{ name: p, secret: true }",
            "${{ inputs.plain }}",
            "declare `plain` with `secret: true`",
        ),
        (
            "{ name: p, secret: true }",
            "hunter2",
            "bind it to one of your secret inputs",
        ),
        (
            "{ name: p, secret: true }",
            "x${{ inputs.pw }}",
            "reads `inputs.pw`, a secret input",
        ),
        (
            "{ name: p, secret: true }",
            "${{ inputs.n }}",
            "takes a secret `string`",
        ),
        (
            "{ name: p, secret: true, format: json }",
            "${{ inputs.pw }}",
            "has a `format:`",
        ),
    ] {
        let libs = BTreeMap::from([library(
            "x",
            &format!(
                "interface: {{ inputs: [{declared}] }}\nsteps:\n  - {{ id: a, image: busybox }}\n"
            ),
        )]);
        let invoke = format!(
            "steps:\n  - {{ id: s, invoke: file:.scarab/lib/x.yaml, with: {{ p: \"{value}\" }} }}\n"
        );
        let e = errors_with(&pipeline(inputs, &invoke), &libs);
        assert!(e.iter().any(|d| d.contains(says)), "{says}: {e:?}");
        assert!(!e.iter().any(|d| d.contains("hunter2")), "{e:?}");
    }
    for (body, says) in [
        (
            "interface: { inputs: [{ name: p, secret: true }] }\nsteps:\n  - { id: a, image: busybox }\n",
            "`p`",
        ),
        (
            "steps:\n  - { id: a, image: busybox, secrets: [{ input: pw }] }\n",
            "not a secret input of the library",
        ),
        (
            "interface: { inputs: [{ name: p, type: secret }] }\nsteps:\n  - { id: a, image: busybox }\n",
            "which is now `type: string, secret: true`",
        ),
    ] {
        let e = errors_with(
            &pipeline(PW, "steps:\n  - { id: s, invoke: file:.scarab/lib/x.yaml }\n"),
            &BTreeMap::from([library("x", body)]),
        );
        assert!(e.iter().any(|d| d.contains(says)), "{says}: {e:?}");
    }
    // Inside the library no expression reads one either.
    let e = errors_with(
        &pipeline(PW, "steps:\n  - { id: s, invoke: file:.scarab/lib/x.yaml, with: { p: \"${{ inputs.pw }}\" } }\n"),
        &BTreeMap::from([library(
            "x",
            "interface: { inputs: [{ name: p, secret: true }] }\nsteps:\n  - { id: a, image: busybox, command: [\"${{ inputs.p }}\"] }\n",
        )]),
    );
    assert!(
        e.iter()
            .any(|d| d.contains("reads `inputs.p`, a secret input")),
        "{e:?}"
    );
}

/// A plugin gate, called from a library, gets the Run's secret.
/// Kills: a stored gate input with anything but the name of the secret; a
/// gate that gets one and does not say so, which a Rerun by an app or after
/// the value expired would not be refused for.
#[test]
fn a_plugin_gate_gets_a_secret_by_name() {
    let gate = PluginGateDef {
        interface: serde_json::from_value(serde_json::json!({
            "inputs": ["app", { "name": "token", "secret": true }],
        }))
        .unwrap(),
        manifest_sha256: "a".repeat(64),
        connection_slots: None,
    };
    let libraries = Libraries {
        files: BTreeMap::from([library(
            "x",
            "interface: { inputs: [{ name: t, secret: true }] }\nsteps:\n  - { id: live, invoke: plugin:hook/wait, gate: { expires_after: 60 }, with: { app: web, token: \"${{ inputs.t }}\" } }\n",
        )]),
        plugin_gates: BTreeMap::from([("hook/wait".to_string(), gate)]),
        ..Default::default()
    };
    let yaml = pipeline(
        PW,
        "steps:\n  - { id: s, invoke: file:.scarab/lib/x.yaml, with: { t: \"${{ inputs.pw }}\" } }\n",
    );
    let ir = compile_with_libraries(&yaml, &libraries).unwrap();
    assert_eq!(given(&ir.steps, "s/live"), vec![("pw", "token")]);
    let scope = ir.steps[0].scope.as_ref().unwrap();
    let inputs = crate::render_inputs(
        scope,
        &BTreeMap::new(),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &serde_json::Map::new(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(inputs).unwrap(),
        serde_json::json!({ "app": "web", "token": { "secret_input": "pw" } })
    );
}

/// Kills: an offline check that refuses a right Pipeline because it does not
/// know the library; an install check that refuses a library with a secret
/// input.
#[test]
fn a_check_without_the_library_or_without_a_caller_takes_a_secret() {
    let yaml = pipeline(
        PW,
        "steps:\n  - { id: s, invoke: lib:acme/x, with: { p: \"${{ inputs.pw }}\", q: z } }\n",
    );
    let libraries = Libraries {
        installed: unresolved_library_stubs([yaml.as_str()], &BTreeMap::new()),
        ..Default::default()
    };
    compile_with_libraries(&yaml, &libraries).unwrap();

    // A plugin takes no file, which needs no manifest to know.
    let yaml = pipeline(
        "{ name: pw, type: file, secret: true }",
        "steps:\n  - { id: s, invoke: plugin:hook/wait, gate: { expires_after: 60 }, with: { p: \"${{ inputs.pw }}\" } }\n",
    );
    let libraries = Libraries {
        plugin_gates: unresolved_plugin_gate_stubs([yaml.as_str()]),
        ..Default::default()
    };
    let e = compile_with_libraries(&yaml, &libraries).unwrap_err();
    assert!(e.to_string().contains("a plugin gate takes no file"), "{e}");

    let lib = "kind: library\ninterface: { inputs: [{ name: p, secret: true, format: json }, { name: c, type: file, secret: true }] }\nsteps:\n  - { id: a, image: busybox, secrets: [{ input: p }, { input: c }] }\n";
    let source = format!("github.com/acme/libs//x.yaml@{}", "1".repeat(40));
    let installed = installed(&[("acme/x", &source, lib)]);
    crate::check_installed_library("acme/x", lib, &installed).unwrap();
}
