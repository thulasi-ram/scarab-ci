//! Reads of step results, and per-compile bounds.

use super::{compile, compile_with, errors, errors_with, libs};
use crate::compile::limits::{MAX_INVOKE_EXPANSIONS, MAX_SOURCE_BYTES};
use crate::compile::{compile_yaml, MAX_LIBRARY_SOURCE_BYTES};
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
    ] {
        let ds = errors(&format!("steps: {steps}\n"));
        assert!(ds.iter().any(|d| d == want), "{steps}: {ds:?}");
    }
    // Reading a Step it needs compiles, a matrixed one by its authored id.
    for steps in [
        r#"[{ id: a, image: busybox }, { id: b, image: busybox, needs: [a], env: [[V, "${{ outputs.a.v }}"]] }]"#,
        r#"[{ id: a, image: busybox, matrix: { dimensions: { os: [l, m] } } }, { id: b, image: busybox, needs: [a], env: [[V, "${{ outputs.a.v }}"]] }]"#,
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
