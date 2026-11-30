//! The step graph: needs, cycles, and matrix expansion.

use super::{compile, errors};
use crate::compile::limits::{
    MAX_MATRIX_COMBINATIONS_PER_COMPILE, MAX_MATRIX_EXCLUDES, MAX_MATRIX_EXCLUDE_CHECKS,
};
use crate::ir::{PipelineIr, IR_VERSION};
use crate::when::excluded_steps;
use serde_json::json;

#[test]
fn valid_diamond_dag_compiles_and_round_trips() {
    let ir = compile(
        r#"
            ir_version: 1
            steps:
              - { id: a, image: busybox }
              - { id: b, image: busybox, needs: [a] }
              - { id: c, image: busybox, needs: [a] }
              - { id: d, image: busybox, needs: [b, c] }
            "#,
    );
    assert_eq!(ir.ir_version, 1);
    assert_eq!(ir.steps.len(), 4);

    // IR round-trips through serde_json unchanged.
    let json = serde_json::to_string(&ir).unwrap();
    let back: PipelineIr = serde_json::from_str(&json).unwrap();
    assert_eq!(ir, back);
}

#[test]
fn ir_version_defaults_when_omitted() {
    let ir = compile("steps: [{ id: a, image: busybox }]");
    assert_eq!(ir.ir_version, IR_VERSION);
}

#[test]
fn matrix_expands_to_cartesian_product() {
    let ir = compile(
        r#"
            steps:
              - id: build
                image: rust
                matrix:
                  dimensions:
                    os: [linux, mac]
                    arch: [amd64, arm64]
            "#,
    );
    assert_eq!(ir.steps.len(), 4);
    // No compiled step keeps its matrix; ids are deterministic (keys sorted).
    assert!(ir.steps.iter().all(|s| s.matrix.is_none()));
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert!(ids.contains(&"build[arch=amd64,os=linux]"));
    assert!(ids.contains(&"build[arch=arm64,os=mac]"));
    // Coordinate is recorded for later CEL interpolation.
    let linux_amd = ir
        .steps
        .iter()
        .find(|s| s.id == "build[arch=amd64,os=linux]")
        .unwrap();
    assert_eq!(linux_amd.matrix_values.get("os").unwrap(), "linux");
    assert_eq!(linux_amd.matrix_values.get("arch").unwrap(), "amd64");
}

/// RT-m1: a matrix value holding the separator the server names sidecar
/// log streams with gives a step id whose stream reads as a sidecar of
/// another step (`t[v=1]::service-0]` of `t[v=1]`). The compiler
/// refuses it with one diagnostic naming the value; a step id written
/// with the separator is refused too.
#[test]
fn a_matrix_value_containing_the_sidecar_separator_is_refused() {
    let diags = errors(
        r#"
            steps:
              - id: t
                image: busybox
                matrix:
                  dimensions:
                    v: ["1", "1]::service-0"]
                    os: [linux, mac]
            "#,
    );
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(
        diags[0].contains("step `t`: matrix value `v: 1]::service-0` contains `::service-`"),
        "{diags:?}"
    );

    let diags = errors("steps: [{ id: \"a::service-0\", image: busybox }]");
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert!(
        diags[0].contains("step `a::service-0`: a step id may not contain `::service-`"),
        "{diags:?}"
    );

    // A value without the whole separator compiles.
    compile(
        r#"
            steps:
              - id: t
                image: busybox
                matrix:
                  dimensions:
                    v: ["a::b", "service-1", "x::service"]
            "#,
    );
}

#[test]
fn needs_on_a_matrixed_step_fans_into_all_instances() {
    let ir = compile(
        r#"
            steps:
              - id: build
                image: rust
                matrix:
                  dimensions:
                    os: [linux, mac]
              - id: release
                image: busybox
                needs: [build]
            "#,
    );
    let release = ir.steps.iter().find(|s| s.id == "release").unwrap();
    assert_eq!(
        release.needs.0,
        vec!["build[os=linux]".to_string(), "build[os=mac]".to_string()]
    );
}

#[test]
fn cyclic_dependencies_are_rejected() {
    let diags = errors(
        r#"
            steps:
              - { id: a, image: busybox, needs: [c] }
              - { id: b, image: busybox, needs: [a] }
              - { id: c, image: busybox, needs: [b] }
            "#,
    );
    assert!(
        diags.iter().any(|d| d.contains("cycle")),
        "expected a cycle diagnostic, got {diags:?}"
    );
}

#[test]
fn dangling_needs_is_rejected() {
    let diags = errors("steps: [{ id: a, image: busybox, needs: [ghost] }]");
    assert!(
        diags.iter().any(|d| d.contains("unknown step `ghost`")),
        "got {diags:?}"
    );
}

#[test]
fn empty_matrix_dimension_is_rejected() {
    let diags = errors(
        r#"
            steps:
              - id: build
                image: rust
                matrix:
                  dimensions:
                    os: []
            "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| d.contains("dimension `os` has no values")),
        "got {diags:?}"
    );
}

#[test]
fn matrix_exclude_predicate_drops_combinations() {
    let ir = compile(
        r#"
            steps:
              - id: build
                image: rust
                matrix:
                  dimensions:
                    os: [linux, windows]
                    arch: [amd64, arm64]
                  exclude:
                    - "os == 'windows' && arch == 'arm64'"
            "#,
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ir.steps.len(), 3, "one combo excluded, got {ids:?}");
    assert!(!ids.contains(&"build[arch=arm64,os=windows]"));
    assert!(ids.contains(&"build[arch=amd64,os=windows]"));
}

/// `exclude` is evaluated once per distinct value of the dimensions a
/// predicate reads, with a dimension of one value bound too, and only
/// where an earlier predicate kept the combination; its length and its
/// checks are capped.
#[test]
fn matrix_exclude_reads_its_dimensions_and_is_capped() {
    let ir = compile(
        r#"
            steps:
              - id: t
                image: rust
                matrix:
                  dimensions:
                    a: ["1", "2", "3"]
                    b: [x, y]
                    c: [k]
                  exclude:
                    - "a == '1'"
                    - "c == 'k' && b == 'y' && int(a) > 2"
                    - "int(a) == 2 && b == 'x'"
            "#,
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["t[a=2,b=y,c=k]", "t[a=3,b=x,c=k]"]);
    assert_eq!(ir.steps[0].matrix_values["c"], "k");

    // A predicate that errors where an earlier one excluded everything
    // is never evaluated; one that is not a boolean is an error.
    compile(
        r#"steps: [{ id: t, image: rust, matrix: { dimensions: { a: [x] }, exclude: ["true", "int(a) > 0"] } }]"#,
    );
    let e = errors(
        r#"steps: [{ id: t, image: rust, matrix: { dimensions: { a: [x] }, exclude: ["a"] } }]"#,
    );
    assert!(e[0].contains("expected a boolean"), "{e:?}");

    let many = ["\"a == 'z'\""; MAX_MATRIX_EXCLUDES + 1].join(", ");
    let e = errors(&format!(
        "steps: [{{ id: t, image: rust, matrix: {{ dimensions: {{ a: [x] }}, exclude: [{many}] }} }}]"
    ));
    assert!(
        e[0].contains(&format!("the limit is {MAX_MATRIX_EXCLUDES}")),
        "{e:?}"
    );

    let dims: Vec<String> = (0..16).map(|d| format!("d{d}: [a, b]")).collect();
    let preds = ["\"d0 == 'z'\""; MAX_MATRIX_EXCLUDE_CHECKS / 65_536 + 1].join(", ");
    let e = errors(&format!(
        "steps: [{{ id: t, image: rust, matrix: {{ dimensions: {{ {} }}, exclude: [{preds}] }} }}]",
        dims.join(", ")
    ));
    assert!(
        e[0].contains(&format!("the limit is {MAX_MATRIX_EXCLUDE_CHECKS}")),
        "{e:?}"
    );

    // The bounds are per compile: matrices that each fit, and exclude
    // every combination, still add up.
    let step = |i: usize, exclude: &str| {
        format!(
            "  - {{ id: s{i}, image: rust, matrix: {{ dimensions: {{ {} }}, exclude: [{exclude}] }} }}\n",
            dims.join(", ")
        )
    };
    let per = MAX_MATRIX_EXCLUDE_CHECKS / 65_536;
    let yaml: String = (0..=per).map(|i| step(i, "\"true\"")).collect();
    let e = errors(&format!("steps:\n{yaml}"));
    assert_eq!(e.len(), 1, "{e:?}");
    assert!(
        e[0].starts_with(&format!("step `s{per}`: the pipeline's matrices need more")),
        "{e:?}"
    );
    let per = MAX_MATRIX_COMBINATIONS_PER_COMPILE / 65_536;
    let yaml: String = (0..=per).map(|i| step(i, "")).collect();
    let e = errors(&format!("steps:\n{yaml}"));
    assert!(
        e.last()
            .unwrap()
            .starts_with(&format!("step `s{per}`: the pipeline's matrices have more")),
        "{e:?}"
    );
}

#[test]
fn excluded_steps_reports_when_false_steps() {
    let ir = compile(
        r#"
            steps:
              - { id: build, image: busybox }
              - { id: deploy, image: busybox, needs: [build], when: "event.branch == 'main'" }
              - { id: notify, image: busybox, needs: [deploy] }
            "#,
    );

    // On main the guard holds — nothing excluded.
    assert!(
        excluded_steps(&ir, &json!({ "event": { "branch": "main" } }))
            .unwrap()
            .is_empty()
    );

    // Off main only `deploy` (the guarded step) is excluded; the DAG keeps its
    // edges so the engine transitively skips `notify` (ADR-0033).
    let excluded = excluded_steps(&ir, &json!({ "event": { "branch": "feat" } })).unwrap();
    assert_eq!(excluded, vec!["deploy".to_string()]);
}
