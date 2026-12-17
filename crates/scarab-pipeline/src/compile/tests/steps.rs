//! Step kinds and blocks: concurrency, environments, gates (and a `manual`
//! gate's `approve_when`), a Step's `skip_when`, inputs, outputs, cache and
//! `allow_failure`.

use super::{
    compile, compile_with, errors, errors_with, library_errors, libs, parse_error, step_by_id,
};
use crate::compile::{compile_with_libraries, compile_yaml, Libraries};
use crate::diagnostic::PipelineError;
use crate::ir::stored_gate;
use crate::ir::PipelineIr;
use crate::ir::{
    IR_VERSION, IR_VERSION_APPROVE_WHEN_OUTPUTS, IR_VERSION_SCOPED, IR_VERSION_SKIP_WHEN,
};
use crate::params::Interface;
use crate::render::{decide_condition, ConditionDecision, Results, StepStatuses};
use crate::render::{decide_skip_when, skip_when_scope, SkipDecision};
use crate::scope::OutputSource;
use crate::step::Gate;
use crate::step::{AllowFailure, ExitCodes, PluginGateDef, Retry, RetryOn, StepSpec};
use crate::validate::validate;
use serde_json::json;
use std::collections::BTreeMap;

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
    assert_eq!(approve.gate_kind(), Some("manual"));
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
fn timer_gate_requires_a_positive_after() {
    // A timer gate compiles with a wait.
    let ir = compile(r#"steps: [{ id: wait, gate: { kind: timer, after: 3600 } }]"#);
    let g = ir.steps.iter().find(|s| s.id == "wait").unwrap();
    assert_eq!(g.gate_kind(), Some("timer"));
    assert_eq!(g.gate.as_ref().unwrap().after, Some(3600));

    // Missing / zero wait is rejected.
    assert!(errors(r#"steps: [{ id: w, gate: timer }]"#)
        .iter()
        .any(|d| d.contains("must set `gate.after`")));
    assert!(
        errors(r#"steps: [{ id: w, gate: { kind: timer, after: 0 } }]"#)
            .iter()
            .any(|d| d.contains("greater than zero"))
    );
}

#[test]
fn after_only_valid_on_a_timer_gate() {
    for yaml in [
        r#"steps: [{ id: w, gate: { kind: manual, after: 60 } }]"#,
        r#"steps: [{ id: w, gate: { kind: external, after: 60 } }]"#,
    ] {
        assert!(
            errors(yaml)
                .iter()
                .any(|d| d.contains("`gate.after` is only valid on a timer gate")),
            "expected rejection for {yaml}"
        );
    }
}

/// `gate:` in its map form needs a kind (only a plugin gate's invoke step
/// leaves it to the plugin), and refuses a key it does not take.
#[test]
fn a_gate_map_needs_a_kind_and_refuses_unknown_keys() {
    assert!(errors(r#"steps: [{ id: w, gate: { expires_after: 60 } }]"#)
        .iter()
        .any(|d| d
            == "step `w`: `gate:` must name its `kind` (one of manual, timer, external, plugin)"),);
    let e = parse_error(r#"steps: [{ id: w, gate: { kind: manual, expire_after: 60 } }]"#);
    assert!(e.contains("unknown field `expire_after`"), "{e}");
}

/// The flat keys ADR-0091 moved under `gate:` are refused with the
/// `gate:` line to write, built from the Step as written.
#[test]
fn the_moved_gate_keys_are_refused_with_the_gate_line_to_write() {
    for (yaml, want) in [
        (
            "steps: [{ id: wait, gate: timer, gate_after: 600 }]",
            "step `wait`: `gate_after` was removed; a gate's settings are written under \
             `gate:`. Write:\n    gate: { kind: timer, after: 600 }",
        ),
        (
            "steps: [{ id: ok, gate: manual, gate_expires_after: 86400 }]",
            "step `ok`: `gate_expires_after` was removed; a gate's settings are written under \
             `gate:`. Write:\n    gate: { kind: manual, expires_after: 86400 }",
        ),
        (
            "steps: [{ id: t, gate: timer, gate_after: 5, gate_expires_after: 60 }]",
            "step `t`: `gate_after` and `gate_expires_after` were removed; a gate's settings \
             are written under `gate:`. Write:\n    gate: { kind: timer, after: 5, \
             expires_after: 60 }",
        ),
        (
            "steps: [{ id: a, image: alpine, gate_expires_after: 60 }]",
            "step `a`: `gate_expires_after` was removed; a gate's settings are written under \
             `gate:`. Write:\n    gate: { kind: manual, expires_after: 60 }",
        ),
        (
            "steps: [{ id: live, invoke: plugin:argocd/wait, gate_expires_after: 1800 }]",
            "step `live`: `gate_expires_after` was removed; a gate's settings are written \
             under `gate:`. Write:\n    gate: { expires_after: 1800 }",
        ),
    ] {
        let e = errors(yaml);
        assert!(e.iter().any(|d| d == want), "{yaml}: {e:?}");
    }
}

/// An IR stored before ADR-0091 holds a gate's settings in flat keys; it
/// still decodes, with them under `gate:`.
#[test]
fn a_stored_ir_with_the_flat_gate_keys_still_decodes() {
    let stored = serde_json::json!({
        "steps": [
            { "id": "wait", "gate": "timer", "gate_after": 600 },
            { "id": "ok", "gate": "manual", "gate_expires_after": 86400, "needs": ["wait"] }
        ]
    });
    let ir: PipelineIr = serde_json::from_value(stored).expect("old IR decodes");
    assert_eq!(
        ir.steps[0].gate,
        Some(Gate {
            kind: Some("timer".into()),
            after: Some(600),
            expires_after: None,
            approve_when: None,
        })
    );
    assert_eq!(ir.steps[1].gate_kind(), Some("manual"));
    assert_eq!(ir.steps[1].gate_expires_after(), Some(86400));
    // A reader of the stored JSON finds them the same way.
    let step = json!({ "id": "t", "gate": "timer", "gate_after": 600, "gate_expires_after": 900 });
    let gate = stored_gate(&step).unwrap();
    assert_eq!(
        (gate.kind(), gate.after, gate.expires_after),
        (Some("timer"), Some(600), Some(900))
    );
    assert_eq!(stored_gate(&json!({ "id": "s", "image": "x" })), None);
}

/// A gate is stored as v0.18.0 stored it, so a server of that version reads
/// a Run during a rolling update or after a rollback: its kind alone, its
/// settings in the flat keys beside it. That server refuses unknown keys,
/// so a gate step stores no key it did not know.
#[test]
fn a_gate_is_stored_in_the_shape_0_18_reads() {
    let ir = compile(
        "steps:\n  - { id: a, gate: manual }\n  - { id: b, gate: { kind: manual } }\n  \
         - { id: c, gate: { kind: timer, after: 60, expires_after: 600 } }\n",
    );
    let stored = serde_json::to_value(&ir).unwrap();
    assert_eq!(stored["steps"][0]["gate"], json!("manual"));
    assert_eq!(stored["steps"][1]["gate"], json!("manual"));
    let c = &stored["steps"][2];
    assert_eq!(c["gate"], json!("timer"));
    assert_eq!(c["gate_after"], json!(60));
    assert_eq!(c["gate_expires_after"], json!(600));
    // Every key of 0.18.0's `StepSpec` (`deny_unknown_fields`).
    let known = [
        "id",
        "image",
        "gate",
        "deployment",
        "clone",
        "forge_token",
        "registry_auth",
        "build",
        "invoke",
        "with",
        "gate_after",
        "gate_expires_after",
        "artifacts",
        "deploy",
        "command",
        "env",
        "secrets",
        "identities",
        "security",
        "needs",
        "inputs",
        "outputs",
        "cache",
        "timeout",
        "retry",
        "allow_failure",
        "matrix",
        "when",
        "placement_profiles",
        "resources",
        "matrix_values",
        "services",
        "uses",
        "results",
        "deployment_requests",
        "origin",
        "scope",
        "skip_when",
        "skip_scope",
        "guards",
        "plugin_gate",
        "environment_approval_gate",
    ];
    for step in stored["steps"].as_array().unwrap() {
        for key in step.as_object().unwrap().keys() {
            assert!(known.contains(&key.as_str()), "`{key}` in {step}");
        }
    }
    // It reads back the same, and stores the same again.
    let back: PipelineIr = serde_json::from_value(stored.clone()).unwrap();
    assert_eq!(
        back.steps
            .iter()
            .map(|s| s.gate.clone())
            .collect::<Vec<_>>(),
        ir.steps.iter().map(|s| s.gate.clone()).collect::<Vec<_>>()
    );
    assert_eq!(serde_json::to_value(&back).unwrap(), stored);
    // A gate stored as the map (before this shape) reads too.
    let map = json!({ "id": "c", "gate": { "kind": "timer", "after": 60 } });
    assert_eq!(
        serde_json::from_value::<StepSpec>(map).unwrap().gate,
        Some(Gate {
            kind: Some("timer".into()),
            after: Some(60),
            expires_after: None,
            approve_when: None,
        })
    );
}

/// `approve_when` is written under `gate:`; beside it is the stored shape,
/// which a Pipeline file does not write.
#[test]
fn a_flat_approve_when_in_a_pipeline_file_is_refused() {
    let e = errors("steps:\n  - { id: a, gate: manual, approve_when: \"true\" }\n");
    assert!(
        e.iter()
            .any(|d| d.contains("`approve_when` is a gate setting, written under `gate:`")),
        "{e:?}"
    );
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

// --- `allow_failure:`: the exit codes with which a Step's failure does not
// fail its Run, where it may be set, and how a matrix and a library carry it.

fn codes(list: &[i32]) -> Option<AllowFailure> {
    Some(AllowFailure {
        exit_codes: ExitCodes::Codes(list.to_vec()),
        when: None,
    })
}

#[test]
fn exit_codes_are_any_or_a_list_and_round_trip() {
    let ir = compile(
        "steps:\n  - { id: lint, image: busybox, allow_failure: { exit_codes: [1, 2] } }\n  - { id: scan, image: busybox, allow_failure: { exit_codes: any } }\n",
    );
    assert_eq!(step_by_id(&ir, "lint").allow_failure, codes(&[1, 2]));
    assert_eq!(
        step_by_id(&ir, "scan").allow_failure,
        Some(AllowFailure {
            exit_codes: ExitCodes::Any,
            when: None
        })
    );
    // Stored IR: JSON, written back as it was read.
    let stored = serde_json::to_value(&ir.steps).unwrap();
    assert_eq!(stored[0]["allow_failure"], json!({ "exit_codes": [1, 2] }));
    assert_eq!(stored[1]["allow_failure"], json!({ "exit_codes": "any" }));
    let back: Vec<StepSpec> = serde_json::from_value(stored).unwrap();
    assert_eq!(back, ir.steps);
    // And YAML.
    let yaml = serde_yaml::to_string(&ir.steps[1].allow_failure).unwrap();
    let again: Option<AllowFailure> = serde_yaml::from_str(&yaml).unwrap();
    assert_eq!(again, ir.steps[1].allow_failure);
}

#[test]
fn a_step_without_allow_failure_is_stored_as_before() {
    let ir = compile("steps:\n  - { id: a, image: busybox }\n");
    let stored = serde_json::to_value(&ir.steps[0]).unwrap();
    assert!(stored.get("allow_failure").is_none(), "{stored}");
    // A Step stored before the field existed reads back.
    let old: StepSpec = serde_json::from_value(json!({ "id": "a", "image": "busybox" })).unwrap();
    assert_eq!(old.allow_failure, None);
}

#[test]
fn any_allows_1_to_125_and_a_list_only_its_codes() {
    let any = AllowFailure {
        exit_codes: ExitCodes::Any,
        when: None,
    };
    for code in [1, 2, 125] {
        assert!(any.allows(code), "{code}");
    }
    // 126 (cannot run) and 127 (not found): the Step never ran.
    for code in [0, -1, 126, 127, 128, 137, 139, 255] {
        assert!(!any.allows(code), "{code}");
    }
    let list = codes(&[1, 3]).unwrap();
    assert!(list.allows(1) && list.allows(3));
    assert!(!list.allows(2) && !list.allows(0));
    // A list may name them.
    assert!(codes(&[126, 127]).unwrap().allows(127));
    // A stored list naming a signal death still does not allow it.
    assert!(!codes(&[137]).unwrap().allows(137));
}

#[test]
fn bad_exit_codes_are_refused() {
    for (list, expect) in [
        ("[]", "lists no code"),
        ("[0]", "exit code 0 cannot be listed"),
        ("[-1]", "exit code -1 cannot be listed"),
        ("[128]", "a signal killed the process"),
        ("[1, 137]", "exit code 137 cannot be listed"),
    ] {
        let e = errors(&format!(
            "steps:\n  - {{ id: lint, image: busybox, allow_failure: {{ exit_codes: {list} }} }}\n"
        ));
        assert!(e.iter().any(|d| d.contains(expect)), "{list}: {e:?}");
    }
    // `exit_codes` is required, `any` is the only word, and nothing else
    // may be set.
    for block in [
        "{}",
        "{ exit_codes: all }",
        "{ exit_codes: [1], timeout: true }",
    ] {
        parse_error(&format!(
            "steps:\n  - {{ id: lint, image: busybox, allow_failure: {block} }}\n"
        ));
    }
}

#[test]
fn a_gate_a_deploy_step_and_an_invoke_step_cannot_allow_failure() {
    let e = errors("steps:\n  - { id: hold, gate: manual, allow_failure: { exit_codes: any } }\n");
    assert!(
        e.iter()
            .any(|d| d.contains("a gate cannot allow its failure")),
        "{e:?}"
    );
    let e = errors(
        "steps:\n  - { id: ship, image: busybox, deploy: true, allow_failure: { exit_codes: [1] } }\n",
    );
    assert!(
        e.iter()
            .any(|d| d.contains("a `deploy: true` Step cannot allow its failure")),
        "{e:?}"
    );
    let l = libs(&[(".scarab/lib/a.yaml", "steps: [{ id: a, image: busybox }]")]);
    let e = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml, allow_failure: { exit_codes: [1] } }]",
        &l,
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `s`: an invoke step cannot set `allow_failure`")),
        "{e:?}"
    );
    // An invoke's `deploy: true` marks the Steps it inlines, which then
    // cannot allow their failure.
    let l = libs(&[(
        ".scarab/lib/a.yaml",
        "steps: [{ id: a, image: busybox, allow_failure: { exit_codes: [1] } }]",
    )]);
    let e = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml, deploy: true }]",
        &l,
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `s/a`: `allow_failure`: a `deploy: true` Step")),
        "{e:?}"
    );
}

#[test]
fn a_plugin_gate_cannot_allow_failure() {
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
    let yaml = "steps:\n  - { id: live, invoke: plugin:argocd/wait, gate: { expires_after: 60 }, allow_failure: { exit_codes: any } }\n";
    let e = library_errors(yaml, &libraries);
    assert!(
        e.iter()
            .any(|d| d.contains("step `live`: a plugin gate cannot set `allow_failure`")),
        "{e:?}"
    );
    // A stored IR is checked too: a gate node holding one is refused.
    let mut ir = compile_with_libraries(
        "steps:\n  - { id: live, invoke: plugin:argocd/wait, gate: { expires_after: 60 } }\n",
        &libraries,
    )
    .unwrap();
    ir.steps[0].allow_failure = codes(&[1]);
    let e = validate(&ir).unwrap_err();
    assert!(
        e.iter()
            .any(|d| d.contains("a gate cannot allow its failure")),
        "{e:?}"
    );
}

#[test]
fn when_is_decided_per_matrix_instance() {
    let ir = compile(
        r#"
steps:
  - id: test
    image: busybox
    matrix: { dimensions: { os: [linux, windows], arch: [amd64, arm64] } }
    allow_failure: { exit_codes: [1], when: "os == 'windows' && arch != 'amd64'" }
  - id: all
    image: busybox
    matrix: { dimensions: { os: [linux, windows] } }
    allow_failure: { exit_codes: any }
"#,
    );
    assert_eq!(
        step_by_id(&ir, "test[arch=arm64,os=windows]").allow_failure,
        codes(&[1])
    );
    for id in [
        "test[arch=amd64,os=linux]",
        "test[arch=arm64,os=linux]",
        "test[arch=amd64,os=windows]",
    ] {
        assert_eq!(step_by_id(&ir, id).allow_failure, None, "{id}");
    }
    for id in ["all[os=linux]", "all[os=windows]"] {
        assert_eq!(
            step_by_id(&ir, id).allow_failure,
            Some(AllowFailure {
                exit_codes: ExitCodes::Any,
                when: None
            }),
            "{id}"
        );
    }
    // No compiled Step keeps a `when`.
    assert!(ir
        .steps
        .iter()
        .all(|s| s.allow_failure.as_ref().is_none_or(|a| a.when.is_none())));
}

#[test]
fn when_runs_after_exclude_and_must_be_a_valid_predicate() {
    let ir = compile(
        r#"
steps:
  - id: test
    image: busybox
    matrix: { dimensions: { os: [linux, windows, mac] }, exclude: ["os == 'mac'"] }
    allow_failure: { exit_codes: [1], when: "os != 'linux'" }
"#,
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["test[os=linux]", "test[os=windows]"]);
    assert_eq!(
        step_by_id(&ir, "test[os=windows]").allow_failure,
        codes(&[1])
    );
    for (when, expect) in [
        ("os ==", "`allow_failure.when`"),
        ("matrix.os == 'linux'", "`allow_failure.when`"),
        ("'linux'", "`allow_failure.when`"),
    ] {
        let e = errors(&format!(
            "steps:\n  - id: t\n    image: busybox\n    matrix: {{ dimensions: {{ os: [linux] }} }}\n    allow_failure: {{ exit_codes: [1], when: \"{when}\" }}\n"
        ));
        assert!(e.iter().any(|d| d.contains(expect)), "{when}: {e:?}");
    }
}

#[test]
fn when_without_a_matrix_is_refused() {
    let e = errors(
        "steps:\n  - { id: t, image: busybox, allow_failure: { exit_codes: [1], when: \"true\" } }\n",
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `t`: `allow_failure`: `when` chooses which instances")),
        "{e:?}"
    );
}

#[test]
fn a_library_steps_allow_failure_is_kept_through_nested_invokes() {
    let l = libs(&[
        (
            ".scarab/lib/outer.yaml",
            "steps:\n  - { id: lint, image: busybox, allow_failure: { exit_codes: [1] } }\n  - { id: inner, invoke: file:.scarab/lib/inner.yaml, needs: [lint] }\n",
        ),
        (
            ".scarab/lib/inner.yaml",
            "steps:\n  - id: test\n    image: busybox\n    matrix: { dimensions: { os: [linux, windows] } }\n    allow_failure: { exit_codes: any, when: \"os == 'windows'\" }\n",
        ),
    ]);
    let ir = compile_with(
        "steps:\n  - { id: app, invoke: file:.scarab/lib/outer.yaml }\n",
        &l,
    );
    assert_eq!(step_by_id(&ir, "app/lint").allow_failure, codes(&[1]));
    assert_eq!(
        step_by_id(&ir, "app/inner/test[os=windows]").allow_failure,
        Some(AllowFailure {
            exit_codes: ExitCodes::Any,
            when: None
        })
    );
    assert_eq!(
        step_by_id(&ir, "app/inner/test[os=linux]").allow_failure,
        None
    );
}

// --- a `manual` gate's `approve_when` (ADR-0091 §2) ---------------------

/// Decide `gate`'s condition as the engine does when it is reached, in a
/// Run compiled at this version.
fn decide(
    gate: &StepSpec,
    results: serde_json::Value,
    statuses: serde_json::Value,
) -> ConditionDecision {
    decide_at(gate, results, statuses, IR_VERSION_APPROVE_WHEN_OUTPUTS)
}

/// [`decide`] in a Run stored at `ir_version`.
fn decide_at(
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
}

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
    assert!(decide(step_by_id(&ir, "g"), json!({}), failed).approved);
    // A Pipeline file's gate reads a matrix need by its own id: no Step has
    // that id, so it has no status and its `{}` (where `all` is true) does
    // not approve.
    let ir = compile(&yaml.replace("CONDITION", "outputs.plan.all(i, i.results.changes == 0)"));
    let ok = json!({ "scan": "succeeded", "plan[phase=base]": "succeeded", "plan[phase=app]": "succeeded" });
    let d = decide(step_by_id(&ir, "g"), json!({}), ok);
    assert!(!d.approved, "{d:?}");
    assert_eq!(
        d.reason.as_deref(),
        Some("no Step `plan` succeeded upstream of the gate")
    );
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
fn a_condition_over_a_matrix_need_with_no_instances_decides_no_value() {
    // A Run compiled before the compiler refused such a need (ADR-0095 §2):
    // its scope lists no instance, and `[].all(...)` is true.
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
    let why = "`outputs.plan` lists no instances: its matrix keeps no combination";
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
        SkipDecision::Error {
            values: BTreeMap::from([("outputs.plan".to_string(), json!([]))]),
            reason: why.to_string(),
        }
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
fn decide_skip(step: &StepSpec, results: serde_json::Value) -> SkipDecision {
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
            "step `q/approve`: `gate.approve_when` reads `outputs.plan`, but step `plan` declares \
          no `results:`; add `results: [<name>]` to `plan` (a declared Result must arrive, so a \
          Step that succeeds always has it), or read only its status with `run.steps`"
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
             a Step that succeeds always has it), or read only its status with `run.steps`"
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
fn only_the_skip_when_reads_a_matrix_need_as_a_list() {
    // A container Step whose other templates read the matrix need: they
    // keep the reading they have without `skip_when`.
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
    let without = compile(&yaml.replace(
        "    skip_when: \"outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)\"\n",
        "",
    ));
    let apply = step_by_id(&ir, "apply");
    assert_eq!(apply.scope, step_by_id(&without, "apply").scope);
    assert!(apply.scope.is_none(), "{:?}", apply.scope);
    let skip_scope = apply.skip_scope.as_ref().expect("a scope of its own");
    assert!(matches!(
        skip_scope.outputs.get("plan"),
        Some(OutputSource::Instances(list)) if list.len() == 2
    ));
    // The approve gate of the ADR's example keeps no scope either.
    let ir = compile(MATRIX_PLAN);
    assert!(step_by_id(&ir, "approve").scope.is_none());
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
