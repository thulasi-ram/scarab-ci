//! The conditions decided once when a Step is reached: a `manual` gate's
//! `approve_when` (ADR-0091 §2, ADR-0095 §3) and a Step's `skip_when`
//! (ADR-0094): where each may be written, what it reads, and what it
//! decides.

use super::super::{compile, compile_with, errors, errors_with, library_errors, libs, step_by_id};
use crate::compile::{compile_with_libraries, Libraries};
use crate::ir::{
    IR_VERSION, IR_VERSION_APPROVE_WHEN_OUTPUTS, IR_VERSION_MATRIX_LISTS, IR_VERSION_SCOPED,
    IR_VERSION_SKIP_WHEN,
};
use crate::params::Interface;
use crate::render::condition::{decide_condition, ConditionDecision};
use crate::render::condition::{decide_skip_when, skip_when_scope, SkipDecision};
use crate::render::{Results, StepStatuses};
use crate::scope::OutputSource;
use crate::step::{PluginGateDef, StepSpec};
use serde_json::json;
use std::collections::BTreeMap;

// --- a `manual` gate's `approve_when` (ADR-0091 §2) ---------------------

/// Decide `gate`'s condition as the engine does when it is reached, in a
/// Run compiled at this version.
pub(super) fn decide(
    gate: &StepSpec,
    results: serde_json::Value,
    statuses: serde_json::Value,
) -> ConditionDecision {
    decide_at(gate, results, statuses, IR_VERSION_APPROVE_WHEN_OUTPUTS)
}

/// [`decide`] in a Run stored at `ir_version`.
pub(super) fn decide_at(
    gate: &StepSpec,
    results: serde_json::Value,
    statuses: serde_json::Value,
    ir_version: u32,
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
        ir_version,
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
fn a_condition_compiles_is_stored_beside_its_gate_and_decides_from_upstream_values() {
    let ir = compile(COVERAGE);
    // It reads `outputs`: a server that would approve from a Step that did
    // not succeed refuses the Run by its version.
    assert_eq!(ir.ir_version, IR_VERSION_APPROVE_WHEN_OUTPUTS);
    let statuses_only = compile(&COVERAGE.replace(
        "outputs.coverage.percent >= 80 && run.steps.trivy.status == 'succeeded'",
        "run.steps.trivy.status == 'succeeded'",
    ));
    assert!(statuses_only.ir_version < IR_VERSION_APPROVE_WHEN_OUTPUTS);
    let gate = step_by_id(&ir, "approve");
    let stored = serde_json::to_value(gate).unwrap();
    assert_eq!(stored["gate"], "manual");
    assert!(stored["approve_when"]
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

    // A need that did not run, skipped by its `when:`: waits, and says so.
    let skipped = decide(
        gate,
        json!({}),
        json!({ "coverage": "skipped", "trivy": "succeeded" }),
    );
    assert!(!skipped.approved);
    assert_eq!(
        skipped.reason.as_deref(),
        Some("`coverage` is skipped, not succeeded")
    );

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

/// A Run stored before the declared-Results check (below
/// [`IR_VERSION_APPROVE_WHEN_OUTPUTS`]) may read a Step that declares no
/// `results:` and published nothing: there a read through `outputs` with no
/// value leaves the condition with no value, as it did then, so `!has(...)`
/// waits. Its compile today would declare `x`; the stored Run did not.
#[test]
fn a_condition_on_a_need_that_published_nothing_waits_in_an_older_run() {
    let ir = compile(
        r#"
steps:
  - { id: scan, image: busybox, results: [x] }
  - { id: g, needs: [scan], gate: { kind: manual, approve_when: "!has(outputs.scan.x)" } }
"#,
    );
    let g = step_by_id(&ir, "g");
    let ok = json!({ "scan": "succeeded" });
    for older in [IR_VERSION, IR_VERSION_SCOPED, IR_VERSION_SKIP_WHEN] {
        let d = decide_at(g, json!({}), ok.clone(), older);
        assert!(!d.approved, "{older}: {d:?}");
        assert_eq!(d.reason.as_deref(), Some("`outputs.scan.x` has no value"));
        // A Result it did not publish, beside one it did.
        let d = decide_at(g, json!({ "scan": { "y": 1 } }), ok.clone(), older);
        assert!(!d.approved, "{older}: {d:?}");
    }
    // An invoke's exposed output its Step did not publish.
    let lib =
        "interface: { outputs: [url] }\nsteps:\n  - { id: url, image: busybox, results: [url] }\n";
    let ir = compile_with(
        "steps:\n  - { id: d, invoke: file:.scarab/lib/o.yaml }\n  - { id: g, needs: [d], gate: { kind: manual, approve_when: \"!has(outputs.d.url)\" } }\n",
        &libs(&[(".scarab/lib/o.yaml", lib)]),
    );
    let d = decide_at(
        step_by_id(&ir, "g"),
        json!({}),
        json!({ "d/url": "succeeded" }),
        IR_VERSION_SKIP_WHEN,
    );
    assert!(!d.approved, "{d:?}");
    assert_eq!(d.reason.as_deref(), Some("`outputs.d.url` has no value"));

    // `outputs` whole or with a computed name reaches the need that
    // published nothing.
    for whole in [
        "size(outputs) == 0",
        "!('scan' in outputs)",
        "outputs.all(k, k != 'scan')",
        "[outputs].all(o, !has(o.scan))",
    ] {
        let d = decide_condition(
            whole,
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &Results::new(),
            &serde_json::from_value(json!({ "scan": "succeeded" })).unwrap(),
            &serde_json::Map::new(),
            IR_VERSION_SKIP_WHEN,
        );
        assert!(!d.approved, "{whole}: {d:?}");
        assert_eq!(
            d.reason.as_deref(),
            Some("`scan` published no Result"),
            "{whole}"
        );
    }

    // An instance of a list that published nothing reads `results: {}`.
    let ir = compile_with(
        "steps:\n  - { id: q, invoke: file:.scarab/lib/q.yaml }\n",
        &libs(&[(
            ".scarab/lib/q.yaml",
            "steps:\n  - { id: plan, image: busybox, results: [changes], matrix: { dimensions: { p: [a, b] } } }\n  - { id: approve, needs: [plan], gate: { kind: manual, approve_when: \"outputs.plan.all(i, !has(i.results.changes) || i.results.changes == 0)\" } }\n",
        )]),
    );
    let d = decide_at(
        step_by_id(&ir, "q/approve"),
        json!({ "q/plan[p=a]": { "changes": 0 } }),
        json!({ "q/plan[p=a]": "succeeded", "q/plan[p=b]": "succeeded" }),
        IR_VERSION_SKIP_WHEN,
    );
    assert!(!d.approved, "{d:?}");
    assert_eq!(
        d.reason.as_deref(),
        Some("`q/plan[p=b]` published no Result")
    );

    // Through a caller's `with:`: an invoke's output reads `{}` there.
    let ir = compile_with(
        "steps:\n  - { id: d, invoke: file:.scarab/lib/o.yaml }\n  - { id: q, needs: [d], invoke: file:.scarab/lib/g.yaml, with: { clean: \"${{ !has(outputs.d.url) }}\" } }\n",
        &libs(&[
            (
                ".scarab/lib/g.yaml",
                "interface:\n  inputs:\n    - { name: clean, type: boolean }\nsteps:\n  - { id: approve, gate: { kind: manual, approve_when: \"inputs.clean\" } }\n",
            ),
            (".scarab/lib/o.yaml", lib),
        ]),
    );
    let d = decide_at(
        step_by_id(&ir, "q/approve"),
        json!({}),
        json!({ "d/url": "succeeded" }),
        IR_VERSION_SKIP_WHEN,
    );
    assert!(!d.approved, "{d:?}");
    assert_eq!(d.reason.as_deref(), Some("`d/url` published no Result"));

    // A Pipeline file's gate over a matrix need, stored before
    // [`IR_VERSION_MATRIX_LISTS`] with no scope: no Step has the matrix
    // Step's own id, so it waits whatever its legs did (ADR-0095 §1).
    let ir = compile(MATRIX_APPROVE);
    let mut gate = step_by_id(&ir, "approve").clone();
    gate.scope = None;
    let legs = json!({ "plan[phase=base]": "succeeded", "plan[phase=app]": "succeeded" });
    let zero = json!({ "plan[phase=base]": { "changes": 0 }, "plan[phase=app]": { "changes": 0 } });
    for older in [
        IR_VERSION_APPROVE_WHEN_OUTPUTS,
        IR_VERSION_SKIP_WHEN,
        IR_VERSION,
    ] {
        let d = decide_at(&gate, zero.clone(), legs.clone(), older);
        assert!(!d.approved, "{older}: {d:?}");
        assert_eq!(
            d.reason.as_deref(),
            Some("no Step `plan` succeeded upstream of the gate"),
            "{older}"
        );
    }
}

/// A Pipeline file's gate whose `approve_when` reads its matrix need as a
/// list.
const MATRIX_APPROVE: &str = r#"
steps:
  - { id: plan, image: busybox, results: [changes], matrix: { dimensions: { phase: [base, app] } } }
  - id: approve
    needs: [plan]
    gate: { kind: manual, approve_when: "outputs.plan.all(i, i.results.changes == 0)" }
"#;

#[test]
fn a_condition_over_an_allowed_failure_waits_however_it_is_written() {
    // A Result nobody published reads as `{}`, so each of these is true of
    // an allowed failure; the gate waits because of what it reads.
    let yaml = r#"
steps:
  - { id: scan, image: busybox, results: [x], allow_failure: { exit_codes: [1] } }
  - id: plan
    image: busybox
    matrix: { dimensions: { phase: [base, app] } }
    results: [changes]
    allow_failure: { exit_codes: [1] }
  - { id: g, needs: [scan, plan], gate: { kind: manual, approve_when: "CONDITION" } }
"#;
    let failed =
        json!({ "scan": "failed", "plan[phase=base]": "succeeded", "plan[phase=app]": "failed" });
    let results = json!({ "plan[phase=base]": { "changes": 0 } });
    for (condition, why) in [
        ("!has(outputs.scan.x)", "`scan` was an allowed failure"),
        (
            "!has(outputs.scan.x) || outputs.scan.x == 0",
            "`scan` was an allowed failure",
        ),
        (
            "!has(outputs['plan[phase=app]'].changes)",
            "`plan[phase=app]` was an allowed failure",
        ),
    ] {
        let ir = compile(&yaml.replace("CONDITION", condition));
        let d = decide(step_by_id(&ir, "g"), results.clone(), failed.clone());
        assert!(!d.approved, "{condition}: {d:?}");
        assert_eq!(d.reason.as_deref(), Some(why), "{condition}");
    }
    // A Step's status is not a Result: reading it is not covered.
    let ir = compile(&yaml.replace("CONDITION", "run.steps.scan.status == 'failed'"));
    assert!(decide(step_by_id(&ir, "g"), json!({}), failed.clone()).approved);
    // A Pipeline file's gate reads a matrix need as the list of its legs
    // (ADR-0095 §1): a leg that is an allowed failure keeps it waiting, and
    // legs that all succeeded with no change approve.
    let ir = compile(&yaml.replace("CONDITION", "outputs.plan.all(i, i.results.changes == 0)"));
    let d = decide(step_by_id(&ir, "g"), results, failed);
    assert!(!d.approved, "{d:?}");
    assert_eq!(
        d.reason.as_deref(),
        Some("`plan[phase=app]` was an allowed failure")
    );
    let ok = json!({ "scan": "succeeded", "plan[phase=base]": "succeeded", "plan[phase=app]": "succeeded" });
    let none = json!({ "plan[phase=base]": { "changes": 0 }, "plan[phase=app]": { "changes": 0 } });
    assert!(decide(step_by_id(&ir, "g"), none, ok).approved);
}

#[test]
fn a_condition_over_a_list_with_an_allowed_failure_waits_in_every_form() {
    let lib = r#"
steps:
  - id: plan
    image: busybox
    matrix: { dimensions: { phase: [base, app] } }
    results: [changes]
    allow_failure: { exit_codes: [1] }
  - { id: approve, needs: [plan], gate: { kind: manual, approve_when: "CONDITION" } }
"#;
    let results = json!({ "q/plan[phase=base]": { "changes": 0 } });
    let failed = json!({ "q/plan[phase=base]": "succeeded", "q/plan[phase=app]": "failed" });
    for condition in [
        "outputs.plan.all(i, !has(i.results.changes) || i.results.changes == 0)",
        "!outputs.plan.exists(i, has(i.results.changes) && i.results.changes != 0)",
        "size(outputs.plan.filter(i, has(i.results.changes) && i.results.changes > 0)) == 0",
        "outputs.plan.all(i, i.status == 'succeeded' && i.results.changes == 0)",
    ] {
        let ir = compile_with(
            "steps:\n  - { id: q, invoke: file:.scarab/lib/q.yaml }\n",
            &libs(&[(".scarab/lib/q.yaml", &lib.replace("CONDITION", condition))]),
        );
        let gate = step_by_id(&ir, "q/approve");
        let d = decide(gate, results.clone(), failed.clone());
        assert!(!d.approved, "{condition}: {d:?}");
        assert_eq!(
            d.reason.as_deref(),
            Some("`q/plan[phase=app]` was an allowed failure"),
            "{condition}"
        );
        // The values it read are kept.
        assert!(d.values.contains_key("outputs.plan"), "{condition}: {d:?}");
        // Every instance succeeded with no change: approved.
        let d = decide(
            gate,
            json!({
                "q/plan[phase=base]": { "changes": 0 },
                "q/plan[phase=app]": { "changes": 0 },
            }),
            json!({ "q/plan[phase=base]": "succeeded", "q/plan[phase=app]": "succeeded" }),
        );
        assert!(d.approved, "{condition}: {d:?}");
    }
}

#[test]
fn a_condition_over_a_matrix_need_with_no_instances_is_not_met() {
    // A Run compiled before the compiler refused such a need (ADR-0095 §2):
    // its scope lists no instance, and `[].all(...)` is true. The gate
    // waits for a person, and the Step runs.
    let scope = crate::scope::Scope {
        outputs: BTreeMap::from([("plan".to_string(), OutputSource::Instances(vec![]))]),
        ..crate::scope::Scope::run()
    };
    let expr = "outputs.plan.all(i, i.results.changes == 0)";
    let d = decide_condition(
        expr,
        Some(&scope),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &Results::new(),
        &StepStatuses::new(),
        &serde_json::Map::new(),
        IR_VERSION_SKIP_WHEN,
    );
    assert!(!d.approved, "{d:?}");
    let why = "`outputs.plan` lists no legs: its matrix keeps no combination";
    assert_eq!(d.reason.as_deref(), Some(why));
    let skip = decide_skip_when(
        expr,
        Some(&scope),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &Results::new(),
        &StepStatuses::new(),
        &serde_json::Map::new(),
    );
    assert_eq!(
        skip,
        SkipDecision::NoSkip {
            values: BTreeMap::from([("outputs.plan".to_string(), json!([]))]),
            reason: why.to_string(),
        }
    );

    // `run.steps.<id>` of such a matrix Step lists no legs either.
    let scope = crate::scope::Scope {
        run_lists: BTreeMap::from([("plan".to_string(), vec![])]),
        ..crate::scope::Scope::run()
    };
    let d = decide_condition(
        "run.steps.plan.all(i, i.status == 'succeeded')",
        Some(&scope),
        &BTreeMap::new(),
        &BTreeMap::new(),
        &Results::new(),
        &StepStatuses::new(),
        &serde_json::Map::new(),
        IR_VERSION_MATRIX_LISTS,
    );
    assert!(!d.approved, "{d:?}");
    assert_eq!(
        d.reason.as_deref(),
        Some("`run.steps.plan` lists no legs: its matrix keeps no combination")
    );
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
    let d = decide(
        step_by_id(&ir, "g"),
        json!({ "a": { "n": 3 } }),
        json!({ "a": "succeeded" }),
    );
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
    let files = libs(&[(".scarab/lib/q.yaml", lib)]);
    let ir = compile_with(
        r#"
steps:
  - { id: cover, image: busybox, results: [percent] }
  - { id: q, invoke: file:.scarab/lib/q.yaml, with: { min: 90 } }
"#,
        &files,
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
        &libs(&[(".scarab/lib/q.yaml", bad)]),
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

// --- a Step's `skip_when` (ADR-0094): where it may be written, what it
// reads, and what it decides when the Step is reached.

/// Decide `step`'s `skip_when` as the engine does when it is reached.
pub(super) fn decide_skip(step: &StepSpec, results: serde_json::Value) -> SkipDecision {
    let results: Results = serde_json::from_value(results).unwrap();
    let statuses: StepStatuses = results
        .keys()
        .map(|id| (id.clone(), "succeeded".to_string()))
        .collect();
    decide_skip_when(
        step.skip_when.as_deref().expect("a condition"),
        skip_when_scope(
            step.skip_scope.as_ref(),
            step.scope.as_ref(),
            step.plugin_gate.is_some(),
        ),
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

    let skip = decide_skip(gate, json!({ "plan": { "changes": 0 } }));
    assert_eq!(
        skip,
        SkipDecision::Skip {
            values: BTreeMap::from([("outputs.plan.changes".to_string(), json!(0))]),
        }
    );
    let runs = decide_skip(gate, json!({ "plan": { "changes": 3 } }));
    assert!(matches!(runs, SkipDecision::NoSkip { .. }), "{runs:?}");
    assert_eq!(runs.values()["outputs.plan.changes"], json!(3));

    // A Result the Step did not publish is no value, not false.
    let missing = decide_skip(gate, json!({ "plan": { "summary": "none" } }));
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
    let d = decide_skip(gate, json!({ "plan": { "summary": "none" } }));
    assert!(matches!(d, SkipDecision::NoSkip { .. }), "{d:?}");
    // A need that published no Result at all.
    let d = decide_skip(gate, json!({}));
    assert!(matches!(d, SkipDecision::NoSkip { .. }), "{d:?}");
    assert!(decide_skip(gate, json!({ "plan": { "changes": 0 } })).skips());
}

/// ADR-0094's example: a gate reads every instance of a matrix need.
pub(super) const MATRIX_PLAN: &str = r#"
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
    assert!(decide_skip(gate, none).skips());
    let one = json!({
        "plan[phase=app]": { "changes": 2 },
        "plan[phase=base]": { "changes": 0 },
    });
    assert!(matches!(
        decide_skip(gate, one),
        SkipDecision::NoSkip { .. }
    ));
    // An instance that published nothing: `has` makes it false.
    let quiet = json!({ "plan[phase=app]": { "changes": 0 } });
    assert!(matches!(
        decide_skip(gate, quiet),
        SkipDecision::NoSkip { .. }
    ));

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

/// A read of `i.results.<name>`, `i` bound to each instance of a matrix
/// need, names a Result the need declares, as `outputs.<id>.<name>` does
/// (ADR-0095 §4): in a Pipeline file's `skip_when`, and in any template or
/// condition of a library.
#[test]
fn a_result_read_through_a_loop_variable_is_checked() {
    let typo = "outputs.plan.all(i, has(i.results.chnges) && i.results.chnges == 0)";
    let e = errors(&MATRIX_PLAN.replace(
        "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)",
        typo,
    ));
    let want = "step `approve`: reads `i.results.chnges` of `outputs.plan`, which step `plan` \
                does not declare (it declares results: [changes])";
    assert_eq!(e, [want]);
    // Any variable, in any macro, nested; one rebound inside is its own.
    for ok in [
        "outputs.plan.exists(leg, leg.results.changes > 0)",
        "outputs.plan.all(i, [1].all(i, i == 1))",
        "outputs.plan.all(i, i.status == 'succeeded' && i.results.changes == 0)",
    ] {
        compile(&MATRIX_PLAN.replace(
            "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)",
            ok,
        ));
    }
    let e = errors(&MATRIX_PLAN.replace(
        "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)",
        "outputs.plan.all(i, [0].all(j, i.results.n == j))",
    ));
    assert!(
        e[0].contains("reads `i.results.n` of `outputs.plan`"),
        "{e:?}"
    );

    // In a library: a gate's condition and a Step's template.
    let lib = |read: &str, results: &str| {
        libs(&[(
            ".scarab/lib/q.yaml",
            &format!(
                "steps:\n  - {{ id: plan, image: busybox, matrix: {{ dimensions: {{ p: [a, b] }} }}{results} }}\n  - {{ id: approve, needs: [plan], gate: {{ kind: manual, approve_when: \"outputs.plan.all(i, i.results.{read} == 0)\" }} }}\n  - {{ id: note, needs: [plan], image: busybox, env: [[N, \"${{{{ outputs.plan.map(i, i.results.{read}).join() }}}}\"]] }}\n"
            ),
        )])
    };
    let caller = "steps:\n  - { id: q, invoke: file:.scarab/lib/q.yaml }\n";
    let e = errors_with(caller, &lib("chnges", ", results: [changes]"));
    for by in ["q/approve", "q/note"] {
        assert!(
            e.iter().any(|d| d.starts_with(&format!(
                "step `{by}`: reads `i.results.chnges` of `outputs.plan`"
            ))),
            "{by}: {e:?}"
        );
    }
    compile_with(caller, &lib("changes", ", results: [changes]"));
    // A Step that declares no `results:` publishes any name, which a
    // template reads; an `approve_when` reads only declared Results.
    let e = errors_with(caller, &lib("chnges", ""));
    assert_eq!(
        e,
        [
            "step `q/approve`: `gate.approve_when` reads the Results of `outputs.plan`, but step \
             `plan` declares no `results:`; add the Results it reads to `plan`'s `results:` (a \
             declared Result must arrive, so a Step that succeeds always has it), or read only \
             each instance's status, `outputs.plan.all(i, i.status == 'succeeded')`"
        ]
    );
}

/// An `approve_when` reads only Results its Steps declare (ADR-0095 §3):
/// a Step that declares none could succeed and publish nothing, and
/// `!has(...)` of it would approve, on a server with results egress off on
/// every Run. A Step's status stays readable; `skip_when` and templates
/// keep the open map.
#[test]
fn an_approve_when_reads_only_declared_results() {
    let yaml = |scan: &str, condition: &str| {
        format!(
            "steps:\n  - {{ id: scan, image: busybox{scan} }}\n  - {{ id: approve, needs: [scan], gate: {{ kind: manual, approve_when: \"{condition}\" }} }}\n"
        )
    };
    let hint = |read: &str, result: &str| {
        format!(
            "step `approve`: `gate.approve_when` reads `{read}`, but step `scan` declares no \
             `results:`; add `results: [{result}]` to `scan` (a declared Result must arrive, so \
             a Step that succeeds always has it), or read only its status, \
             `run.steps.scan.status`"
        )
    };
    for (condition, read, result) in [
        ("!has(outputs.scan.vulns)", "outputs.scan.vulns", "vulns"),
        ("size(outputs.scan) == 0", "outputs.scan", "<name>"),
        ("!('vulns' in outputs.scan)", "outputs.scan", "<name>"),
    ] {
        assert_eq!(
            errors(&yaml("", condition)),
            [hint(read, result)],
            "{condition}"
        );
    }
    compile(&yaml(", results: [vulns]", "!has(outputs.scan.vulns)"));
    compile(&yaml("", "run.steps.scan.status == 'succeeded'"));
    // `skip_when` and a template keep the open map.
    compile("steps:\n  - { id: scan, image: busybox }\n  - { id: g, needs: [scan], gate: manual, skip_when: \"!has(outputs.scan.vulns)\" }\n  - { id: t, needs: [scan], image: busybox, env: [[V, \"${{ outputs.scan.vulns }}\"]] }\n");
    // A matrix instance read by id, and a library Step.
    let e = errors(
        "steps:\n  - { id: scan, image: busybox, matrix: { dimensions: { p: [a, b] } } }\n  - { id: approve, needs: [scan], gate: { kind: manual, approve_when: \"!has(outputs['scan[p=a]'].vulns)\" } }\n",
    );
    assert!(
        e.iter().any(|d| d.contains(
            "reads `outputs.scan[p=a].vulns`, but step `scan[p=a]` declares no `results:`"
        )),
        "{e:?}"
    );
    let lib = |scan: &str| {
        libs(&[(
            ".scarab/lib/q.yaml",
            &yaml(scan, "!has(outputs.scan.vulns)"),
        )])
    };
    let caller = "steps:\n  - { id: q, invoke: file:.scarab/lib/q.yaml }\n";
    let e = errors_with(caller, &lib(""));
    assert!(
        e.iter().any(|d| d.starts_with("step `q/approve`: `gate.approve_when` reads `outputs.scan.vulns`, but step `scan` declares no")),
        "{e:?}"
    );
    compile_with(caller, &lib(", results: [vulns]"));
    // An invoke's exposed output `url` is the Result `url` of its Step
    // `url`, which must declare it; a whole read needs every one.
    let exposed = |url: &str, condition: &str| {
        let lib = format!(
            "interface: {{ outputs: [url, sha] }}\nsteps:\n  - {{ id: url, image: busybox{url} }}\n  - {{ id: sha, image: busybox, results: [sha] }}\n"
        );
        let pipeline = format!(
            "steps:\n  - {{ id: d, invoke: file:.scarab/lib/o.yaml }}\n  - {{ id: approve, needs: [d], gate: {{ kind: manual, approve_when: \"{condition}\" }} }}\n"
        );
        (pipeline, libs(&[(".scarab/lib/o.yaml", &lib)]))
    };
    let want = |read: &str| {
        format!(
            "step `approve`: `gate.approve_when` reads `{read}`, and invoke `d` exposes `url` \
             from its step `d/url`, which does not declare `url`; the library must list it in \
             that step's `results:` (a declared Result must arrive, so a Step that succeeds \
             always has it)"
        )
    };
    for (condition, read) in [
        ("!has(outputs.d.url)", "outputs.d.url"),
        ("size(outputs.d) == 2", "outputs.d"),
    ] {
        let (p, l) = exposed("", condition);
        assert_eq!(errors_with(&p, &l), [want(read)], "{condition}");
        let (p, l) = exposed(", results: [url]", condition);
        compile_with(&p, &l);
    }
    // Only the output read counts.
    let (p, l) = exposed("", "outputs.d.sha == 'x'");
    compile_with(&p, &l);
    // A plugin gate's declared outputs count: its release must return each.
    let plugin = Libraries {
        plugin_gates: BTreeMap::from([(
            "argocd/wait".to_string(),
            PluginGateDef {
                interface: Interface {
                    outputs: vec![crate::params::OutputSpec::named("rev")],
                    ..Interface::default()
                },
                manifest_sha256: "a".repeat(64),
                connection_slots: None,
            },
        )]),
        ..Default::default()
    };
    compile_with_libraries(
        "steps:\n  - { id: live, invoke: plugin:argocd/wait, gate: { expires_after: 60 } }\n  - { id: approve, needs: [live], gate: { kind: manual, approve_when: \"!has(outputs.live.rev)\" } }\n",
        &plugin,
    )
    .unwrap();
}

#[test]
fn a_matrix_need_is_a_list_in_the_steps_own_scope() {
    // The `skip_when` and the other templates read one scope (ADR-0095 §1):
    // the list in expansion order beside each leg by its id. The compiler
    // writes no `skip_scope`.
    let yaml = r#"
steps:
  - { id: plan, image: busybox, matrix: { dimensions: { phase: [base, app] } }, results: [changes] }
  - id: apply
    needs: [plan]
    image: busybox
    env: [[CHANGES, "${{ outputs['plan[phase=app]'].changes }}"]]
    skip_when: "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)"
"#;
    let ir = compile(yaml);
    assert_eq!(ir.ir_version, IR_VERSION_MATRIX_LISTS);
    let apply = step_by_id(&ir, "apply");
    assert!(serde_json::to_value(apply)
        .unwrap()
        .get("skip_scope")
        .is_none());
    let scope = apply.scope.as_ref().expect("a scope with the list");
    assert!(matches!(
        scope.outputs.get("plan"),
        Some(OutputSource::Instances(list))
            if list.iter().map(|i| i.step.as_str()).collect::<Vec<_>>()
                == ["plan[phase=base]", "plan[phase=app]"]
    ));
    assert!(matches!(
        scope.outputs.get("plan[phase=app]"),
        Some(OutputSource::Step(id)) if id == "plan[phase=app]"
    ));
    // Without the condition, a read of one leg by id needs no list.
    let without = compile(&yaml.replace(
        "    skip_when: \"outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)\"\n",
        "",
    ));
    assert!(step_by_id(&without, "apply").scope.is_none());
    let ir = compile(MATRIX_PLAN);
    assert!(decide_skip(
        step_by_id(&ir, "approve"),
        json!({ "plan[phase=app]": { "changes": 0 }, "plan[phase=base]": { "changes": 0 } }),
    )
    .skips());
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
    assert!(decide_skip(step_by_id(&ir, "s[os=mac]"), zero.clone()).skips());
    assert!(!decide_skip(step_by_id(&ir, "s[os=linux]"), zero).skips());
}

#[test]
fn a_plugin_gate_reads_its_invoke_steps_scope() {
    let libraries = Libraries {
        plugin_gates: BTreeMap::from([(
            "argocd/wait".to_string(),
            PluginGateDef {
                interface: Interface::default(),
                manifest_sha256: "a".repeat(64),
                connection_slots: None,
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
    assert!(decide_skip(gate, none).skips());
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
    let d = decide_skip(
        gate,
        json!({ "plan": { "changes": 0 }, "q/plan": { "changes": 4 } }),
    );
    assert!(
        !d.skips(),
        "the library's own `plan`, not the Pipeline's: {d:?}"
    );
    assert!(decide_skip(gate, json!({ "q/plan": { "changes": 0 } })).skips());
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
        // A `run` read that is not `run.steps` reads nothing a Step's end sets.
        (
            "{ id: g, needs: [a], gate: manual, skip_when: \"has(run.id)\" }".to_string(),
            "step `g`: `skip_when` reads neither `outputs` nor `run.steps`",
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
                connection_slots: None,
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

/// A library gate whose `approve_when` reads `inputs.clean`, which the
/// caller binds to a template over its own `outputs`, decides from those
/// `outputs` (ADR-0095 §3): the same rule that it approves only from Steps
/// that succeeded, the same declared-Results check, and IR version 6.
#[test]
fn an_approve_when_reads_outputs_through_a_callers_with() {
    let gate_lib = libs(&[(
        ".scarab/lib/g.yaml",
        "interface:\n  inputs:\n    - { name: clean, type: boolean }\nsteps:\n  - { id: approve, gate: { kind: manual, approve_when: \"inputs.clean\" } }\n",
    )]);
    let pipeline = |scan: &str, clean: &str| {
        format!(
            "steps:\n  - {{ id: scan, image: busybox, allow_failure: {{ exit_codes: [1] }}{scan} }}\n  - {{ id: q, needs: [scan], invoke: file:.scarab/lib/g.yaml, with: {{ clean: \"${{{{ {clean} }}}}\" }} }}\n"
        )
    };
    let ir = compile_with(
        &pipeline(
            ", results: [vulns]",
            "has(outputs.scan) ? outputs.scan.vulns == 0 : true",
        ),
        &gate_lib,
    );
    assert_eq!(ir.ir_version, IR_VERSION_APPROVE_WHEN_OUTPUTS);
    let gate = step_by_id(&ir, "q/approve");
    let d = decide(gate, json!({}), json!({ "scan": "failed" }));
    assert!(!d.approved, "{d:?}");
    assert_eq!(d.reason.as_deref(), Some("`scan` was an allowed failure"));
    let d = decide(
        gate,
        json!({ "scan": { "vulns": 0 } }),
        json!({ "scan": "succeeded" }),
    );
    assert!(d.approved, "{d:?}");

    // A Step that declares no `results:`, read through the binding.
    let e = errors_with(&pipeline("", "!has(outputs.scan.vulns)"), &gate_lib);
    assert_eq!(
        e,
        [
            "step `q/approve`: `gate.approve_when` reads an input the caller's `with:` binds to \
          `${{ !has(outputs.scan.vulns) }}`, which reads `outputs.scan.vulns`, but step `scan` \
          declares no `results:`; add `results: [vulns]` to `scan` (a declared Result must \
          arrive, so a Step that succeeds always has it), or read only its status, \
          `run.steps.scan.status`"
        ]
    );

    // A library's list, read by the `with:` of a gate library it invokes.
    let files = libs(&[
        (
            ".scarab/lib/g.yaml",
            "interface:\n  inputs:\n    - { name: changed, type: number }\nsteps:\n  - { id: approve, gate: { kind: manual, approve_when: \"inputs.changed == 0\" } }\n",
        ),
        (
            ".scarab/lib/plan.yaml",
            "steps:\n  - id: plan\n    image: busybox\n    results: [changes]\n    allow_failure: { exit_codes: [1] }\n    matrix: { dimensions: { phase: [base, app] } }\n  - id: call\n    needs: [plan]\n    invoke: file:.scarab/lib/g.yaml\n    with: { changed: \"${{ size(outputs.plan.filter(i, has(i.results.changes) && i.results.changes > 0)) }}\" }\n",
        ),
    ]);
    let ir = compile_with(
        "steps:\n  - { id: infra, invoke: file:.scarab/lib/plan.yaml }\n",
        &files,
    );
    assert_eq!(ir.ir_version, IR_VERSION_APPROVE_WHEN_OUTPUTS);
    let d = decide(
        step_by_id(&ir, "infra/call/approve"),
        json!({ "infra/plan[phase=base]": { "changes": 0 } }),
        json!({ "infra/plan[phase=base]": "succeeded", "infra/plan[phase=app]": "failed" }),
    );
    assert!(!d.approved, "{d:?}");
    assert_eq!(
        d.reason.as_deref(),
        Some("`infra/plan[phase=app]` was an allowed failure")
    );

    // The Pipeline file's own matrix need, read as a list by the `with:`
    // (ADR-0095 §1).
    let ir = compile_with(
        "steps:\n  - { id: plan, image: busybox, results: [changes], allow_failure: { exit_codes: [1] }, matrix: { dimensions: { phase: [base, app] } } }\n  - { id: q, needs: [plan], invoke: file:.scarab/lib/g.yaml, with: { clean: \"${{ outputs.plan.all(i, i.results.changes == 0) }}\" } }\n",
        &gate_lib,
    );
    assert_eq!(ir.ir_version, IR_VERSION_MATRIX_LISTS);
    let gate = step_by_id(&ir, "q/approve");
    let d = decide(
        gate,
        json!({ "plan[phase=base]": { "changes": 0 } }),
        json!({ "plan[phase=base]": "succeeded", "plan[phase=app]": "failed" }),
    );
    assert!(!d.approved, "{d:?}");
    assert_eq!(
        d.reason.as_deref(),
        Some("`plan[phase=app]` was an allowed failure")
    );
    let d = decide(
        gate,
        json!({ "plan[phase=base]": { "changes": 0 }, "plan[phase=app]": { "changes": 0 } }),
        json!({ "plan[phase=base]": "succeeded", "plan[phase=app]": "succeeded" }),
    );
    assert!(d.approved, "{d:?}");
}

/// In an `approve_when`, a matrix Step's list is read only as its size or
/// the range of a macro, each entry only as `<e>.status`,
/// `<e>.matrix.<dimension>` or `<e>.results.<result>`, so no form asks
/// whether a Result is missing. Reading statuses or coordinates needs no
/// `results:`; reading an entry's Result needs it declared. The same in a
/// library and in the Pipeline file (ADR-0095 §1). `skip_when` keeps every
/// form.
#[test]
fn an_approve_when_reads_a_list_only_in_the_allowed_forms() {
    let steps = |results: &str, condition: &str| {
        format!(
            "steps:\n  - {{ id: plan, image: busybox, matrix: {{ dimensions: {{ phase: [base, app] }} }}{results} }}\n  - {{ id: approve, needs: [plan], gate: {{ kind: manual, approve_when: \"{condition}\" }} }}\n"
        )
    };
    let caller = "steps:\n  - { id: q, invoke: file:.scarab/lib/q.yaml }\n";
    let declared = ", results: [changes]";
    for in_library in [true, false] {
        let gate = if in_library { "q/approve" } else { "approve" };
        let compiles = |results: &str, condition: &str| {
            if in_library {
                compile_with(
                    caller,
                    &libs(&[(".scarab/lib/q.yaml", &steps(results, condition))]),
                );
            } else {
                compile(&steps(results, condition));
            }
        };
        let refused = |results: &str, condition: &str| {
            if in_library {
                errors_with(
                    caller,
                    &libs(&[(".scarab/lib/q.yaml", &steps(results, condition))]),
                )
            } else {
                errors(&steps(results, condition))
            }
        };
        for ok in [
            "size(outputs.plan.filter(i, has(i.results.changes) && i.results.changes > 0)) == 0",
            // A map literal holding a condition over the list.
            "{'ok': outputs.plan.all(i, i.status == 'succeeded')}['ok']",
            "outputs.plan.filter(i, i.matrix.phase == 'app').all(j, j.results.changes == 0)",
            "size(outputs.plan) == 2 && outputs.plan.exists(i, i.matrix.phase == 'app')",
        ] {
            compiles(declared, ok);
        }
        // Statuses and coordinates only: no `results:` needed.
        compiles("", "outputs.plan.all(i, i.status == 'succeeded')");
        for (results, condition, why) in [
            (
                declared,
                "outputs.plan.map(i, i.results).all(r, !has(r.changes))",
                "reads the entry `i` of `outputs.plan` in another form",
            ),
            (
                declared,
                "outputs.plan.all(i, !('changes' in i.results))",
                "reads the entry `i` of `outputs.plan` in another form",
            ),
            (
                declared,
                "!has(outputs.plan[0].results.changes)",
                "indexes or reads a field of the list `outputs.plan`",
            ),
            (
                declared,
                "outputs.plan.all(i, [i].all(j, has(j.results.changes)))",
                "ranges a macro over something other than a matrix list",
            ),
            (
                declared,
                "[outputs.plan].all(l, size(l) > 0)",
                "uses the list `outputs.plan` whole",
            ),
            (
                declared,
                "outputs.plan.exists(i, size(i) > 2)",
                "uses the entry `i` of `outputs.plan` whole",
            ),
            // `all(n, i, ...)` is a call, not a macro: it takes the list whole.
            (
                declared,
                "outputs.plan.all(n, i, i.status == 'succeeded')",
                "uses the list `outputs.plan` whole",
            ),
            (
                "",
                "outputs.plan.all(i, i.results.changes == 0)",
                "reads the Results of `outputs.plan`, but step `plan` declares no `results:`",
            ),
        ] {
            let e = refused(results, condition);
            assert!(
                e.iter().any(
                    |d| d.starts_with(&format!("step `{gate}`: `gate.approve_when` "))
                        && d.contains(why)
                ),
                "{gate}: {condition}: {e:?}"
            );
        }
        // `outputs` read whole or with a computed name names no Step. A
        // library refuses it when it binds the library's names, before the
        // list forms are checked.
        for (condition, why) in [
            (
                "size(outputs) > 0 && outputs.plan.all(i, i.status == 'succeeded')",
                "reads `outputs` whole; name the Step you read, `outputs.<id>`",
            ),
            (
                "outputs['pl' + 'an'].all(i, i.status == 'succeeded')",
                "reads `outputs` with a computed name; name the Step you read",
            ),
        ] {
            let why = if in_library {
                "reads `outputs` in a form the compiler cannot resolve to a Step"
            } else {
                why
            };
            let e = refused(declared, condition);
            assert!(
                e.iter()
                    .any(|d| d.contains(&format!("step `approve`: `gate.approve_when` {why}"))),
                "{gate}: {condition}: {e:?}"
            );
        }
        // A Result read through a `filter` names a declared one.
        let e = refused(
            declared,
            "outputs.plan.filter(i, true).all(j, j.results.chnges == 0)",
        );
        assert!(
            e.iter()
                .any(|d| d.contains("reads `j.results.chnges` of `outputs.plan`")),
            "{gate}: {e:?}"
        );
        // A coordinate read names one of the matrix Step's dimensions, in
        // any template or condition.
        let e = refused(declared, "outputs.plan.all(i, !has(i.matrix.nodim))");
        let want = format!(
            "step `{gate}`: reads `i.matrix.nodim` of `outputs.plan`, but step `plan` has no \
             matrix dimension `nodim` (its dimensions: [phase])"
        );
        assert!(e.contains(&want), "{gate}: {e:?}");
    }
    let e = errors(&MATRIX_PLAN.replace(
        "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)",
        "outputs.plan.exists(i, i.matrix.phse == 'app')",
    ));
    assert!(
        e.iter()
            .any(|d| d.contains("has no matrix dimension `phse`")),
        "{e:?}"
    );
    // `skip_when` keeps every form.
    compile(&MATRIX_PLAN.replace(
        "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)",
        "outputs.plan.all(i, !('changes' in i.results))",
    ));
}

/// A gate among an `approve_when`'s needs publishes no Results, and an
/// invoke output from a matrix Step has no single value: each is told so.
#[test]
fn an_approve_when_is_told_why_a_gate_or_a_matrix_output_has_no_result() {
    let e = errors(
        "steps:\n  - { id: first, gate: manual }\n  - { id: approve, needs: [first], gate: { kind: manual, approve_when: \"!has(outputs.first.x)\" } }\n",
    );
    assert!(
        e.iter().any(|d| d.contains(
            "reads `outputs.first.x`, but `first` is a gate, which publishes no Results; read \
             its status, `run.steps.first.status`"
        )),
        "{e:?}"
    );
    let e = errors_with(
        "steps:\n  - { id: d, invoke: file:.scarab/lib/o.yaml }\n  - { id: approve, needs: [d], gate: { kind: manual, approve_when: \"outputs.d.url == 'x'\" } }\n",
        &libs(&[(
            ".scarab/lib/o.yaml",
            "interface: { outputs: [url] }\nsteps:\n  - { id: url, image: busybox, results: [url], matrix: { dimensions: { r: [a, b] } } }\n",
        )]),
    );
    assert!(
        e.iter()
            .any(|d| d.contains("exposes `url` from its step `d/url`, a matrix Step")),
        "{e:?}"
    );
}
