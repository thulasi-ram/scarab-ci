//! A `manual` gate's `approve_when` (ADR-0091 §2): what the compiler
//! refuses, and what the condition decides from the values a reached gate
//! has.

use super::{compile, compile_with, errors, errors_with, libs, step_by_id};
use crate::render::{decide_condition, ConditionDecision, Results, StepStatuses};
use crate::step::StepSpec;
use serde_json::json;
use std::collections::BTreeMap;

/// Decide `gate`'s condition as the engine does when it is reached.
fn decide(
    gate: &StepSpec,
    results: serde_json::Value,
    statuses: serde_json::Value,
) -> ConditionDecision {
    let results: Results = serde_json::from_value(results).unwrap();
    let statuses: StepStatuses = serde_json::from_value(statuses).unwrap();
    let expr = gate
        .gate
        .as_ref()
        .and_then(|g| g.approve_when.as_deref())
        .expect("a condition");
    decide_condition(
        expr,
        gate.scope.as_ref(),
        &gate.matrix_values,
        &BTreeMap::new(),
        &results,
        &statuses,
        &serde_json::Map::new(),
    )
}

const COVERAGE: &str = r#"
steps:
  - { id: coverage, image: busybox, results: [percent] }
  - { id: trivy, image: busybox, allow_failure: { exit_codes: [1] } }
  - id: approve
    needs: [coverage, trivy]
    gate:
      kind: manual
      approve_when: "outputs.coverage.percent >= 80 && run.steps.trivy.status == 'succeeded'"
  - { id: deploy, image: busybox, needs: [approve] }
"#;

#[test]
fn a_condition_compiles_is_stored_under_gate_and_decides_from_upstream_values() {
    let ir = compile(COVERAGE);
    let gate = step_by_id(&ir, "approve");
    let stored = serde_json::to_value(gate).unwrap();
    assert_eq!(stored["gate"]["kind"], "manual");
    assert!(stored["gate"]["approve_when"]
        .as_str()
        .is_some_and(|c| c.starts_with("outputs.coverage.percent")));
    // A stored IR decodes it again, and `stored_gate` reads it.
    assert_eq!(
        crate::stored_gate(&stored).and_then(|g| g.approve_when),
        gate.gate.as_ref().and_then(|g| g.approve_when.clone())
    );

    let ok = decide(
        gate,
        json!({ "coverage": { "percent": 91.2 } }),
        json!({ "coverage": "succeeded", "trivy": "succeeded" }),
    );
    assert!(ok.approved, "{ok:?}");
    assert_eq!(ok.reason, None);
    assert_eq!(ok.values["outputs.coverage.percent"], json!(91.2));
    assert_eq!(ok.values["run.steps.trivy.status"], json!("succeeded"));

    // Plain false: no reason.
    let low = decide(
        gate,
        json!({ "coverage": { "percent": 61 } }),
        json!({ "coverage": "succeeded", "trivy": "succeeded" }),
    );
    assert!(!low.approved);
    assert_eq!(low.reason, None);

    // A Result the Step did not publish: waits, and says which.
    let missing = decide(
        gate,
        json!({}),
        json!({ "coverage": "succeeded", "trivy": "succeeded" }),
    );
    assert!(!missing.approved);
    assert_eq!(
        missing.reason.as_deref(),
        Some("`outputs.coverage.percent` has no value")
    );

    // A value of the wrong type: waits, with the error.
    let text = decide(
        gate,
        json!({ "coverage": { "percent": "91" } }),
        json!({ "coverage": "succeeded", "trivy": "succeeded" }),
    );
    assert!(!text.approved);
    assert!(text.reason.is_some(), "{text:?}");
    assert_eq!(text.values["outputs.coverage.percent"], json!("91"));
}

#[test]
fn a_condition_that_is_not_a_boolean_waits_with_a_reason() {
    let ir = compile(
        r#"
steps:
  - { id: a, image: busybox, results: [n] }
  - { id: g, needs: [a], gate: { kind: manual, approve_when: "outputs.a.n" } }
"#,
    );
    let d = decide(step_by_id(&ir, "g"), json!({ "a": { "n": 3 } }), json!({}));
    assert!(!d.approved);
    assert_eq!(
        d.reason.as_deref(),
        Some("the condition is `3`, not `true` or `false`")
    );
}

#[test]
fn a_condition_is_refused_off_a_manual_gate_and_where_it_reads_what_it_may_not() {
    let cases = [
        (
            "{ id: g, needs: [a], gate: { kind: timer, after: 60, approve_when: 'true' } }",
            "step `g`: `gate.approve_when` is allowed only on a `manual` gate, not on a `timer` gate",
        ),
        (
            "{ id: g, needs: [a], gate: { kind: external, approve_when: 'true' } }",
            "not on a `external` gate",
        ),
        (
            "{ id: g, needs: [a], gate: { kind: manual, approve_when: 'secrets.TOKEN == \"x\"' } }",
            "step `g`: `gate.approve_when` reads `secrets`",
        ),
        (
            "{ id: g, needs: [a], gate: { kind: manual, approve_when: 'env.HOME == \"/\"' } }",
            "reads `env`",
        ),
        (
            "{ id: g, needs: [a], gate: { kind: manual, approve_when: 'outputs.a.n >' } }",
            "step `g`: `gate.approve_when`:",
        ),
        // A result `a` does not declare.
        (
            "{ id: g, needs: [a], gate: { kind: manual, approve_when: 'outputs.a.typo > 1' } }",
            "step `g`: reads `outputs.a.typo`, which step `a` does not declare",
        ),
        // The outputs of a Step that is not a need.
        (
            "{ id: g, needs: [a], gate: { kind: manual, approve_when: 'outputs.b.n > 1' } }",
            "step `g`: reads `outputs.b.n` but does not `needs: [b]`",
        ),
        // The status of a Step that is not upstream.
        (
            "{ id: g, needs: [a], gate: { kind: manual, approve_when: \"run.steps.b.status == 'succeeded'\" } }",
            "step `g`: `gate.approve_when` reads `run.steps.b.status`, but `b` is not upstream of step `g`",
        ),
    ];
    for (gate, want) in cases {
        let yaml = format!(
            "steps:\n  - {{ id: a, image: busybox, results: [n] }}\n  - {{ id: b, image: busybox, results: [n] }}\n  - {gate}\n"
        );
        let diags = errors(&yaml);
        assert!(
            diags.iter().any(|d| d.contains(want)),
            "{gate}: want `{want}` in {diags:?}"
        );
    }
}

#[test]
fn a_condition_reads_the_status_of_any_step_upstream_through_needs() {
    let ir = compile(
        r#"
steps:
  - { id: scan, image: busybox, allow_failure: { exit_codes: [1] } }
  - { id: build, image: busybox, needs: [scan] }
  - id: g
    needs: [build]
    gate: { kind: manual, approve_when: "run.steps.scan.status == 'succeeded'" }
"#,
    );
    let g = step_by_id(&ir, "g");
    let failed = decide(
        g,
        json!({}),
        json!({ "build": "succeeded", "scan": "failed" }),
    );
    assert!(!failed.approved);
    assert_eq!(failed.reason, None);
    assert_eq!(failed.values["run.steps.scan.status"], json!("failed"));
    assert!(
        decide(
            g,
            json!({}),
            json!({ "build": "succeeded", "scan": "succeeded" })
        )
        .approved
    );
}

#[test]
fn a_matrix_gate_decides_each_combination_from_its_own_values() {
    let ir = compile(
        r#"
steps:
  - { id: a, image: busybox }
  - id: g
    needs: [a]
    matrix: { dimensions: { os: [linux, mac] } }
    gate: { kind: manual, approve_when: "matrix.os == 'linux'" }
"#,
    );
    assert!(decide(step_by_id(&ir, "g[os=linux]"), json!({}), json!({})).approved);
    assert!(!decide(step_by_id(&ir, "g[os=mac]"), json!({}), json!({})).approved);
}

#[test]
fn a_condition_in_a_library_reads_its_own_scope() {
    let lib = r#"
interface:
  inputs:
    - { name: min, type: number, required: false, default: 80 }
steps:
  - { id: cover, image: busybox, results: [percent] }
  - id: approve
    needs: [cover]
    gate: { kind: manual, approve_when: "outputs.cover.percent >= inputs.min && run.steps.cover.status == 'succeeded'" }
"#;
    let libs = libs(&[(".scarab/lib/q.yaml", lib)]);
    let ir = compile_with(
        r#"
steps:
  - { id: cover, image: busybox, results: [percent] }
  - { id: q, invoke: file:.scarab/lib/q.yaml, with: { min: 90 } }
"#,
        &libs,
    );
    let gate = step_by_id(&ir, "q/approve");
    // `outputs.cover` is the library's own Step, never the Pipeline's.
    let d = decide(
        gate,
        json!({ "cover": { "percent": 99 }, "q/cover": { "percent": 85 } }),
        json!({ "cover": "succeeded", "q/cover": "succeeded" }),
    );
    assert!(!d.approved, "85 is under the caller's 90: {d:?}");
    assert_eq!(d.values["outputs.cover.percent"], json!(85));
    let d = decide(
        gate,
        json!({ "q/cover": { "percent": 95 } }),
        json!({ "q/cover": "succeeded" }),
    );
    assert!(d.approved, "{d:?}");

    // A library's condition names only the library's own Steps, and inputs
    // it declares.
    let bad = r#"
steps:
  - { id: cover, image: busybox, results: [percent] }
  - id: approve
    needs: [cover]
    gate: { kind: manual, approve_when: "outputs.other.x > 1 || inputs.nope == 1" }
"#;
    let diags = errors_with(
        "steps:\n  - { id: q, invoke: file:.scarab/lib/q.yaml }\n",
        &super::libs(&[(".scarab/lib/q.yaml", bad)]),
    );
    assert!(
        diags.iter().any(|d| d.contains("reads `outputs.other`")),
        "{diags:?}"
    );
    assert!(
        diags.iter().any(|d| d.contains("reads `inputs.nope`")),
        "{diags:?}"
    );
}
