//! Reads of step results and statuses, and per-compile bounds.

use super::{
    compile, compile_with, compile_yaml_with_libs, errors, errors_with, launch,
    launch_with_statuses, libs, step_by_id, PipelineError,
};
use crate::compile::limits::{MAX_INVOKE_EXPANSIONS, MAX_SOURCE_BYTES};
use crate::compile::{compile_yaml, MAX_LIBRARY_SOURCE_BYTES};
use crate::render::{preview_image, render, Facts, Templates};
use crate::scope::Scope;
use crate::step::StepSpec;
use serde_json::json;
use std::collections::BTreeMap;

// --- declared `results:` checks every `${{ outputs }}` read ---------------

#[test]
fn a_read_of_a_declared_result_compiles() {
    compile(
        r#"
            steps:
              - { id: bump, image: busybox, results: [images, version] }
              - id: wait
                image: argoproj/argocd
                needs: [bump]
                command: ["argocd", "app", "wait"]
                env: [[I, "${{ outputs.bump.images }}"], [V, "${{ outputs.bump.version }}"]]
            "#,
    );
}

/// git-bug 4c2d1f6: a Step renders with the results of its own `needs`
/// only, so a read of any other Step failed the reading Step at launch.
/// It is a compile error: a Step that is not among `needs` (not even
/// through a Step it needs), or no Step at all. Whatever surface the
/// read sits in, and whether or not the producer declares `results:`.
#[test]
fn a_read_of_a_step_outside_needs_is_a_compile_error() {
    for (steps, want) in [
        (
            r#"[{ id: a, image: busybox }, { id: b, image: busybox, env: [[V, "${{ outputs.a.v }}"]] }]"#,
            "step `b`: reads `outputs.a.v` but does not `needs: [a]`",
        ),
        (
            r#"[{ id: a, image: busybox, results: [v] }, { id: m, image: busybox, needs: [a] }, { id: b, image: busybox, needs: [m], env: [[V, "${{ outputs.a.v }}"]] }]"#,
            "step `b`: reads `outputs.a.v` but does not `needs: [a]`",
        ),
        (
            r#"[{ id: a, image: busybox }, { id: b, image: busybox, needs: [a], env: [[V, "${{ outputs.ghost.v }}"]] }]"#,
            "step `b`: reads `outputs.ghost.v`, which is not a Step of this Pipeline",
        ),
        (
            r#"[{ id: a, image: "reg/${{ outputs.ghost.v }}" }]"#,
            "step `a`: reads `outputs.ghost.v`, which is not a Step of this Pipeline",
        ),
        // A matrixed Step needed whole is the list of its legs (ADR-0095 §1).
        (
            r#"[{ id: a, image: busybox, matrix: { dimensions: { os: [l, m] } } }, { id: b, image: busybox, needs: [a], env: [[V, "${{ outputs.a.v }}"]] }]"#,
            "step `b`: reads `outputs.a.v`, but `a` is a matrix Step, so `outputs.a` is a list \
             of its legs, each `{matrix, results, status}`; read `outputs.a.map(i, i.results.v)`, \
             or one leg by its id, `outputs[\"a[<dimension>=<value>]\"].v`",
        ),
    ] {
        let ds = errors(&format!("steps: {steps}\n"));
        assert!(ds.iter().any(|d| d == want), "{steps}: {ds:?}");
    }
    // Reading a Step it needs compiles, a matrixed one as its list or by a
    // leg's id.
    for steps in [
        r#"[{ id: a, image: busybox }, { id: b, image: busybox, needs: [a], env: [[V, "${{ outputs.a.v }}"]] }]"#,
        r#"[{ id: a, image: busybox, matrix: { dimensions: { os: [l, m] } } }, { id: b, image: busybox, needs: [a], env: [[V, "${{ outputs.a.map(i, i.results.v) }}"]] }]"#,
        r#"[{ id: a, image: busybox, matrix: { dimensions: { os: [l, m] } } }, { id: b, image: busybox, needs: [a], env: [[V, "${{ outputs['a[os=l]'].v }}"]] }]"#,
    ] {
        assert!(
            compile_yaml(&format!("steps: {steps}\n")).is_ok(),
            "{steps}"
        );
    }
}

#[test]
fn a_read_of_an_undeclared_result_is_a_compile_error() {
    for surface in [
        r#"{ id: wait, image: busybox, needs: [bump], command: ["${{ outputs.bump.imgaes }}"] }"#,
        r#"{ id: wait, image: busybox, needs: [bump], env: [[I, "${{ outputs.bump.imgaes }}"]] }"#,
        r#"{ id: wait, image: "reg/${{ outputs.bump.imgaes }}", needs: [bump] }"#,
    ] {
        let yaml = format!(
            "steps:\n  - {{ id: bump, image: busybox, results: [images] }}\n  - {surface}\n"
        );
        let ds = errors(&yaml);
        assert!(
            ds.iter().any(|d| d.contains("`wait`")
                && d.contains("outputs.bump.imgaes")
                && d.contains("does not declare")
                && d.contains("[images]")),
            "{surface}: got {ds:?}"
        );
    }
}

/// A Step that declares no `results:` keeps the open ADR-0041 map.
#[test]
fn a_step_without_results_is_not_checked() {
    compile(
        r#"
            steps:
              - { id: bump, image: busybox }
              - { id: wait, image: busybox, needs: [bump], env: [[A, "${{ outputs.bump.anything }}"]] }
            "#,
    );
}

/// A library step's declared results check reads of it through the
/// reader's view of the invoke: an exposed output `images` is library
/// step `images`'s result `images`.
#[test]
fn a_read_through_an_invoke_seam_is_checked_against_declared_results() {
    let lib = |declared: &str| {
        format!(
            "interface:\n  outputs: [images]\nsteps:\n  - {{ id: images, image: busybox, results: [{declared}] }}\n"
        )
    };
    let caller = r#"
            steps:
              - { id: deploy, invoke: file:.scarab/lib/deploy.yaml }
              - { id: wait, image: busybox, needs: [deploy], env: [[I, "${{ outputs.deploy.images }}"]] }
            "#;
    let ds = errors_with(
        caller,
        &libs(&[(".scarab/lib/deploy.yaml", &lib("digest"))]),
    );
    assert!(
        ds.iter().any(|d| d.contains("`wait`")
            && d.contains("reads `outputs.deploy.images`, which step `deploy/images`")
            && d.contains("does not declare")),
        "got: {ds:?}"
    );
    compile_with(
        caller,
        &libs(&[(".scarab/lib/deploy.yaml", &lib("images"))]),
    );
}

/// The compiler must know which Step every `outputs` read names inside a
/// library and in a `with:` value; a computed one is refused.
#[test]
fn an_outputs_read_with_a_computed_step_is_refused() {
    let refused = "reads `outputs` in a form the compiler cannot resolve to a Step";
    let lib = |command: &str| {
        format!(
            "interface: {{ inputs: [{{ name: v, type: string, required: false, default: d }}] }}\nsteps:\n  - {{ id: s, image: busybox, command: [{command:?}] }}\n"
        )
    };
    let ds = errors_with(
        "steps: [{ id: c, invoke: file:a.yaml }]",
        &libs(&[("a.yaml", &lib("${{ outputs[matrix.k].v }}"))]),
    );
    assert!(
        ds.iter().any(
            |d| d.starts_with("library `a.yaml`, step `s`: `command[0]` ") && d.contains(refused)
        ),
        "{ds:?}"
    );
    let ds = errors_with(
        r#"steps: [{ id: c, invoke: file:a.yaml, with: { v: "${{ outputs.exists(k, true) }}" } }]"#,
        &libs(&[("a.yaml", &lib("${{ inputs.v }}"))]),
    );
    assert!(
        ds.iter()
            .any(|d| d.starts_with("step `c`: `with.v` ") && d.contains(refused)),
        "{ds:?}"
    );
}

/// The libraries one compile reads are bounded in all, each counted once
/// however often it is invoked. (Each source here fails to parse at its
/// first byte, so the test reads little.)
#[test]
fn library_source_is_bounded_per_compile() {
    let big = format!("@{}", "x".repeat(MAX_SOURCE_BYTES - 1));
    let n = MAX_LIBRARY_SOURCE_BYTES / MAX_SOURCE_BYTES;
    let names: Vec<String> = (0..=n).map(|i| format!("l{i}.yaml")).collect();
    let files: BTreeMap<String, String> = names.iter().map(|k| (k.clone(), big.clone())).collect();
    // The same library invoked many times counts once.
    let mut yaml = String::from("steps:\n");
    for i in 0..50 {
        yaml.push_str(&format!("  - {{ id: a{i}, invoke: file:l0.yaml }}\n"));
    }
    let ds = errors_with(&yaml, &files);
    assert!(ds.iter().all(|d| d.contains("failed to parse")), "{ds:?}");
    // One more library than fits is refused, by name.
    let mut yaml = String::from("steps:\n");
    for (i, name) in names.iter().enumerate() {
        yaml.push_str(&format!("  - {{ id: b{i}, invoke: file:{name} }}\n"));
    }
    let ds = errors_with(&yaml, &files);
    assert!(
        ds.iter().any(|d| d.starts_with(&format!(
            "step `b{n}`: library `l{n}.yaml` is past the limit"
        ))),
        "{ds:?}"
    );
}

/// Every `invoke:` expansion counts against a bound, including one whose
/// matrix `exclude` removes every combination, which adds no Step and no
/// problem.
#[test]
fn invoke_expansions_are_bounded_when_nothing_is_inlined() {
    let fan = |target: &str| -> String {
        (0..30)
            .map(|k| {
                format!(
                    "  - {{ id: k{k}, invoke: \"{target}\", matrix: {{ dimensions: {{ a: [x] }}, exclude: [\"true\"] }} }}\n"
                )
            })
            .collect()
    };
    let l1 = format!("steps:\n{}", fan("file:l2.yaml"));
    let l2 = format!("steps:\n{}", fan("file:l3.yaml"));
    let l3 = "steps: [{ id: s, image: busybox }]";
    let ds = errors_with(
        &format!("steps:\n{}", fan("file:l1.yaml")),
        &libs(&[("l1.yaml", &l1), ("l2.yaml", &l2), ("l3.yaml", l3)]),
    );
    assert_eq!(
        ds,
        vec![format!(
            "step `k29`: the pipeline expands more than {MAX_INVOKE_EXPANSIONS} `invoke:` \
             steps, counting a library each time it is invoked; the limit is \
             {MAX_INVOKE_EXPANSIONS}"
        )]
    );
}

// --- `${{ run.steps.<id>.status }}`: which Steps a template may read the
// status of, how a library's names resolve, and how it renders.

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
    let notify = step_by_id(&ir, "notify");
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

/// A matrix Step's own id reads as the list of its legs (ADR-0095 §1),
/// each `{matrix, status}` in expansion order; a field of the list is
/// refused with the forms that read it; one leg reads by its id.
#[test]
fn a_matrix_step_reads_as_a_list_or_one_leg_at_a_time() {
    let pipeline = |read: &str| {
        format!(
            "steps:\n  - {{ id: test, image: busybox, matrix: {{ dimensions: {{ os: [linux, windows] }} }} }}\n  - {{ id: report, image: busybox, needs: [test], env: [[S, '${{{{ {read} }}}}']] }}\n"
        )
    };
    let statuses = json!({ "test[os=linux]": "succeeded", "test[os=windows]": "failed" });
    let ir = compile(&pipeline(
        r#"run.steps.test.map(i, i.matrix.os + "=" + i.status).join(",")"#,
    ));
    assert_eq!(
        env_of(step_by_id(&ir, "report"), statuses.clone()).unwrap(),
        ["linux=succeeded,windows=failed"]
    );
    let e = errors(&pipeline("run.steps.test.status"));
    assert!(
        e.iter().any(|d| d.contains(
            "`test` is a matrix Step, so `run.steps.test` is a list of its legs, each \
             `{matrix, status}`; read `run.steps.test.map(i, i.status)`"
        )),
        "{e:?}"
    );
    let ir = compile(&pipeline(r#"run.steps["test[os=windows]"].status"#));
    assert_eq!(
        env_of(step_by_id(&ir, "report"), statuses).unwrap(),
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
    let y = step_by_id(&ir, "app/inner/y");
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
        e.iter().any(|d| d.contains(
            "`m` is a matrix Step, so `run.steps.m` is a list of its legs, each \
             `{matrix, status}`; read `run.steps.m.map(i, i.status)`"
        )),
        "{e:?}"
    );
    // Its own matrix Step, read whole, is the list of its legs.
    let ir = compile_with(
        "steps:\n  - { id: pre, image: busybox }\n  - { id: app, needs: [pre], invoke: file:.scarab/lib/a.yaml }\n",
        &libs(&[(
            ".scarab/lib/a.yaml",
            "steps:\n  - { id: m, image: busybox, matrix: { dimensions: { os: [linux, mac] } } }\n  - { id: y, image: busybox, needs: [m], env: [[S, \"${{ run.steps.m.map(i, i.matrix.os + '=' + i.status).join(',') }}\"]] }\n",
        )]),
    );
    assert_eq!(
        env_of(
            step_by_id(&ir, "app/y"),
            json!({ "app/m[os=linux]": "succeeded", "app/m[os=mac]": "skipped" })
        )
        .unwrap(),
        ["linux=succeeded,mac=skipped"]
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
    let x = step_by_id(&ir, "app/x");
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
        env_of(step_by_id(&ir, "after"), json!({ "app/x": "succeeded" })).unwrap(),
        ["succeeded"]
    );
    // In a library the inlined Steps are not its own, so the message does
    // not point at them.
    let l = libs(&[
        (".scarab/lib/a.yaml", "steps: [{ id: x, image: busybox }]"),
        (
            ".scarab/lib/outer.yaml",
            "steps:\n  - { id: app, invoke: file:.scarab/lib/a.yaml }\n  - { id: after, image: busybox, needs: [app], env: [[S, '${{ run.steps.app.status }}']] }\n",
        ),
    ]);
    let e = errors_with(
        "steps: [{ id: o, invoke: file:.scarab/lib/outer.yaml }]\n",
        &l,
    );
    assert!(
        e.iter().any(|d| d.contains("`app` is an invoke step")
            && d.contains("a library reads the status of its own Steps only")
            && !d.contains("Steps it inlines")),
        "{e:?}"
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

/// `run.steps.<id>.status` follows the rules of `outputs.<id>.<name>` in
/// every place a template is written: allowed in `image:`, refused in
/// `command:`, and through a library input by that input's type.
#[test]
fn a_status_is_placed_as_a_result_is() {
    let typed = |ty: &str| {
        libs(&[(
            ".scarab/lib/c.yaml",
            &format!(
                "interface:\n  inputs: [{{ name: v, type: {ty} }}]\nsteps:\n  - {{ id: say, image: busybox, command: [echo, \"${{{{ inputs.v }}}}\"] }}\n"
            ),
        )])
    };
    let choice = libs(&[(
        ".scarab/lib/c.yaml",
        "interface:\n  inputs: [{ name: v, type: choice, options: [succeeded, failed, skipped] }]\nsteps:\n  - { id: say, image: busybox, command: [echo, \"${{ inputs.v }}\"] }\n",
    )]);
    let cases = [
        (
            "image",
            "  - { id: b, image: \"busybox:${{ X }}\", needs: [a] }\n",
            libs(&[]),
        ),
        (
            "command",
            "  - { id: b, image: busybox, needs: [a], command: [echo, \"${{ X }}\"] }\n",
            libs(&[]),
        ),
        (
            "choice input",
            "  - { id: app, needs: [a], invoke: file:.scarab/lib/c.yaml, with: { v: \"${{ X }}\" } }\n",
            choice,
        ),
        (
            "string input",
            "  - { id: app, needs: [a], invoke: file:.scarab/lib/c.yaml, with: { v: \"${{ X }}\" } }\n",
            typed("string"),
        ),
    ];
    let diagnostics = |yaml: &str, l: &BTreeMap<String, String>| -> Vec<String> {
        match compile_yaml_with_libs(yaml, l) {
            Ok(_) => Vec::new(),
            Err(PipelineError::Validation(d)) => d,
            Err(e) => panic!("{e:?}"),
        }
    };
    for (place, step, l) in &cases {
        let with = |expr: &str| {
            let yaml = format!(
                "steps:\n  - {{ id: a, image: busybox }}\n{}",
                step.replace('X', expr)
            );
            diagnostics(&yaml, l)
                .into_iter()
                .map(|d| d.replace(expr, "X"))
                .collect::<Vec<_>>()
        };
        let (result, status) = (with("outputs.a.x"), with("run.steps.a.status"));
        assert_eq!(result, status, "{place}");
        match *place {
            "image" | "choice input" => assert!(status.is_empty(), "{place}: {status:?}"),
            "command" => assert!(!status.is_empty(), "{place}"),
            _ => {}
        }
    }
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
    assert!(launch(step_by_id(&ir, "b"), json!({}), json!({})).is_err());
    let statuses = BTreeMap::from([("a".to_string(), "succeeded".to_string())]);
    let b = step_by_id(&ir, "b");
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
