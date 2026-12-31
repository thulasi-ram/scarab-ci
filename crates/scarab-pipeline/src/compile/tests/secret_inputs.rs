//! Secret inputs and `format: json` (ADR 0108).

use super::{compile, errors, errors_with};
use crate::ir::IR_VERSION_SECRET_INPUTS;
use crate::step::SecretInputRef;

fn pipeline(inputs: &str, rest: &str) -> String {
    format!("interface: {{ inputs: [{inputs}] }}\n{rest}")
}

const PW: &str = "{ name: pw, type: secret }";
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
    assert_eq!(ir.ir_version, IR_VERSION_SECRET_INPUTS);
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
        .map(|i| format!("{{ name: s{i}, type: secret }}"))
        .collect();
    for (yaml, says) in [
        (pipeline("{ name: pw, type: secret, required: false, default: x }", STEP), "must be required"),
        (pipeline("{ name: pw, type: secret, validate: \"value != ''\" }", STEP), "cannot have `options`/`validate`"),
        (pipeline(&many.join(", "), "steps:\n  - { id: s, image: busybox }\n"), "9 secret inputs"),
        (pipeline(PW, &format!("on: {{ push: {{}} }}\n{STEP}")), "trigger `push`: a pipeline with a secret input"),
        (pipeline("pw", STEP), "is a `string` input, not a secret"),
        (pipeline("other", STEP), "does not declare"),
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

/// Kills: a library that gets a typed secret, by declaring one, by naming the
/// caller's, or through `with:`.
#[test]
fn a_library_gets_no_secret_input() {
    let lib = |body: &str| {
        std::collections::BTreeMap::from([(
            ".scarab/lib/x.yaml".to_string(),
            format!("kind: library\n{body}"),
        )])
    };
    let invoke = "steps:\n  - { id: s, invoke: file:.scarab/lib/x.yaml }\n";
    let e = errors_with(
        &pipeline(PW, invoke),
        &lib("interface: { inputs: [{ name: p, type: secret }] }\nsteps:\n  - { id: a, image: busybox }\n"),
    );
    assert!(
        e.iter().any(|d| d.contains("a library cannot declare")),
        "{e:?}"
    );
    let e = errors_with(
        &pipeline(PW, invoke),
        &lib("steps:\n  - { id: a, image: busybox, secrets: [{ input: pw }] }\n"),
    );
    assert!(
        e.iter()
            .any(|d| d.contains("only a step in the Pipeline file")),
        "{e:?}"
    );
    let e = errors_with(
        &pipeline(PW, "steps:\n  - { id: s, invoke: file:.scarab/lib/x.yaml, with: { p: \"${{ inputs.pw }}\" } }\n"),
        &lib("interface: { inputs: [p] }\nsteps:\n  - { id: a, image: busybox }\n"),
    );
    assert!(
        e.iter()
            .any(|d| d.contains("reads `inputs.pw`, a secret input")),
        "{e:?}"
    );
}
