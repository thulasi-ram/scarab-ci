//! Step kinds and blocks: concurrency, environments, gates, inputs, outputs and cache.

use super::{compile, compile_with, errors, libs};
use crate::compile::compile_yaml;
use crate::diagnostic::PipelineError;
use crate::ir::PipelineIr;
use crate::step::{Retry, RetryOn};
use serde_json::json;

#[test]
fn duplicate_step_ids_are_rejected() {
    let diags = errors(
        r#"
            steps:
              - { id: a, image: busybox }
              - { id: a, image: alpine }
            "#,
    );
    assert!(
        diags.iter().any(|d| d.contains("duplicate step id `a`")),
        "got {diags:?}"
    );
}

#[test]
fn concurrency_block_compiles_and_defaults_policy_to_queue() {
    let ir = compile(
        r#"
            concurrency:
              group: deploy-prod
            steps:
              - { id: a, image: busybox }
            "#,
    );
    let c = ir.concurrency.clone().expect("concurrency present");
    assert_eq!(c.group, "deploy-prod");
    assert_eq!(c.policy, "queue", "policy defaults to the safe queue");

    // Round-trips through serde_json unchanged (self-describing IR).
    let back: PipelineIr = serde_json::from_str(&serde_json::to_string(&ir).unwrap()).unwrap();
    assert_eq!(ir, back);
}

#[test]
fn concurrency_accepts_cancel_in_progress_and_rejects_unknown_policy() {
    let ir = compile(
        r#"
            concurrency: { group: pr-42, policy: cancel-in-progress }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert_eq!(ir.concurrency.unwrap().policy, "cancel-in-progress");

    let diags = errors(
        r#"
            concurrency: { group: g, policy: nonsense }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| d.contains("unknown policy `nonsense`")),
        "got {diags:?}"
    );
}

#[test]
fn concurrency_group_interpolation_is_checked_at_submit() {
    // A well-formed interpolated group compiles.
    compile(
        r#"
            concurrency: { group: "deploy-${{ event.branch }}" }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    // A broken interpolation is a submit-time error.
    let diags = errors(
        r#"
            concurrency: { group: "deploy-${{ 1 + }}" }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert!(
        diags.iter().any(|d| d.contains("concurrency: group")),
        "got {diags:?}"
    );
}

#[test]
fn a_concurrency_group_reads_only_inputs_and_event() {
    compile(
        r#"
            concurrency: { group: "deploy-${{ inputs.env }}-${{ event.branch }}" }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    for (group, want) in [
        ("deploy-${{ outputs.a.x }}", "reads `outputs`"),
        ("deploy-${{ secrets.X }}", "reads `secrets`"),
        ("deploy-${{ matrix.os }}", "reads `matrix`"),
    ] {
        let diags = errors(&format!(
            "concurrency: {{ group: \"{group}\" }}\nsteps: [{{ id: a, image: busybox }}]\n"
        ));
        assert!(diags.iter().any(|d| d.contains(want)), "{group}: {diags:?}");
    }
}

#[test]
fn environment_target_compiles_and_round_trips() {
    let ir = compile(
        r#"
            environment: prod
            steps: [{ id: deploy, image: busybox }]
            "#,
    );
    assert_eq!(ir.environment.as_deref(), Some("prod"));
    let back: PipelineIr = serde_json::from_str(&serde_json::to_string(&ir).unwrap()).unwrap();
    assert_eq!(ir, back);

    // A pipeline with no environment stays a plain CI pipeline.
    let ci = compile("steps: [{ id: a, image: busybox }]");
    assert!(ci.environment.is_none());
}

#[test]
fn empty_environment_target_is_rejected() {
    let diags = errors(
        r#"
            environment: ""
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| d.contains("environment: target must not be empty")),
        "got {diags:?}"
    );
}

#[test]
fn gate_step_compiles_without_an_image() {
    let ir = compile(
        r#"
            steps:
              - { id: build, image: busybox }
              - { id: approve, gate: manual, needs: [build] }
              - { id: deploy, image: busybox, needs: [approve] }
            "#,
    );
    let approve = ir.steps.iter().find(|s| s.id == "approve").unwrap();
    assert!(approve.is_gate());
    assert_eq!(approve.gate.as_deref(), Some("manual"));
    assert!(approve.image.is_empty());
    // The gate keeps its DAG position between build and deploy.
    assert_eq!(approve.needs.0, vec!["build".to_string()]);
}

#[test]
fn gate_step_rejects_unknown_kind_and_a_stray_image() {
    let unknown = errors(r#"steps: [{ id: g, gate: whenever }]"#);
    assert!(
        unknown
            .iter()
            .any(|d| d.contains("unknown gate kind `whenever`")),
        "got {unknown:?}"
    );
    let with_image = errors(r#"steps: [{ id: g, gate: manual, image: busybox }]"#);
    assert!(
        with_image.iter().any(|d| d.contains("launches nothing")),
        "got {with_image:?}"
    );
}

#[test]
fn timer_gate_requires_a_positive_gate_after() {
    // A timer gate compiles with a wait.
    let ir = compile(r#"steps: [{ id: wait, gate: timer, gate_after: 3600 }]"#);
    let g = ir.steps.iter().find(|s| s.id == "wait").unwrap();
    assert_eq!(g.gate.as_deref(), Some("timer"));
    assert_eq!(g.gate_after, Some(3600));

    // Missing / zero wait is rejected.
    assert!(errors(r#"steps: [{ id: w, gate: timer }]"#)
        .iter()
        .any(|d| d.contains("must set `gate_after`")));
    assert!(errors(r#"steps: [{ id: w, gate: timer, gate_after: 0 }]"#)
        .iter()
        .any(|d| d.contains("greater than zero")));
}

#[test]
fn gate_after_only_valid_on_a_timer_gate() {
    for yaml in [
        r#"steps: [{ id: w, gate: manual, gate_after: 60 }]"#,
        r#"steps: [{ id: w, image: busybox, gate_after: 60 }]"#,
    ] {
        assert!(
            errors(yaml)
                .iter()
                .any(|d| d.contains("only valid on a timer gate")),
            "expected rejection for {yaml}"
        );
    }
}

#[test]
fn non_gate_step_without_an_image_is_rejected() {
    let diags = errors(r#"steps: [{ id: a }]"#);
    assert!(
        diags.iter().any(|d| d.contains("step `a`: missing image")),
        "got {diags:?}"
    );
}

#[test]
fn explicit_inputs_compile_and_must_be_a_subset_of_needs() {
    let ir = compile(
        r#"
            steps:
              - { id: b, image: busybox }
              - { id: c, image: busybox }
              - { id: d, image: busybox, needs: [b, c], inputs: [b] }
            "#,
    );
    let d = ir.steps.iter().find(|s| s.id == "d").unwrap();
    assert_eq!(d.inputs.as_deref(), Some(["b".to_string()].as_slice()));

    // An input that is not among the step's needs is rejected.
    let diags = errors(
        r#"
            steps:
              - { id: b, image: busybox }
              - { id: d, image: busybox, needs: [b], inputs: [c] }
            "#,
    );
    assert!(
        diags
            .iter()
            .any(|d| d.contains("input `c` is not among its needs")),
        "got {diags:?}"
    );
}

#[test]
fn explicit_outputs_compile_and_must_be_workspace_relative() {
    let ir = compile(r#"steps: [{ id: build, image: rust, outputs: [dist/, VERSION] }]"#);
    let b = ir.steps.iter().find(|s| s.id == "build").unwrap();
    assert_eq!(
        b.outputs.as_deref(),
        Some(["dist/".to_string(), "VERSION".to_string()].as_slice())
    );

    // Absolute paths, `..` traversal, and an empty list are rejected.
    assert!(
        errors(r#"steps: [{ id: b, image: rust, outputs: ["/etc/passwd"] }]"#)
            .iter()
            .any(|d| d.contains("workspace-relative"))
    );
    assert!(
        errors(r#"steps: [{ id: b, image: rust, outputs: ["../x"] }]"#)
            .iter()
            .any(|d| d.contains("workspace-relative"))
    );
    assert!(errors(r#"steps: [{ id: b, image: rust, outputs: [] }]"#)
        .iter()
        .any(|d| d.contains("at least one path")));
}

/// ADR-0065 s1: a well-formed `cache:` compiles through; the malformed
/// shapes are submit-time diagnostics, never runtime surprises.
#[test]
fn cache_compiles_and_its_validation_rejects_the_dangerous_shapes() {
    let ir = compile(
        r#"steps: [{ id: b, image: node, cache: { dirs: [node_modules, .cargo],
               key: [package-lock.json] } }]"#,
    );
    let b = ir.steps.iter().find(|s| s.id == "b").unwrap();
    let cache = b.cache.as_ref().expect("cache compiled through");
    assert_eq!(cache.dirs, vec!["node_modules", ".cargo"]);
    assert_eq!(cache.key, vec!["package-lock.json"]);

    // Empty dirs / empty key.
    assert!(
        errors(r#"steps: [{ id: b, image: n, cache: { dirs: [], key: [l] } }]"#)
            .iter()
            .any(|d| d.contains("at least one directory"))
    );
    assert!(
        errors(r#"steps: [{ id: b, image: n, cache: { dirs: [d], key: [] } }]"#)
            .iter()
            .any(|d| d.contains("at least one key file"))
    );
    // Dir-clobber shapes (amendment #2): `.`, `..`, `.git*`, absolute.
    for bad in [".", "a/..", ".git", ".github/x", "/abs"] {
        assert!(
            !errors(&format!(
                r#"steps: [{{ id: b, image: n, cache: {{ dirs: ["{bad}"], key: [l] }} }}]"#
            ))
            .is_empty(),
            "cache dir {bad:?} must be rejected"
        );
    }
    // `=`/`,` would break the `dir=root,…` env the fetcher parses.
    for bad in ["a=b", "a,b"] {
        assert!(
            errors(&format!(
                r#"steps: [{{ id: b, image: n, cache: {{ dirs: ["{bad}"], key: [l] }} }}]"#
            ))
            .iter()
            .any(|d| d.contains("`=` or `,`")),
            "cache dir {bad:?} must be rejected"
        );
    }
    // Mutual prefix-overlap among dirs.
    assert!(
        errors(r#"steps: [{ id: b, image: n, cache: { dirs: [a, a/b], key: [l] } }]"#)
            .iter()
            .any(|d| d.contains("overlap"))
    );
    // outputs ∩ cache.dirs (amendment #4), both directions + glob:
    // equality, an output INSIDE a cache dir, an output that is a PREFIX
    // of a cache dir, and a glob that covers it.
    for (outputs, dirs) in [
        ("[node_modules]", "[node_modules]"),
        ("[node_modules/pkg]", "[node_modules]"),
        ("[dist]", "[dist/cache]"),
        ("[\"*\"]", "[node_modules]"),
    ] {
        assert!(
            errors(&format!(
                r#"steps: [{{ id: b, image: n, outputs: {outputs},
                       cache: {{ dirs: {dirs}, key: [l] }} }}]"#
            ))
            .iter()
            .any(|d| d.contains("overlaps cache dir")),
            "outputs {outputs} must conflict with cache dirs {dirs}"
        );
    }
    // Disjoint outputs COEXIST with a cache dir — the amendment rejects
    // overlap, never coexistence. (`compile`, not `errors`: the helper
    // panics on a pipeline that compiles, which is the point here.)
    let ok = compile(
        r#"steps: [{ id: b, image: n, outputs: [dist],
               cache: { dirs: [node_modules], key: [l] } }]"#,
    );
    let b = ok.steps.iter().find(|s| s.id == "b").unwrap();
    assert_eq!(b.outputs.as_deref(), Some(["dist".to_string()].as_slice()));
    assert!(b.cache.is_some(), "the disjoint cache survives compile");
    // Key files are workspace-relative.
    assert!(
        errors(r#"steps: [{ id: b, image: n, cache: { dirs: [d], key: ["../x"] } }]"#)
            .iter()
            .any(|d| d.contains("workspace-relative"))
    );
}

#[test]
fn explicit_inputs_fan_in_over_a_matrixed_need() {
    let ir = compile(
        r#"
            steps:
              - id: build
                image: rust
                matrix: { dimensions: { os: [linux, mac] } }
              - { id: ship, image: busybox, needs: [build], inputs: [build] }
            "#,
    );
    let ship = ir.steps.iter().find(|s| s.id == "ship").unwrap();
    assert_eq!(
        ship.inputs.as_deref(),
        Some(["build[os=linux]".to_string(), "build[os=mac]".to_string()].as_slice()),
        "an input on a matrixed need fans to all its instances"
    );
}

// --- retry: {on, max} (ADR-0020 syntax, ADR-0047 semantics) -------------

#[test]
fn retry_parses_and_lands_in_the_compiled_ir() {
    let ir = compile(
        r#"
            steps:
              - id: flaky
                image: busybox
                retry: { on: failure, max: 3 }
            "#,
    );
    assert_eq!(
        ir.steps[0].retry,
        Some(Retry {
            on: RetryOn::Failure,
            max: 3
        })
    );
}

#[test]
fn retry_on_defaults_to_failure() {
    let ir = compile(
        r#"
            steps:
              - id: flaky
                image: busybox
                retry: { max: 2 }
            "#,
    );
    assert_eq!(
        ir.steps[0].retry,
        Some(Retry {
            on: RetryOn::Failure,
            max: 2
        })
    );
}

#[test]
fn no_retry_is_the_default() {
    let ir = compile("steps: [{ id: a, image: busybox }]");
    assert_eq!(ir.steps[0].retry, None);
    // And the compiled IR round-trips without a retry key at all.
    let json = serde_json::to_value(&ir).unwrap();
    assert!(json["steps"][0].get("retry").is_none());
}

#[test]
fn retry_max_bounds_are_validated() {
    for max in [0, 11] {
        let yaml = format!("steps: [{{ id: a, image: busybox, retry: {{ max: {max} }} }}]");
        match compile_yaml(&yaml) {
            Err(PipelineError::Validation(errs)) => {
                // The bound error carries the at-least-once warning at the
                // opt-in point (ADR-0047: never over-promise safety).
                assert!(
                    errs.iter()
                        .any(|e| e.contains("retry.max") && e.contains("at-least-once")),
                    "max={max}: {errs:?}"
                );
            }
            other => panic!("max={max}: expected validation error, got {other:?}"),
        }
    }
}

#[test]
fn retry_on_a_gate_step_is_rejected() {
    match compile_yaml(
        r#"
            steps:
              - id: approve
                gate: manual
                retry: { max: 1 }
            "#,
    ) {
        Err(PipelineError::Validation(errs)) => {
            assert!(
                errs.iter().any(|e| e.contains("must not set `retry`")),
                "{errs:?}"
            );
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

// --- deploy marker (ADR-0074 §2) ----------------------------------------

#[test]
fn deploy_marks_a_run_from_the_pipeline_or_any_step() {
    let unmarked = compile("steps:\n  - { id: test, image: rust }\n");
    assert!(!unmarked.is_deploy());
    // An Environment alone does not make a deploy Run.
    let governed = compile("environment: production\nsteps:\n  - { id: smoke, image: curl }\n");
    assert!(!governed.is_deploy());

    let pipeline = compile("deploy: true\nsteps:\n  - { id: ship, image: helm }\n");
    assert!(pipeline.is_deploy());
    assert!(pipeline.deploy_steps().is_empty(), "no Step is marked");

    let step = compile(
        r#"
            steps:
              - { id: build, image: rust }
              - { id: ship, image: helm, needs: [build], deploy: true }
            "#,
    );
    assert!(step.is_deploy());
    assert_eq!(step.deploy_steps(), ["ship"]);
    // Unmarked fields stay out of the stored IR.
    let stored = serde_json::to_value(&step).unwrap();
    assert!(stored.get("deploy").is_none());
    assert!(stored["steps"][0].get("deploy").is_none());
    assert_eq!(stored["steps"][1]["deploy"], json!(true));
}

#[test]
fn deploy_on_a_gate_step_is_rejected() {
    match compile_yaml(
        r#"
            steps:
              - { id: approve, gate: manual, deploy: true }
            "#,
    ) {
        Err(PipelineError::Validation(errs)) => {
            assert!(
                errs.iter().any(|e| e.contains("must not set `deploy`")),
                "{errs:?}"
            );
        }
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[test]
fn deploy_on_an_invoke_marks_the_inlined_steps_but_not_gates() {
    let lib = r#"
            steps:
              - { id: approve, gate: manual }
              - { id: ship, image: helm, needs: [approve] }
        "#;
    let marked_lib = lib.replacen("steps:", "deploy: true\n            steps:", 1);
    for (caller, libs) in [
        (
            "steps:\n  - { id: prod, invoke: file:.scarab/lib/ship.yaml, deploy: true }\n",
            libs(&[(".scarab/lib/ship.yaml", lib)]),
        ),
        (
            "steps:\n  - { id: prod, invoke: file:.scarab/lib/ship.yaml }\n",
            libs(&[(".scarab/lib/ship.yaml", &marked_lib)]),
        ),
    ] {
        let ir = compile_with(caller, &libs);
        assert_eq!(ir.deploy_steps(), ["prod/ship"], "{caller}");
    }
    let plain = compile_with(
        "steps:\n  - { id: prod, invoke: file:.scarab/lib/ship.yaml }\n",
        &libs(&[(".scarab/lib/ship.yaml", lib)]),
    );
    assert!(!plain.is_deploy());
}
