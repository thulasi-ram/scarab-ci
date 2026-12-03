//! `${{ run.steps.<id>.status }}` (ADR-0088): which Steps a template may
//! read the status of, how a library's names resolve, and how it renders.

use super::{compile, compile_with, errors, errors_with, launch, launch_with_statuses, libs};
use crate::render::{preview_image, render, Facts, Templates};
use crate::scope::Scope;
use crate::step::StepSpec;
use serde_json::json;
use std::collections::BTreeMap;

fn step<'a>(ir: &'a crate::ir::PipelineIr, id: &str) -> &'a StepSpec {
    ir.steps
        .iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no step `{id}`"))
}

fn env_of(step: &StepSpec, statuses: serde_json::Value) -> Result<Vec<String>, String> {
    launch_with_statuses(step, json!({}), json!({}), statuses)
        .map(|r| r.env.into_iter().map(|(_, v)| v).collect())
}

#[test]
fn a_step_reads_the_status_of_a_step_upstream_of_it() {
    let ir = compile(
        r#"
steps:
  - { id: lint, image: busybox }
  - { id: build, image: busybox, needs: [lint] }
  - id: notify
    image: busybox
    needs: [build]
    env: [[LINT, "${{ run.steps.lint.status }}"], [BUILD, '${{ run.steps["build"].status }}']]
"#,
    );
    let notify = step(&ir, "notify");
    // Nothing is added to the Step for the read: upstream is through `needs`.
    assert_eq!(notify.needs.0, ["build"]);
    assert_eq!(notify.scope, None);
    assert_eq!(
        env_of(notify, json!({ "lint": "failed", "build": "succeeded" })).unwrap(),
        ["failed", "succeeded"]
    );
    // A status the engine does not supply does not render.
    let e = env_of(notify, json!({ "build": "succeeded" })).unwrap_err();
    assert!(!e.is_empty());
}

#[test]
fn only_a_step_upstream_of_the_reader_is_readable() {
    let pipeline = |read: &str| {
        format!(
            r#"
steps:
  - {{ id: a, image: busybox }}
  - {{ id: b, image: busybox, needs: [a] }}
  - {{ id: side, image: busybox }}
  - {{ id: c, image: busybox, needs: [b], env: [[S, '${{{{ {read} }}}}']] }}
  - {{ id: d, image: busybox, needs: [c] }}
"#
        )
    };
    compile(&pipeline("run.steps.a.status"));
    for (read, expect) in [
        (
            "run.steps.side.status",
            "step `c`: `env[0][1]` reads `run.steps.side.status`, but `side` is not upstream \
             of step `c`",
        ),
        ("run.steps.c.status", "but `c` is not upstream of step `c`"),
        ("run.steps.d.status", "but `d` is not upstream of step `c`"),
        (
            "run.steps.nope.status",
            "reads `run.steps.nope.status`, which is not a Step of this Pipeline",
        ),
    ] {
        let e = errors(&pipeline(read));
        assert!(e.iter().any(|d| d.contains(expect)), "{read}: {e:?}");
    }
}

#[test]
fn run_holds_only_step_statuses_by_a_constant_id() {
    for read in [
        "run",
        "run.steps",
        "run.steps.a",
        "run.steps.a.result",
        "run.steps[inputs.x].status",
        "run.id",
    ] {
        let e = errors(&format!(
            "steps:\n  - {{ id: a, image: busybox }}\n  - {{ id: b, image: busybox, needs: [a], env: [[S, '${{{{ {read} }}}}']] }}\n"
        ));
        assert!(
            e.iter()
                .any(|d| d.contains("reads `run` in a form the compiler cannot resolve")),
            "{read}: {e:?}"
        );
    }
}

#[test]
fn a_matrix_step_is_read_one_instance_at_a_time() {
    let pipeline = |read: &str| {
        format!(
            "steps:\n  - {{ id: test, image: busybox, matrix: {{ dimensions: {{ os: [linux, windows] }} }} }}\n  - {{ id: report, image: busybox, needs: [test], env: [[S, '${{{{ {read} }}}}']] }}\n"
        )
    };
    let e = errors(&pipeline("run.steps.test.status"));
    assert!(
        e.iter().any(|d| d.contains("`test` is a matrix Step")),
        "{e:?}"
    );
    let ir = compile(&pipeline(r#"run.steps["test[os=windows]"].status"#));
    assert_eq!(
        env_of(
            step(&ir, "report"),
            json!({ "test[os=linux]": "succeeded", "test[os=windows]": "failed" })
        )
        .unwrap(),
        ["failed"]
    );
}

#[test]
fn no_when_reads_run() {
    let e = errors(
        "steps:\n  - { id: a, image: busybox }\n  - { id: b, image: busybox, needs: [a], when: \"run.steps.a.status == 'failed'\" }\n",
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `b`: `when` reads `run`; a `when:` is decided when the Run")),
        "{e:?}"
    );
    let e = errors(
        "on:\n  push: { when: \"run.steps.a.status == 'failed'\" }\nsteps:\n  - { id: a, image: busybox }\n",
    );
    assert!(
        e.iter()
            .any(|d| d.contains("trigger `push`: `when` reads `run`")),
        "{e:?}"
    );
    // A library Step's own `when`, and an invoke's.
    let l = libs(&[(
        ".scarab/lib/a.yaml",
        "steps:\n  - { id: x, image: busybox }\n  - { id: y, image: busybox, needs: [x], when: \"run.steps.x.status == 'failed'\" }\n",
    )]);
    let e = errors_with(
        "steps:\n  - { id: app, invoke: file:.scarab/lib/a.yaml }\n",
        &l,
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `app/y`: `when` reads `run`")),
        "{e:?}"
    );
    let l = libs(&[(".scarab/lib/b.yaml", "steps: [{ id: x, image: busybox }]")]);
    let e = errors_with(
        "steps:\n  - { id: pre, image: busybox }\n  - { id: app, needs: [pre], invoke: file:.scarab/lib/b.yaml, when: \"run.steps.pre.status == 'failed'\" }\n",
        &l,
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `app`: `when` reads `run`")),
        "{e:?}"
    );
}

#[test]
fn a_library_reads_its_own_steps_by_the_names_it_gives_them() {
    let l = libs(&[
        (
            ".scarab/lib/outer.yaml",
            "steps:\n  - { id: inner, invoke: file:.scarab/lib/inner.yaml }\n",
        ),
        (
            ".scarab/lib/inner.yaml",
            "steps:\n  - { id: x, image: busybox }\n  - { id: y, image: busybox, needs: [x], env: [[S, \"${{ run.steps.x.status }}\"]] }\n",
        ),
    ]);
    // `x` is also a Step of the Pipeline: the library still reads its own.
    let ir = compile_with(
        "steps:\n  - { id: x, image: busybox }\n  - { id: app, needs: [x], invoke: file:.scarab/lib/outer.yaml }\n",
        &l,
    );
    let y = step(&ir, "app/inner/y");
    assert_eq!(
        y.scope.as_ref().unwrap().run_steps,
        BTreeMap::from([("x".to_string(), "app/inner/x".to_string())])
    );
    assert_eq!(
        env_of(y, json!({ "x": "succeeded", "app/inner/x": "failed" })).unwrap(),
        ["failed"]
    );
}

#[test]
fn a_library_cannot_read_a_step_that_is_not_its_own_or_not_upstream() {
    let compile_lib = |lib: &str| {
        errors_with(
            "steps:\n  - { id: pre, image: busybox }\n  - { id: app, needs: [pre], invoke: file:.scarab/lib/a.yaml }\n",
            &libs(&[(".scarab/lib/a.yaml", lib)]),
        )
    };
    let e = compile_lib(
        "steps:\n  - { id: x, image: busybox, env: [[S, \"${{ run.steps.pre.status }}\"]] }\n",
    );
    assert!(
        e.iter().any(|d| d.contains(
            "reads `run.steps.pre.status`, which is not a Step of library `.scarab/lib/a.yaml`"
        )),
        "{e:?}"
    );
    let e = compile_lib(
        "steps:\n  - { id: x, image: busybox }\n  - { id: y, image: busybox, env: [[S, \"${{ run.steps.x.status }}\"]] }\n",
    );
    assert!(
        e.iter()
            .any(|d| d.contains("but `x` is not upstream of step `app/y`")),
        "{e:?}"
    );
    let e = compile_lib(
        "steps:\n  - { id: m, image: busybox, matrix: { dimensions: { os: [linux] } } }\n  - { id: y, image: busybox, needs: [m], env: [[S, \"${{ run.steps.m.status }}\"]] }\n",
    );
    assert!(
        e.iter().any(|d| d.contains("`m` is a matrix Step")),
        "{e:?}"
    );
}

#[test]
fn a_with_template_reads_the_status_in_the_callers_scope() {
    let l = libs(&[(
        ".scarab/lib/a.yaml",
        "interface:\n  inputs: [{ name: pre, type: string }]\nsteps:\n  - { id: x, image: busybox, env: [[S, \"${{ inputs.pre }}\"]] }\n",
    )]);
    let ir = compile_with(
        "steps:\n  - { id: pre, image: busybox }\n  - { id: app, needs: [pre], invoke: file:.scarab/lib/a.yaml, with: { pre: \"${{ run.steps.pre.status }}\" } }\n",
        &l,
    );
    let x = step(&ir, "app/x");
    let env = env_of(x, json!({ "pre": "failed" })).unwrap();
    assert!(env.contains(&"failed".to_string()), "{env:?}");
    // Not upstream of the invoke: refused, named by the invoke Step.
    let e = errors_with(
        "steps:\n  - { id: pre, image: busybox }\n  - { id: app, invoke: file:.scarab/lib/a.yaml, with: { pre: \"${{ run.steps.pre.status }}\" } }\n",
        &l,
    );
    assert!(
        e.iter().any(|d| d.contains(
            "step `app`: `with.pre` reads `run.steps.pre.status`, but `pre` is not upstream"
        )),
        "{e:?}"
    );
    // An input bound to a status has no value when the Run is created, so
    // a library `when` cannot read it.
    let l = libs(&[(
        ".scarab/lib/w.yaml",
        "interface:\n  inputs: [{ name: pre, type: string }]\nsteps:\n  - { id: x, image: busybox, when: \"inputs.pre == 'failed'\" }\n",
    )]);
    let e = errors_with(
        "steps:\n  - { id: pre, image: busybox }\n  - { id: app, needs: [pre], invoke: file:.scarab/lib/w.yaml, with: { pre: \"${{ run.steps.pre.status }}\" } }\n",
        &l,
    );
    assert!(
        e.iter()
            .any(|d| d.contains("reads `inputs.pre`, which the caller binds to a template")),
        "{e:?}"
    );
}

#[test]
fn an_invoke_step_has_no_status_of_its_own() {
    let l = libs(&[(".scarab/lib/a.yaml", "steps: [{ id: x, image: busybox }]")]);
    let pipeline = |read: &str| {
        format!(
            "steps:\n  - {{ id: app, invoke: file:.scarab/lib/a.yaml }}\n  - {{ id: after, image: busybox, needs: [app], env: [[S, '${{{{ {read} }}}}']] }}\n"
        )
    };
    let e = errors_with(&pipeline("run.steps.app.status"), &l);
    assert!(
        e.iter().any(|d| d.contains("`app` is an invoke step")),
        "{e:?}"
    );
    let ir = compile_with(&pipeline(r#"run.steps["app/x"].status"#), &l);
    assert_eq!(
        env_of(step(&ir, "after"), json!({ "app/x": "succeeded" })).unwrap(),
        ["succeeded"]
    );
}

#[test]
fn a_status_reaches_a_step_only_through_env() {
    // Like a Step's results: a value from outside the Pipeline file.
    let e = errors(
        "steps:\n  - { id: a, image: busybox }\n  - { id: b, image: busybox, needs: [a], command: [notify, \"${{ run.steps.a.status }}\"] }\n",
    );
    assert!(e.iter().any(|d| d.contains("`command[1]`")), "{e:?}");
}

#[test]
fn a_status_is_not_known_when_the_run_is_created() {
    let image = "${{ run.steps.a.status }}";
    assert_eq!(
        preview_image(
            image,
            None,
            &BTreeMap::new(),
            &BTreeMap::new(),
            &serde_json::Map::new()
        ),
        image
    );
    // Without statuses (a launch that supplies none) it does not render.
    let ir = compile(
        "steps:\n  - { id: a, image: busybox }\n  - { id: b, image: busybox, needs: [a], env: [[S, \"${{ run.steps.a.status }}\"]] }\n",
    );
    assert!(launch(step(&ir, "b"), json!({}), json!({})).is_err());
    let statuses = BTreeMap::from([("a".to_string(), "succeeded".to_string())]);
    let b = step(&ir, "b");
    let r = render(
        Templates {
            image: &b.image,
            command: &b.command,
            env: &b.env,
        },
        b.scope.as_ref(),
        &b.matrix_values,
        Facts::Launch {
            params: &BTreeMap::new(),
            declared: &[],
            results: &BTreeMap::new(),
            statuses: &statuses,
            event: &serde_json::Map::new(),
        },
    )
    .unwrap();
    assert_eq!(r.env, [("S".to_string(), "succeeded".to_string())]);
}

#[test]
fn a_scope_that_reads_no_status_is_stored_as_before() {
    let stored = serde_json::to_value(Scope::run()).unwrap();
    assert_eq!(stored, json!({ "inputs": "run" }));
    let old: Scope = serde_json::from_value(json!({ "inputs": "run" })).unwrap();
    assert_eq!(old, Scope::run());
}
