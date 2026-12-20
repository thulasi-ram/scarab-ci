//! A matrix Step read as the list of its legs in the Pipeline file
//! (ADR-0095 §1): `outputs.<id>` of a matrix need and `run.steps.<id>` of a
//! matrix Step, in every template and condition, beside each leg by its id;
//! and a Run stored before then, which keeps the reading it was compiled
//! with.

use super::super::{compile, compile_with, errors, errors_with, libs, step_by_id};
use super::conditions::{decide, decide_skip};
use crate::ir::{PipelineIr, IR_VERSION_MATRIX_LISTS};
use crate::render::condition::{
    decide_condition, decide_skip_when, skip_when_scope, ConditionDecision, SkipDecision,
};
use crate::render::{Results, StepStatuses};
use serde_json::json;
use std::collections::BTreeMap;

/// `plan`, a matrix Step with legs `plan[phase=base]` and
/// `plan[phase=app]` that declares `changes` (an allowed failure on exit
/// 1), then `step`, written as a YAML flow map.
fn plan_then(step: &str) -> String {
    format!(
        "steps:\n  - {{ id: plan, image: busybox, results: [changes], allow_failure: {{ exit_codes: [1] }}, matrix: {{ dimensions: {{ phase: [base, app] }} }} }}\n  - {step}\n"
    )
}

/// The Results of the two legs of `plan`: `changes` of each.
fn changes(base: i64, app: i64) -> serde_json::Value {
    json!({
        "plan[phase=base]": { "changes": base },
        "plan[phase=app]": { "changes": app },
    })
}

/// Both legs of `plan` succeeded.
fn both_succeeded() -> serde_json::Value {
    json!({ "plan[phase=base]": "succeeded", "plan[phase=app]": "succeeded" })
}

/// A Run stored by a server before IR version 7 kept the scope its
/// `skip_when` read in `skip_scope`. It still decodes, stores the same
/// again, and its `skip_when` reads the matrix need as a list from there.
#[test]
fn a_run_stored_with_a_skip_scope_decodes_and_its_skip_when_reads_the_list() {
    let leg = |phase: &str| json!({ "step": format!("plan[phase={phase}]"), "matrix": { "phase": phase } });
    let plan = |phase: &str| {
        json!({
            "id": format!("plan[phase={phase}]"),
            "image": "busybox",
            "results": ["changes"],
            "matrix_values": { "phase": phase },
        })
    };
    let stored = json!({
        "ir_version": 6,
        "steps": [
            plan("base"),
            plan("app"),
            {
                "id": "approve",
                "needs": ["plan[phase=base]", "plan[phase=app]"],
                "gate": "manual",
                "skip_when": "outputs.plan.all(i, i.results.changes == 0)",
                "skip_scope": {
                    "inputs": "run",
                    "outputs": {
                        "plan": { "instances": [leg("base"), leg("app")] },
                        "plan[phase=app]": { "step": "plan[phase=app]" },
                        "plan[phase=base]": { "step": "plan[phase=base]" },
                    },
                },
            },
        ],
    });
    let ir: PipelineIr = serde_json::from_value(stored.clone()).expect("a 0.23 IR decodes");
    let gate = step_by_id(&ir, "approve");
    assert!(gate.scope.is_none());
    assert_eq!(
        serde_json::to_value(&ir).unwrap()["steps"][2]["skip_scope"],
        stored["steps"][2]["skip_scope"]
    );
    assert!(decide_skip(gate, changes(0, 0)).skips());
    assert!(matches!(
        decide_skip(gate, changes(0, 2)),
        SkipDecision::NoSkip { .. }
    ));
}

/// One condition reads the list and one leg by its id, as an
/// `approve_when` and as a `skip_when`.
#[test]
fn a_condition_reads_the_list_beside_a_leg_by_id() {
    const BOTH: &str = "outputs.plan.all(i, i.results.changes == 0) && \
                        outputs['plan[phase=base]'].changes == 0";
    let approve = compile(&plan_then(&format!(
        "{{ id: approve, needs: [plan], gate: {{ kind: manual, approve_when: \"{BOTH}\" }} }}"
    )));
    let gate = step_by_id(&approve, "approve");
    assert!(decide(gate, changes(0, 0), both_succeeded()).approved);
    let d = decide(gate, changes(1, 0), both_succeeded());
    assert!(!d.approved && d.reason.is_none(), "{d:?}");

    let skip = compile(&plan_then(&format!(
        "{{ id: approve, needs: [plan], gate: manual, skip_when: \"{BOTH}\" }}"
    )));
    let gate = step_by_id(&skip, "approve");
    assert!(decide_skip(gate, changes(0, 0)).skips());
    assert!(matches!(
        decide_skip(gate, changes(1, 0)),
        SkipDecision::NoSkip { .. }
    ));
}

/// A field read on a matrix need's list is refused in every template and
/// condition of the Pipeline file, with the `map` form that reads it.
#[test]
fn a_field_of_a_matrix_need_is_refused_in_every_template() {
    for reader in [
        r#"{ id: reader, needs: [plan], image: busybox, env: [[C, "${{ outputs.plan.changes }}"]] }"#,
        r#"{ id: reader, needs: [plan], image: busybox, command: [echo, "${{ outputs.plan.changes }}"] }"#,
        r#"{ id: reader, needs: [plan], gate: { kind: manual, approve_when: "outputs.plan.changes == 0" } }"#,
    ] {
        let e = errors(&plan_then(reader));
        assert!(
            e.iter().any(
                |d| d.starts_with("step `reader`: reads `outputs.plan.changes`, but")
                    && d.contains("so `outputs.plan` is a list of its legs")
                    && d.contains("read `outputs.plan.map(i, i.results.changes)`")
            ),
            "{reader}: {e:?}"
        );
    }
    // A Step given a scope for the list still reads every other Step by its
    // id, and only a Step it needs.
    let e = errors(
        r#"
steps:
  - { id: lint, image: busybox, results: [n] }
  - { id: plan, image: busybox, matrix: { dimensions: { phase: [base, app] } } }
  - id: reader
    needs: [plan]
    image: busybox
    env: [[A, "${{ size(outputs.plan) }}"], [N, "${{ outputs.lint.n }}"]]
"#,
    );
    assert!(
        e.iter()
            .any(|d| d == "step `reader`: reads `outputs.lint.n` but does not `needs: [lint]`"),
        "{e:?}"
    );
}

/// A Pipeline file's gate decides over every leg of its matrix need: all
/// succeeded with no change approves, a change leaves it to a person, and
/// an allowed failure among them waits with the leg's id. Stored at IR
/// version 7, so an older server does not decide it.
#[test]
fn an_approve_when_over_a_matrix_need_decides_in_the_pipeline_file() {
    let ir = compile(&plan_then(
        r#"{ id: approve, needs: [plan], gate: { kind: manual, approve_when: "outputs.plan.all(i, i.results.changes == 0)" } }"#,
    ));
    assert_eq!(ir.ir_version, IR_VERSION_MATRIX_LISTS);
    let gate = step_by_id(&ir, "approve");
    assert!(decide(gate, changes(0, 0), both_succeeded()).approved);
    let d = decide(gate, changes(0, 2), both_succeeded());
    assert!(!d.approved && d.reason.is_none(), "{d:?}");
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
}

/// How an `approve_when` is told it used what `map` or `filter` over
/// `run.steps.plan` returns in a form that names legs by their place.
const DERIVED_RUN_STEPS: &str =
    "uses what `map` or `filter` over the list `run.steps.plan` returns in another form";

/// `run.steps.<id>` of a matrix Step is the list of its legs, each
/// `{matrix, status}`. An `approve_when` reads it only as it reads an
/// `outputs` list, with no index; a field of the list, a Result of an
/// entry and a dimension the Step does not have are refused. A status is
/// not a Result: a failed leg makes `all` false, with no reason.
#[test]
fn run_steps_of_a_matrix_step_is_the_list_of_its_legs() {
    let gate = |condition: &str| {
        plan_then(&format!(
            "{{ id: approve, needs: [plan], gate: {{ kind: manual, approve_when: \"{condition}\" }} }}"
        ))
    };
    for ok in [
        "run.steps.plan.all(i, i.status == 'succeeded')",
        "run.steps.plan.map(i, i.status).all(s, s == 'succeeded')",
        "size(run.steps.plan.map(i, i.status).filter(s, s == 'failed')) == 0",
        // Membership does not depend on the order of the legs.
        "!('failed' in run.steps.plan.map(i, i.status))",
        "run.steps.plan.exists(i, i.matrix.phase == 'app' && i.status == 'failed')",
        "size(run.steps.plan) == 2",
        "run.steps.plan.filter(i, i.matrix.phase == 'base').all(j, j.status == 'succeeded')",
        "run.steps['plan[phase=base]'].status == 'succeeded'",
    ] {
        compile(&gate(ok));
    }
    for (refused, why) in [
        (
            "run.steps.plan[0].status == 'succeeded'",
            "indexes or reads a field of the list `run.steps.plan`, one entry per leg in \
             expansion order; read it as `run.steps.plan.all(i, i.status == 'succeeded')`, or \
             pick legs by their coordinate, \
             `run.steps.plan.filter(i, i.matrix.<dimension> == '<value>')`",
        ),
        (
            "run.steps.plan.status == 'succeeded'",
            "reads `run.steps.plan.status`, but `plan` is a matrix Step, so `run.steps.plan` \
             is a list of its legs, each `{matrix, status}`; read \
             `run.steps.plan.map(i, i.status)`",
        ),
        // What `map` or `filter` returns is read only as the list is.
        (
            "run.steps.plan.map(i, i.status)[0] == 'succeeded'",
            DERIVED_RUN_STEPS,
        ),
        (
            "outputs.plan.map(i, i.status)[0] == 'succeeded'",
            "uses what `map` or `filter` over the list `outputs.plan` returns in another form",
        ),
        (
            "run.steps.plan.map(i, i.status).filter(s, true)[0] == 'succeeded'",
            DERIVED_RUN_STEPS,
        ),
        (
            "(run.steps.plan.map(i, i.status) + [])[0] == 'succeeded'",
            DERIVED_RUN_STEPS,
        ),
        (
            "[run.steps.plan.map(i, i.status)][0][0] == 'succeeded'",
            DERIVED_RUN_STEPS,
        ),
        (
            "(true ? run.steps.plan.map(i, i.status) : [])[0] == 'succeeded'",
            DERIVED_RUN_STEPS,
        ),
        (
            "run.steps.plan.map(i, i.status).join(',') == 'succeeded,succeeded'",
            DERIVED_RUN_STEPS,
        ),
        (
            "run.steps.plan.map(i, i.status) == ['succeeded', 'succeeded']",
            DERIVED_RUN_STEPS,
        ),
        // Nothing carries an entry's values past these forms.
        (
            "run.steps.plan.filter(i, [1].exists(x, i.matrix.phase == 'base')).all(j, j.status == 'succeeded')",
            "ranges a macro over something other than a matrix list inside a condition over \
             `run.steps.plan`",
        ),
        (
            "size(run.steps.plan.map(i, {'p': i.matrix.phase, 's': i.status}).filter(m, m.s == 'failed')) == 0",
            "builds a list or map from an entry of `run.steps.plan`",
        ),
        (
            "run.steps.plan.all(i, i.status == 'succeeded') && \
             run.steps['pl' + 'an'][0].status == 'succeeded'",
            "reads `run.steps` with a computed name",
        ),
        (
            "run.steps.plan.all(i, i.results.changes == 0)",
            "reads `i.results.changes` of `run.steps.plan`, whose entries hold each leg's \
             `matrix` and `status` only",
        ),
        (
            "run.steps.plan.all(i, i.matrix.nodim == 'x')",
            "reads `i.matrix.nodim` of `run.steps.plan`, but step `plan` has no matrix \
             dimension `nodim`",
        ),
    ] {
        let e = errors(&gate(refused));
        assert!(e.iter().any(|d| d.contains(why)), "{refused}: {e:?}");
    }

    // Every leg must be upstream: needing one leg does not read the list.
    let e = errors(&plan_then(
        r#"{ id: approve, needs: ["plan[phase=base]"], gate: { kind: manual, approve_when: "run.steps.plan.exists(i, i.status == 'succeeded')" } }"#,
    ));
    assert!(
        e.iter().any(|d| d.contains(
            "reads `run.steps.plan`, but not every leg of `plan` is upstream of step `approve`"
        )),
        "{e:?}"
    );

    let ir = compile(&gate("run.steps.plan.all(i, i.status == 'succeeded')"));
    assert_eq!(ir.ir_version, IR_VERSION_MATRIX_LISTS);
    let approve = step_by_id(&ir, "approve");
    assert!(decide(approve, json!({}), both_succeeded()).approved);
    let d = decide(
        approve,
        json!({}),
        json!({ "plan[phase=base]": "succeeded", "plan[phase=app]": "failed" }),
    );
    assert!(!d.approved && d.reason.is_none(), "{d:?}");
    assert_eq!(
        d.values["run.steps.plan"],
        json!([
            { "matrix": { "phase": "base" }, "status": "succeeded" },
            { "matrix": { "phase": "app" }, "status": "failed" },
        ])
    );
}

/// `outputs.<id>` read whole, or with no field, is checked as a read with a
/// field is: it names a Step of this Pipeline among the reader's `needs`,
/// and a matrix Step's own id only when the reader needs it whole, since
/// only then is it the list of its legs. Otherwise a condition would read
/// `{}`, and `all` over it skip the Step.
#[test]
fn a_matrix_step_read_whole_must_be_needed_whole() {
    let skip = |needs: &str, condition: &str| {
        format!(
            "steps:\n  - {{ id: build, image: busybox }}\n  - {{ id: plan, image: busybox, results: [changes], matrix: {{ dimensions: {{ phase: [base, app] }} }} }}\n  - {{ id: apply, image: busybox, needs: {needs}, skip_when: \"{condition}\" }}\n"
        )
    };
    let all_zero = "outputs.plan.all(i, i.results.changes == 0)";
    for (needs, why) in [
        (
            "[build]",
            "step `apply`: reads `outputs.plan` but does not `needs: [plan]`",
        ),
        (
            "[\"plan[phase=base]\"]",
            "step `apply`: reads `outputs.plan`, but `plan` is a matrix Step this step does not \
             need whole; `needs: [plan]` reads the list of its legs, or read one leg by its id, \
             `outputs[\"plan[<dimension>=<value>]\"]`",
        ),
    ] {
        let e = errors(&skip(needs, all_zero));
        assert!(e.iter().any(|d| d == why), "{needs}: {e:?}");
    }
    let e = errors(&skip("[build]", "size(outputs.typo) == 0"));
    assert!(
        e.iter().any(
            |d| d == "step `apply`: reads `outputs.typo`, which is not a Step of this Pipeline"
        ),
        "{e:?}"
    );
    compile(&skip("[plan]", all_zero));
}

/// A `filter` over a matrix Step's legs whose condition reads only their
/// coordinates is decided when the Pipeline compiles: one that keeps no leg
/// is refused, since `all` over no leg is true. However the condition is
/// written, in `approve_when`, `skip_when` and templates. A coordinate is
/// text, so a comparison with a number is refused too. A filter that reads
/// a Result or a status is left to the Run.
#[test]
fn a_filter_on_coordinates_must_keep_a_leg() {
    let gate = |condition: &str| {
        plan_then(&format!(
            "{{ id: s, needs: [plan], gate: {{ kind: manual, approve_when: \"{condition}\" }} }}"
        ))
    };
    let over = |filter: &str| {
        format!("run.steps.plan.filter(i, {filter}).all(i, i.status == 'succeeded')")
    };
    let keeps_none = "a `filter` over `run.steps.plan` keeps no leg of `plan` (legs: \
                      phase=base, phase=app)";
    for filter in [
        "i.matrix.phase == 'hed'",
        "string(i.matrix.phase) == 'hed'",
        "i.matrix.phase.startsWith('hed')",
        "i.matrix.phase.matches('^hed$')",
        "i.matrix.phase == 'base' && i.matrix.phase == 'app'",
        "i.matrix.phase in ['hed', 'head']",
        // A coordinate part of `&&` keeps no leg: the rest cannot add one.
        "i.matrix.phase == 'hed' && i.status == 'succeeded'",
    ] {
        let e = errors(&gate(&over(filter)));
        assert!(e.iter().any(|d| d.contains(keeps_none)), "{filter}: {e:?}");
    }
    // A coordinate compared with a value no leg has, anywhere in the
    // condition, not only in a filter it decides alone.
    let no_such_value = "compares `i.matrix.phase` of `run.steps.plan` with `hed`, which no leg \
                         of step `plan` has (its values of `phase`: [base, app])";
    for condition in [
        "size(run.steps.plan.filter(i, i.matrix.phase == 'hed' && i.status == 'failed')) == 0",
        "run.steps.plan.all(i, i.matrix.phase != 'hed' || i.status == 'succeeded')",
        "!run.steps.plan.exists(i, i.matrix.phase == 'hed' && i.status == 'failed')",
        "run.steps.plan.exists(i, 'hed' == i.matrix.phase)",
    ] {
        let e = errors(&gate(condition));
        assert!(
            e.iter().any(|d| d.contains(no_such_value)),
            "{condition}: {e:?}"
        );
    }
    let e = errors(&plan_then(
        r#"{ id: s, needs: [plan], image: busybox, env: [[A, "${{ outputs.plan.exists(i, i.matrix.phase in ['base', 'hed']) }}"]] }"#,
    ));
    assert!(
        e.iter()
            .any(|d| d.contains("with `hed`, which no leg of step `plan` has")),
        "{e:?}"
    );
    // A test of coordinates alone that no leg passes, however it is
    // written: through `map`, `startsWith`, an implication.
    let false_for_every_leg = "a test on the coordinates of `plan` is false for every leg (legs: \
                               phase=base, phase=app)";
    for condition in [
        "!('hed' in run.steps.plan.filter(i, i.status == 'failed').map(i, i.matrix.phase))",
        "run.steps.plan.map(i, i.matrix.phase).exists(p, p == 'hed')",
        "run.steps.plan.all(i, !i.matrix.phase.startsWith('hed') || i.status == 'succeeded')",
    ] {
        let e = errors(&gate(condition));
        assert!(
            e.iter().any(|d| d.contains(false_for_every_leg)),
            "{condition}: {e:?}"
        );
    }
    compile(&gate(
        "run.steps.plan.all(i, !i.matrix.phase.startsWith('ap') || i.status == 'succeeded')",
    ));
    // A test of two variables may compare two different legs: the Run
    // decides it.
    for condition in [
        "run.steps.plan.all(i, i.status == 'succeeded' || run.steps.plan.exists(j, j.matrix.phase != i.matrix.phase && j.status == 'succeeded'))",
        "run.steps.plan.all(i, i.status == 'succeeded' || run.steps.plan.map(j, j.matrix.phase).exists(p, p != i.matrix.phase))",
    ] {
        compile(&gate(condition));
    }
    // A coordinate compared with a list, or used as the container of `in`.
    for (condition, why) in [
        (
            "!run.steps.plan.exists(i, i.matrix.phase == ['base'] && i.status == 'failed')",
            "compares `i.matrix.phase` of `run.steps.plan` with a list; matrix coordinates are \
             text, so they are never equal: to test several values, write `in [...]`",
        ),
        (
            "!run.steps.plan.exists(i, 'ba' in i.matrix.phase && i.status == 'failed')",
            "tests membership in `i.matrix.phase` of `run.steps.plan`, which is text, not a list",
        ),
    ] {
        let e = errors(&gate(condition));
        assert!(e.iter().any(|d| d.contains(why)), "{condition}: {e:?}");
    }
    // A number among the values only the Run knows is still a number.
    let e = errors(&plan_then(
        r#"{ id: s, needs: [plan], image: busybox, env: [[A, "${{ outputs.plan.exists(i, i.matrix.phase in [18, i.status]) }}"]] }"#,
    ));
    assert!(
        e.iter().any(|d| {
            d.contains(
            "compares `i.matrix.phase` of `outputs.plan` with a number; matrix coordinates are text"
        )
        }),
        "{e:?}"
    );
    // A macro over a list-valued Result an entry declares is read as the
    // Result is.
    compile(&gate(
        "outputs.plan.all(i, i.status == 'succeeded' && i.results.changes.exists(t, t == 'x'))",
    ));
    // A coordinate compared with a number is never equal.
    let e = errors(&gate(&over("i.matrix.phase == 18")));
    assert!(
        e.iter().any(|d| d.contains(
            "compares `i.matrix.phase` of `run.steps.plan` with a number; matrix coordinates \
             are text"
        )),
        "{e:?}"
    );
    // Nor with any other literal that is not text.
    for (literal, kind, hint) in [
        ("true", "a bool", "quote the value"),
        ("null", "null", "quote the value"),
        ("b'base'", "bytes", "quote the value"),
        (
            "{'base': 1}",
            "a map",
            "to test several values, write `in [...]`",
        ),
    ] {
        let e = errors(&gate(&over(&format!("i.matrix.phase == {literal}"))));
        let want = format!(
            "compares `i.matrix.phase` of `run.steps.plan` with {kind}; matrix coordinates are \
             text, so they are never equal: {hint}"
        );
        assert!(e.iter().any(|d| d.contains(&want)), "{literal}: {e:?}");
    }
    // In a `skip_when` and in a template.
    for step in [
        format!(
            "{{ id: s, needs: [plan], image: busybox, skip_when: \"{}\" }}",
            over("i.matrix.phase == 'hed'")
        ),
        r#"{ id: s, needs: [plan], image: busybox, env: [[A, "${{ size(outputs.plan.filter(i, i.matrix.phase == 'hed')) }}"]] }"#
            .to_string(),
    ] {
        let e = errors(&plan_then(&step));
        assert!(
            e.iter().any(|d| d.contains("keeps no leg of `plan`")),
            "{step}: {e:?}"
        );
    }
    // A combination `exclude` removed, and `!=` on a dimension of one value.
    for (matrix, filter, legs) in [
        (
            "{ dimensions: { phase: [base, app], env: [dev, prod] }, exclude: [\"phase == 'app' && env == 'prod'\"] }",
            "i.matrix.phase == 'app' && i.matrix.env == 'prod'",
            "env=dev,phase=base, env=dev,phase=app, env=prod,phase=base",
        ),
        ("{ dimensions: { phase: [base] } }", "i.matrix.phase != 'base'", "phase=base"),
        // A message lists at most eight legs.
        (
            "{ dimensions: { phase: [a, b, c, d, e, f, g, h, i] } }",
            "i.matrix.phase == 'a' && i.matrix.phase == 'b'",
            "phase=a, phase=b, phase=c, phase=d, phase=e, phase=f, phase=g, phase=h, and 1 more",
        ),
    ] {
        let e = errors(&format!(
            "steps:\n  - {{ id: plan, image: busybox, matrix: {matrix} }}\n  - {{ id: s, needs: [plan], gate: {{ kind: manual, approve_when: \"{}\" }} }}\n",
            over(filter)
        ));
        let want = format!("keeps no leg of `plan` (legs: {legs})");
        assert!(e.iter().any(|d| d.contains(&want)), "{filter}: {e:?}");
    }
    // A filter that keeps a leg, or reads a Result or a status, compiles.
    compile(&gate(&over("i.matrix.phase == 'base'")));
    compile(&gate(
        "size(outputs.plan.filter(i, i.status == 'succeeded' && i.results.changes > 0)) == 0",
    ));
    // A library's legs depend on its caller: it is not decided there.
    compile_with(
        "steps:\n  - { id: q, invoke: file:.scarab/lib/q.yaml }\n",
        &libs(&[(
            ".scarab/lib/q.yaml",
            "steps:\n  - { id: build, image: busybox, matrix: { dimensions: { arch: [linux/amd64] } } }\n  - { id: approve, needs: [build], gate: { kind: manual, approve_when: \"size(outputs.build.filter(i, i.matrix.arch == 'linux/arm64')) == 0 && !outputs.build.exists(i, i.matrix.arch == 'linux/arm64')\" } }\n",
        )]),
    );
}

/// A `filter` that compares a coordinate with a value only the Run knows,
/// an input or a plain need's Result, is decided when the Run decides the
/// condition. When the value matches no leg, the filter keeps none, and
/// `all` over no leg would be true whatever the legs did: the condition is
/// not met, so the gate waits for a person and the Step it guards runs.
/// However the condition is written: `all`, `size(...) == 0`, `!exists`.
#[test]
fn a_filter_on_a_run_value_that_keeps_no_leg_neither_approves_nor_skips() {
    let forms = [
        "outputs.plan.filter(i, i.matrix.phase == VALUE).all(i, i.results.changes == 0)",
        "size(outputs.plan.filter(i, i.matrix.phase == VALUE && i.results.changes > 0)) == 0",
        "!outputs.plan.filter(i, i.matrix.phase == VALUE).exists(i, i.results.changes != 0)",
    ];
    for (value, form) in ["inputs.phase", "outputs.choose.phase"]
        .into_iter()
        .flat_map(|value| forms.map(|form| (value, form)))
    {
        let condition = form.replace("VALUE", value);
        let ir = compile(&format!(
            "interface:\n  inputs:\n    - {{ name: phase, type: string }}\n{}",
            plan_then(&format!(
                "{{ id: choose, image: busybox, results: [phase] }}\n  \
                 - {{ id: approve, needs: [plan, choose], gate: {{ kind: manual, approve_when: \"{condition}\" }} }}\n  \
                 - {{ id: apply, needs: [plan, choose], image: busybox, skip_when: \"{condition}\" }}"
            ))
        ));
        let (gate, apply) = (step_by_id(&ir, "approve"), step_by_id(&ir, "apply"));
        // `base` reports no change, `app` reports 3; the input and `choose`
        // name the same phase.
        let results = |phase: &str| -> Results {
            let mut results = changes(0, 3);
            results["choose"] = json!({ "phase": phase });
            serde_json::from_value(results).unwrap()
        };
        let mut statuses = both_succeeded();
        statuses["choose"] = json!("succeeded");
        let statuses: StepStatuses = serde_json::from_value(statuses).unwrap();
        let params = |phase: &str| BTreeMap::from([("phase".to_string(), json!(phase))]);
        let approve = |phase: &str| -> ConditionDecision {
            decide_condition(
                gate.gate
                    .as_ref()
                    .and_then(|g| g.approve_when.as_deref())
                    .unwrap(),
                gate.scope.as_ref(),
                &gate.matrix_values,
                &params(phase),
                &results(phase),
                &statuses,
                &serde_json::Map::new(),
                ir.ir_version,
            )
        };
        let skip = |phase: &str| -> SkipDecision {
            decide_skip_when(
                apply.skip_when.as_deref().unwrap(),
                skip_when_scope(
                    apply.skip_scope.as_ref(),
                    apply.scope.as_ref(),
                    apply.plugin_gate.is_some(),
                ),
                &apply.matrix_values,
                &params(phase),
                &results(phase),
                &statuses,
                &serde_json::Map::new(),
            )
        };
        let not_met = "a `filter` over `outputs.plan` keeps no leg, so the condition is not met";
        // No leg has `phase=hed`.
        let d = approve("hed");
        assert!(!d.approved, "{condition}: {d:?}");
        assert_eq!(d.reason.as_deref(), Some(not_met), "{condition}");
        let skipped = skip("hed");
        match &skipped {
            SkipDecision::NoSkip { reason, .. } => assert_eq!(reason, not_met, "{condition}"),
            other => panic!("{condition}: {other:?}"),
        }
        // The values it read are kept, for the Run's record.
        assert!(skipped.values().contains_key("outputs.plan"), "{condition}");
        // A leg the filter keeps decides as it reads.
        assert!(approve("base").approved, "{condition}");
        assert!(skip("base").skips(), "{condition}");
        let d = approve("app");
        assert!(!d.approved && d.reason.is_none(), "{condition}: {d:?}");
        assert!(!skip("app").skips(), "{condition}");
    }
}

/// The message for a coordinate `<var>.matrix.<name>` of `path`, compared
/// in `step` with a value that is not a literal outside a `filter`.
fn outside_filter(step: &str, coordinate: &str, path: &str) -> String {
    format!(
        "step `{step}`: compares `{coordinate}` of `{path}` with a value that is not a literal, \
         outside a `filter`; compare a matrix coordinate with a non-literal value inside \
         `filter(...)`; a leg it drops is then not counted"
    )
}

/// A coordinate compared with a value that is not a literal, an input or
/// another Step's Result, in `all`, `exists`, `exists_one` or `map` over
/// the legs, is refused in `approve_when` and `skip_when`: when the value
/// matches no leg, `all` holds whatever the legs did. However the
/// comparison is reached: a two-variable macro, `run.steps`, a value built
/// by another macro, a map literal, `in` a list-valued Result. Inside
/// `filter(...)` it compiles, and the Run decides a filter that keeps no
/// leg; so do a literal and another leg's coordinate.
#[test]
fn a_coordinate_compared_with_a_run_value_outside_a_filter_is_refused() {
    let pipeline = |condition: &str| {
        format!(
            "interface:\n  inputs:\n    - {{ name: phase, type: string }}\n{}",
            plan_then(&format!(
                "{{ id: choose, image: busybox, results: [phase, phases] }}\n  \
                 - {{ id: approve, needs: [plan, choose], gate: {{ kind: manual, approve_when: \"{condition}\" }} }}\n  \
                 - {{ id: apply, needs: [plan, choose], image: busybox, skip_when: \"{condition}\" }}"
            ))
        )
    };
    let refused = |condition: &str, path: &str| {
        let e = errors(&pipeline(condition));
        for step in ["approve", "apply"] {
            let want = outside_filter(step, "i.matrix.phase", path);
            assert!(e.contains(&want), "{condition}: {e:?}");
        }
    };
    for value in ["inputs.phase", "outputs.choose.phase"] {
        for form in [
            "outputs.plan.all(i, i.matrix.phase != VALUE || i.results.changes == 0)",
            "!outputs.plan.exists(i, i.matrix.phase == VALUE && i.results.changes != 0)",
            "outputs.plan.exists_one(i, VALUE == i.matrix.phase)",
            "size(outputs.plan.map(i, i.matrix.phase in [VALUE, 'base'])) > 0",
            // The entry of a two-variable macro is its second variable.
            "outputs.plan.all(n, i, i.matrix.phase != VALUE || i.results.changes == 0)",
            // A value another macro builds from it.
            "outputs.plan.exists(i, i.matrix.phase in [VALUE].map(p, p))",
            // A key of a map literal.
            "outputs.plan.exists(i, i.matrix.phase in {VALUE: true})",
            // Inside a map literal.
            "{'ok': outputs.plan.all(i, i.matrix.phase != VALUE || i.results.changes == 0)}['ok']",
        ] {
            refused(&form.replace("VALUE", value), "outputs.plan");
        }
        refused(
            &format!("run.steps.plan.all(i, i.matrix.phase != {value} || i.status == 'succeeded')"),
            "run.steps.plan",
        );
        // The same inside `filter(...)` compiles.
        compile(&pipeline(&format!(
            "outputs.plan.filter(i, i.matrix.phase == {value}).all(i, i.results.changes == 0)"
        )));
    }
    // `in` a Result that holds a list.
    refused(
        "outputs.plan.exists(i, i.matrix.phase in outputs.choose.phases)",
        "outputs.plan",
    );
    // A literal, or another leg's coordinate, compiles as before, also
    // through what `map` over the legs returns.
    for condition in [
        "outputs.plan.all(i, i.matrix.phase != 'app' || i.results.changes == 0)",
        "outputs.plan.all(i, outputs.plan.exists(j, j.matrix.phase == i.matrix.phase))",
        "outputs.plan.all(i, i.matrix.phase in outputs.plan.map(j, j.matrix.phase))",
        "{'ok': outputs.plan.all(i, i.matrix.phase != 'app' || i.results.changes == 0)}['ok']",
    ] {
        compile(&pipeline(condition));
    }
}

/// The same comparison is refused in every template, `env`, `command` and
/// a caller's `with:`, and in a library, whose inputs are its caller's.
#[test]
fn a_coordinate_compared_with_an_input_is_refused_in_templates_and_libraries() {
    let with_input = |step: &str| {
        format!(
            "interface:\n  inputs:\n    - {{ name: phase, type: string }}\n{}",
            plan_then(step)
        )
    };
    let exists = "outputs.plan.exists(i, i.matrix.phase == inputs.phase)";
    for (step, reader) in [
        (
            format!("{{ id: report, needs: [plan], image: busybox, env: [[A, \"${{{{ {exists} }}}}\"]] }}"),
            "report",
        ),
        (
            format!("{{ id: report, needs: [plan], image: busybox, command: [sh, -c, \"echo ${{{{ {exists} }}}}\"] }}"),
            "report",
        ),
    ] {
        let e = errors(&with_input(&step));
        let want = outside_filter(reader, "i.matrix.phase", "outputs.plan");
        assert!(e.contains(&want), "{step}: {e:?}");
    }
    let lib = libs(&[(
        ".scarab/lib/l.yaml",
        "interface:\n  inputs:\n    - { name: x, type: string }\nsteps:\n  - { id: s, image: busybox, env: [[X, \"${{ inputs.x }}\"]] }\n",
    )]);
    let e = errors_with(
        &with_input(&format!(
            "{{ id: c, needs: [plan], invoke: file:.scarab/lib/l.yaml, with: {{ x: \"${{{{ {exists} }}}}\" }} }}"
        )),
        &lib,
    );
    let want = outside_filter("c", "i.matrix.phase", "outputs.plan");
    assert!(e.contains(&want), "{e:?}");
    // A library's gate, whose input its caller binds.
    let lib = libs(&[(
        ".scarab/lib/q.yaml",
        "interface:\n  inputs:\n    - { name: arch, type: string }\nsteps:\n  - { id: build, image: busybox, matrix: { dimensions: { arch: [amd64, arm64] } } }\n  - { id: approve, needs: [build], gate: { kind: manual, approve_when: \"outputs.build.all(i, i.matrix.arch != inputs.arch || i.status == 'succeeded')\" } }\n",
    )]);
    let e = errors_with(
        "steps:\n  - { id: q, invoke: file:.scarab/lib/q.yaml, with: { arch: amd64 } }\n",
        &lib,
    );
    let want = outside_filter("q/approve", "i.matrix.arch", "outputs.build");
    assert!(e.contains(&want), "{e:?}");
}

/// A `with:` template reads a matrix need as the list of its legs too, so a
/// field of it is refused.
#[test]
fn a_field_of_a_matrix_need_in_a_with_is_refused() {
    let lib = libs(&[(
        ".scarab/lib/l.yaml",
        "interface:\n  inputs:\n    - { name: x, type: string }\nsteps:\n  - { id: s, image: busybox, env: [[X, \"${{ inputs.x }}\"]] }\n",
    )]);
    let e = errors_with(
        &plan_then(
            r#"{ id: c, needs: [plan], invoke: file:.scarab/lib/l.yaml, with: { x: "${{ outputs.plan.changes }}" } }"#,
        ),
        &lib,
    );
    assert!(
        e.iter().any(
            |d| d.starts_with("step `c`: reads `outputs.plan.changes`, but")
                && d.contains("is a matrix Step, so `outputs.plan` is a list")
        ),
        "{e:?}"
    );
}
