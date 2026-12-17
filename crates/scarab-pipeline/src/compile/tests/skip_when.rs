//! A Step's `skip_when` (ADR-0094): where it may be written, what it reads,
//! and what it decides when the Step is reached.

use super::{compile, compile_with, errors, errors_with, library_errors, libs, step_by_id};
use crate::compile::{compile_with_libraries, Libraries};
use crate::ir::{IR_VERSION_SCOPED, IR_VERSION_SKIP_WHEN};
use crate::params::Interface;
use crate::render::{decide_skip_when, skip_when_scope, Results, SkipDecision, StepStatuses};
use crate::step::{PluginGateDef, StepSpec};
use serde_json::json;
use std::collections::BTreeMap;

/// Decide `step`'s `skip_when` as the engine does when it is reached.
fn decide(step: &StepSpec, results: serde_json::Value) -> SkipDecision {
    let results: Results = serde_json::from_value(results).unwrap();
    let statuses: StepStatuses = results
        .keys()
        .map(|id| (id.clone(), "succeeded".to_string()))
        .collect();
    decide_skip_when(
        step.skip_when.as_deref().expect("a condition"),
        skip_when_scope(step.scope.as_ref(), step.plugin_gate.is_some()),
        &step.matrix_values,
        &BTreeMap::new(),
        &results,
        &statuses,
        &serde_json::Map::new(),
    )
}

const PLAN: &str = r#"
steps:
  - { id: plan, image: busybox, results: [changes, summary] }
  - id: approve
    needs: [plan]
    gate: { kind: manual, expires_after: 86400 }
    skip_when: "outputs.plan.changes == 0"
  - { id: apply, image: busybox, needs: [approve], deploy: true }
"#;

#[test]
fn a_skip_when_is_stored_with_its_own_ir_version_and_tells_false_from_no_value() {
    let ir = compile(PLAN);
    assert_eq!(ir.ir_version, IR_VERSION_SKIP_WHEN);
    let gate = step_by_id(&ir, "approve");
    let stored = serde_json::to_value(gate).unwrap();
    assert_eq!(stored["skip_when"], json!("outputs.plan.changes == 0"));
    // A Pipeline that does not use it keeps its version.
    let plain = compile("steps:\n  - { id: a, image: busybox }\n");
    assert!(plain.ir_version < IR_VERSION_SKIP_WHEN);

    let skip = decide(gate, json!({ "plan": { "changes": 0 } }));
    assert_eq!(
        skip,
        SkipDecision::Skip {
            values: BTreeMap::from([("outputs.plan.changes".to_string(), json!(0))]),
        }
    );
    let runs = decide(gate, json!({ "plan": { "changes": 3 } }));
    assert!(matches!(runs, SkipDecision::NoSkip { .. }), "{runs:?}");
    assert_eq!(runs.values()["outputs.plan.changes"], json!(3));

    // A Result the Step did not publish is no value, not false.
    let missing = decide(gate, json!({ "plan": { "summary": "none" } }));
    assert_eq!(
        missing,
        SkipDecision::Error {
            values: BTreeMap::new(),
            reason: "`outputs.plan.changes` has no value".to_string(),
        }
    );
}

#[test]
fn has_turns_a_missing_result_into_false() {
    let ir = compile(&PLAN.replace(
        "\"outputs.plan.changes == 0\"",
        "\"has(outputs.plan.changes) && outputs.plan.changes == 0\"",
    ));
    let gate = step_by_id(&ir, "approve");
    let d = decide(gate, json!({ "plan": { "summary": "none" } }));
    assert!(matches!(d, SkipDecision::NoSkip { .. }), "{d:?}");
    // A need that published no Result at all.
    let d = decide(gate, json!({}));
    assert!(matches!(d, SkipDecision::NoSkip { .. }), "{d:?}");
    assert!(decide(gate, json!({ "plan": { "changes": 0 } })).skips());
}

/// ADR-0094's example: a gate reads every instance of a matrix need.
const MATRIX_PLAN: &str = r#"
steps:
  - id: plan
    image: busybox
    matrix: { dimensions: { phase: [base, app] } }
    results: [changes]
  - id: approve
    needs: [plan]
    gate: { kind: manual, expires_after: 86400 }
    skip_when: "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)"
  - { id: apply, image: busybox, needs: [approve], deploy: true }
"#;

#[test]
fn a_matrix_need_is_the_list_of_its_instances() {
    let ir = compile(MATRIX_PLAN);
    let gate = step_by_id(&ir, "approve");
    let none = json!({
        "plan[phase=app]": { "changes": 0 },
        "plan[phase=base]": { "changes": 0 },
    });
    assert!(decide(gate, none).skips());
    let one = json!({
        "plan[phase=app]": { "changes": 2 },
        "plan[phase=base]": { "changes": 0 },
    });
    assert!(matches!(decide(gate, one), SkipDecision::NoSkip { .. }));
    // An instance that published nothing: `has` makes it false.
    let quiet = json!({ "plan[phase=app]": { "changes": 0 } });
    assert!(matches!(decide(gate, quiet), SkipDecision::NoSkip { .. }));

    // A field read on the list is refused, with the `map` form.
    let e = errors(&MATRIX_PLAN.replace(
        "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)",
        "outputs.plan.changes == 0",
    ));
    assert!(
        e.iter().any(|d| {
            d.contains(
            "reads `outputs.plan.changes`, but `plan` is a matrix Step, so `outputs.plan` is a list"
        )
        }),
        "{e:?}"
    );
}

#[test]
fn a_skip_when_is_allowed_on_every_gate_kind_and_a_container_step() {
    for step in [
        "{ id: s, needs: [a], image: busybox, skip_when: 'outputs.a.n == 0' }",
        "{ id: s, needs: [a], gate: { kind: timer, after: 60 }, skip_when: 'outputs.a.n == 0' }",
        "{ id: s, needs: [a], gate: external, skip_when: \"run.steps.a.status == 'failed'\" }",
        // A matrix Step that no Step needs decides per instance.
        "{ id: s, needs: [a], image: busybox, matrix: { dimensions: { os: [linux, mac] } }, skip_when: \"outputs.a.n == 0 && matrix.os == 'mac'\" }",
    ] {
        let ir = compile(&format!(
            "steps:\n  - {{ id: a, image: busybox, results: [n] }}\n  - {step}\n"
        ));
        assert_eq!(ir.ir_version, IR_VERSION_SKIP_WHEN, "{step}");
    }
    let ir = compile(
        "steps:\n  - { id: a, image: busybox, results: [n] }\n  - { id: s, needs: [a], image: busybox, matrix: { dimensions: { os: [linux, mac] } }, skip_when: \"outputs.a.n == 0 && matrix.os == 'mac'\" }\n",
    );
    let zero = json!({ "a": { "n": 0 } });
    assert!(decide(step_by_id(&ir, "s[os=mac]"), zero.clone()).skips());
    assert!(!decide(step_by_id(&ir, "s[os=linux]"), zero).skips());
}

#[test]
fn a_plugin_gate_reads_its_invoke_steps_scope() {
    let libraries = Libraries {
        plugin_gates: BTreeMap::from([(
            "argocd/wait".to_string(),
            PluginGateDef {
                interface: Interface::default(),
                manifest_sha256: "a".repeat(64),
            },
        )]),
        ..Default::default()
    };
    let ir = compile_with_libraries(
        r#"
steps:
  - { id: plan, image: busybox, matrix: { dimensions: { phase: [base, app] } }, results: [changes] }
  - id: live
    needs: [plan]
    invoke: plugin:argocd/wait
    gate: { expires_after: 60 }
    skip_when: "outputs.plan.all(i, i.results.changes == 0)"
"#,
        &libraries,
    )
    .unwrap();
    let gate = step_by_id(&ir, "live");
    assert!(gate.plugin_gate.is_some());
    let none = json!({
        "plan[phase=app]": { "changes": 0 },
        "plan[phase=base]": { "changes": 0 },
    });
    assert!(decide(gate, none).skips());
}

#[test]
fn a_library_steps_skip_when_reads_its_own_library() {
    let lib = r#"
steps:
  - { id: plan, image: busybox, results: [changes] }
  - { id: approve, needs: [plan], gate: manual, skip_when: "outputs.plan.changes == 0" }
"#;
    let ir = compile_with(
        r#"
steps:
  - { id: plan, image: busybox, results: [changes] }
  - { id: q, invoke: file:.scarab/lib/q.yaml }
"#,
        &libs(&[(".scarab/lib/q.yaml", lib)]),
    );
    assert!(ir.ir_version >= IR_VERSION_SCOPED);
    let gate = step_by_id(&ir, "q/approve");
    let d = decide(
        gate,
        json!({ "plan": { "changes": 0 }, "q/plan": { "changes": 4 } }),
    );
    assert!(
        !d.skips(),
        "the library's own `plan`, not the Pipeline's: {d:?}"
    );
    assert!(decide(gate, json!({ "q/plan": { "changes": 0 } })).skips());
}

#[test]
fn each_misplaced_or_misread_skip_when_is_refused() {
    let deep = format!("{}outputs.a.n == 0{}", "(".repeat(70), ")".repeat(70));
    let cases = [
        (
            "{ id: g, needs: [a], gate: manual, skip_when: \"event.ref == 'refs/heads/main'\" }"
                .to_string(),
            "step `g`: `skip_when` reads neither `outputs` nor `run.steps`, so it has the same \
             value when the Run is created; write it as `when:`",
        ),
        (
            "{ id: g, needs: [a], gate: manual, skip_when: 'outputs.a.n == 0 && secrets.T == \"x\"' }"
                .to_string(),
            "step `g`: `skip_when` reads `secrets`",
        ),
        (
            "{ id: g, needs: [a], image: busybox, skip_when: 'outputs.a.n == 0 && env.HOME == \"/\"' }"
                .to_string(),
            "step `g`: `skip_when` reads `env`",
        ),
        (
            "{ id: g, needs: [a], gate: manual, skip_when: 'outputs.a.n >' }".to_string(),
            "step `g`: `skip_when`:",
        ),
        (
            format!("{{ id: g, needs: [a], gate: manual, skip_when: '{deep}' }}"),
            "brackets nest",
        ),
        (
            "{ id: g, needs: [a], gate: manual, skip_when: 'outputs.a.typo == 0' }".to_string(),
            "step `g`: reads `outputs.a.typo`, which step `a` does not declare",
        ),
        (
            "{ id: g, needs: [a], gate: manual, skip_when: 'outputs.b.n == 0' }".to_string(),
            "step `g`: reads `outputs.b.n` but does not `needs: [b]`",
        ),
        (
            "{ id: g, needs: [a], gate: manual, skip_when: \"run.steps.b.status == 'failed'\" }"
                .to_string(),
            "step `g`: `skip_when` reads `run.steps.b.status`, but `b` is not upstream of step `g`",
        ),
        (
            "{ id: g, needs: [a], image: busybox, matrix: { dimensions: { os: [linux, mac] } }, skip_when: 'outputs.a.n == 0' }\n  - { id: c, image: busybox, needs: [g] }"
                .to_string(),
            "step `g`: `skip_when` is not allowed on a matrix Step that another Step needs \
             (step `c` needs it)",
        ),
    ];
    for (step, want) in cases {
        let yaml = format!(
            "steps:\n  - {{ id: a, image: busybox, results: [n] }}\n  - {{ id: b, image: busybox, results: [n] }}\n  - {step}\n"
        );
        let diags = errors(&yaml);
        assert!(
            diags.iter().any(|d| d.contains(want)),
            "{step}: want `{want}` in {diags:?}"
        );
    }

    // A library `invoke:` has no Step of its own to own it.
    let e = errors_with(
        "steps:\n  - { id: a, image: busybox, results: [n] }\n  - { id: q, needs: [a], invoke: file:.scarab/lib/q.yaml, skip_when: 'outputs.a.n == 0' }\n",
        &libs(&[(".scarab/lib/q.yaml", "steps:\n  - { id: x, image: busybox }\n")]),
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `q`: an invoke step cannot set `skip_when`")),
        "{e:?}"
    );

    // A matrix plugin gate another Step needs, refused as it is inlined.
    let libraries = Libraries {
        plugin_gates: BTreeMap::from([(
            "argocd/wait".to_string(),
            PluginGateDef {
                interface: Interface::default(),
                manifest_sha256: "a".repeat(64),
            },
        )]),
        ..Default::default()
    };
    let e = library_errors(
        "steps:\n  - { id: a, image: busybox, results: [n] }\n  - { id: live, needs: [a], invoke: plugin:argocd/wait, gate: { expires_after: 60 }, matrix: { dimensions: { env: [x, y] } }, skip_when: 'outputs.a.n == 0' }\n  - { id: c, image: busybox, needs: [live] }\n",
        &libraries,
    );
    assert!(
        e.iter().any(|d| d.contains(
            "step `live`: `skip_when` is not allowed on a matrix Step that another Step needs"
        )),
        "{e:?}"
    );
}
