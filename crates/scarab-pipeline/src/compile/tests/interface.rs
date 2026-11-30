//! Library interfaces and typed parameters.

use super::{compile, compile_with, errors, errors_with, launch, libs};
use crate::compile::compile_yaml;
use crate::diagnostic::PipelineError;
use crate::ir::PipelineIr;
use crate::params::{OutputSpec, ParamType};
use serde_json::json;
use std::collections::BTreeMap;

// --- invoke interface (ADR-0038 slice 3) ----------------------------------

/// A library declaring required inputs and an exposed output.
const IFACE_LIB: &str = r#"
        interface:
          inputs:  [region, replicas]
          outputs: [url]
        steps:
          - { id: plan, image: tf, command: ["plan"] }
          - { id: url, image: tf, command: ["apply"], needs: [plan] }
    "#;

#[test]
fn a_satisfied_interface_compiles_injects_params_and_reads_output_refs() {
    let ir = compile_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/deploy.yaml
                with: { region: us-east-1, replicas: "3" }
              - { id: notify, image: busybox, env: [[URL, "${{ outputs.deploy.url }}"]], needs: [deploy] }
            "#,
        &libs(&[(".scarab/lib/deploy.yaml", IFACE_LIB)]),
    );
    // Inputs reach every inlined step as SCARAB_PARAM_* env (ADR-0008),
    // added when it launches.
    let plan = ir.steps.iter().find(|s| s.id == "deploy/plan").unwrap();
    assert!(plan.env.is_empty());
    let env = launch(plan, json!({}), json!({})).unwrap().env;
    assert!(env.contains(&("SCARAB_PARAM_REGION".to_string(), "us-east-1".to_string())));
    assert!(env.contains(&("SCARAB_PARAM_REPLICAS".to_string(), "3".to_string())));
    // The invoke step is gone; the exposed-output reference compiled fine.
    assert!(ir.steps.iter().all(|s| !s.is_invoke()));
    assert!(ir.steps.iter().any(|s| s.id == "deploy/url"));
    // The output reference is kept as written (ADR-0076): the reading
    // Step's scope names the backing Step, which it needs.
    let notify = ir.steps.iter().find(|s| s.id == "notify").unwrap();
    assert_eq!(notify.env[0].1, "${{ outputs.deploy.url }}");
    assert!(notify.needs.0.contains(&"deploy/url".to_string()));
    let r = launch(
        notify,
        json!({}),
        json!({ "deploy/url": { "url": "https://svc" }, "deploy/plan": { "url": "no" } }),
    )
    .unwrap();
    assert_eq!(
        r.env.last(),
        Some(&("URL".to_string(), "https://svc".to_string()))
    );
}

#[test]
fn a_missing_required_input_is_rejected() {
    let errs = errors_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/deploy.yaml
                with: { region: us-east-1 }
            "#,
        &libs(&[(".scarab/lib/deploy.yaml", IFACE_LIB)]),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("missing required input `replicas`")),
        "got {errs:?}"
    );
}

#[test]
fn an_unknown_extra_input_is_rejected() {
    let errs = errors_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/deploy.yaml
                with: { region: us-east-1, replicas: "3", bogus: x }
            "#,
        &libs(&[(".scarab/lib/deploy.yaml", IFACE_LIB)]),
    );
    assert!(
        errs.iter().any(|e| e.contains("unknown input `bogus`")),
        "got {errs:?}"
    );
}

#[test]
fn a_reference_to_an_undeclared_output_is_a_compile_error() {
    let errs = errors_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/deploy.yaml
                with: { region: us-east-1, replicas: "3" }
              - { id: notify, image: busybox, command: ["echo", "${{ outputs.deploy.secret_ip }}"], needs: [deploy] }
            "#,
        &libs(&[(".scarab/lib/deploy.yaml", IFACE_LIB)]),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("references undeclared output `outputs.deploy.secret_ip`")),
        "got {errs:?}"
    );
}

#[test]
fn reading_an_output_without_needing_the_invoke_is_a_compile_error() {
    let errs = errors_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/deploy.yaml
                with: { region: us-east-1, replicas: "3" }
              - { id: notify, image: busybox, command: ["echo", "${{ outputs.deploy.url }}"] }
            "#,
        &libs(&[(".scarab/lib/deploy.yaml", IFACE_LIB)]),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("does not `needs: [deploy]`")),
        "got {errs:?}"
    );
}

#[test]
fn referencing_the_output_of_a_matrixed_invoke_is_rejected() {
    let errs = errors_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/deploy.yaml
                with: { region: us-east-1, replicas: "3" }
                matrix: { dimensions: { region: [a, b] } }
              - { id: notify, image: busybox, command: ["${{ outputs.deploy.url }}"], needs: [deploy] }
            "#,
        &libs(&[(".scarab/lib/deploy.yaml", IFACE_LIB)]),
    );
    assert!(
        errs.iter().any(|e| e.contains("matrixed invoke")),
        "got {errs:?}"
    );
}

#[test]
fn a_step_renders_outputs_and_matrix_and_fails_fast() {
    let mut spec = compile("steps: [{ id: notify, image: busybox }]")
        .steps
        .pop()
        .unwrap();
    spec.command = vec!["post".into(), "${{ matrix.region }}".into()];
    spec.env = vec![
        ("TARGET".into(), "${{ matrix.region }}".into()),
        ("URL".into(), r#"${{ outputs["deploy/url"].url }}"#.into()),
    ];
    spec.matrix_values = BTreeMap::from([("region".into(), "us-east-1".into())]);

    let out = launch(
        &spec,
        json!({}),
        json!({ "deploy/url": { "url": "https://svc.example" } }),
    )
    .unwrap();
    assert_eq!(out.command[1], "us-east-1");
    assert_eq!(out.env[0].1, "us-east-1");
    assert_eq!(out.env[1].1, "https://svc.example");

    // Fail-fast: an unbound reference is a hard error, never empty.
    assert!(launch(&spec, json!({}), json!({})).is_err());
}

#[test]
fn an_exposed_output_that_is_not_a_step_is_rejected() {
    let bad_lib = r#"
            interface:
              outputs: [ghost]
            steps:
              - { id: run, image: busybox }
        "#;
    let errs = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/bad.yaml }]",
        &libs(&[(".scarab/lib/bad.yaml", bad_lib)]),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("exposes output `ghost` but has no step `ghost`")),
        "got {errs:?}"
    );
}

#[test]
fn with_on_a_non_invoke_step_is_rejected() {
    let errs = errors_with(
        r#"steps: [{ id: a, image: busybox, with: { x: y } }]"#,
        &BTreeMap::new(),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("only valid on an `invoke` step")),
        "got {errs:?}"
    );
}

#[test]
fn interface_round_trips_on_a_library_pipeline() {
    // A library authored with an interface parses and the interface survives
    // serialization when the pipeline is compiled on its own (as a top-level).
    let ir = compile(
        r#"
            interface: { inputs: [region], outputs: [url] }
            steps: [{ id: url, image: busybox }]
            "#,
    );
    // A bare-string input (ADR-0038 back-compat) becomes a required string
    // param (ADR-0043).
    assert_eq!(ir.interface.inputs.len(), 1);
    assert_eq!(ir.interface.inputs[0].name, "region");
    assert_eq!(ir.interface.inputs[0].r#type, ParamType::String);
    assert!(ir.interface.inputs[0].required);
    assert_eq!(ir.interface.outputs, vec![OutputSpec::named("url")]);
    let back: PipelineIr = serde_json::from_str(&serde_json::to_string(&ir).unwrap()).unwrap();
    assert_eq!(ir, back);
}

// --- typed launch parameters (ADR-0043) -----------------------------------

#[test]
fn bare_string_inputs_deserialize_as_required_string_params() {
    // Back-compat (ADR-0038): `inputs: [region, replicas]` still parses.
    let ir = compile(
        r#"
            interface: { inputs: [region, replicas] }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert_eq!(ir.interface.inputs.len(), 2);
    for p in &ir.interface.inputs {
        assert_eq!(p.r#type, ParamType::String);
        assert!(p.required);
        assert!(p.default.is_none());
    }
}

#[test]
fn a_typed_param_map_compiles_and_survives_round_trip() {
    let ir = compile(
        r#"
            interface:
              inputs:
                - { name: region, type: string }
                - { name: replicas, type: number, required: false, default: 2 }
                - { name: env, type: choice, options: [staging, prod], required: false, default: staging }
                - { name: force, type: boolean, required: false, default: false, description: "skip checks" }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    let by = |n: &str| ir.interface.inputs.iter().find(|p| p.name == n).unwrap();
    assert_eq!(by("replicas").r#type, ParamType::Number);
    assert_eq!(by("env").options.as_ref().unwrap().len(), 2);
    assert_eq!(by("force").r#type, ParamType::Boolean);
    // Round-trips through JSON (serialize emits the map form).
    let back: PipelineIr = serde_json::from_str(&serde_json::to_string(&ir).unwrap()).unwrap();
    assert_eq!(ir, back);
}

#[test]
fn required_param_with_a_default_is_a_compile_error() {
    let errs = errors(
        r#"
            interface: { inputs: [{ name: x, type: string, required: true, default: d }] }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert!(
        errs.iter().any(|e| e.contains("also declares a `default`")),
        "{errs:?}"
    );
}

#[test]
fn optional_param_without_a_default_is_a_compile_error() {
    let errs = errors(
        r#"
            interface: { inputs: [{ name: x, type: string, required: false }] }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert!(
        errs.iter().any(|e| e.contains("must declare a `default`")),
        "{errs:?}"
    );
}

#[test]
fn choice_without_options_is_a_compile_error() {
    let errs = errors(
        r#"
            interface: { inputs: [{ name: x, type: choice }] }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert!(
        errs.iter().any(|e| e.contains("non-empty `options`")),
        "{errs:?}"
    );
}

#[test]
fn duplicate_param_name_is_a_compile_error() {
    let errs = errors(
        r#"
            interface: { inputs: [region, region] }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert!(
        errs.iter().any(|e| e.contains("duplicate parameter")),
        "{errs:?}"
    );
}

#[test]
fn invoke_with_coerces_supplied_values_to_declared_types() {
    // A library declaring a number input; the caller supplies a string that
    // coerces, and it reaches inlined steps stringified (ADR-0043 typed path).
    let lib = r#"
            interface:
              inputs:
                - { name: replicas, type: number }
            steps: [{ id: run, image: busybox }]
        "#;
    let ir = compile_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/x.yaml
                with: { replicas: "3" }
            "#,
        &libs(&[(".scarab/lib/x.yaml", lib)]),
    );
    let run = ir.steps.iter().find(|s| s.id == "deploy/run").unwrap();
    assert!(launch(run, json!({}), json!({}))
        .unwrap()
        .env
        .contains(&("SCARAB_PARAM_REPLICAS".to_string(), "3".to_string())));
}

#[test]
fn invoke_with_rejects_a_value_that_does_not_coerce() {
    let lib = r#"
            interface:
              inputs:
                - { name: replicas, type: number }
            steps: [{ id: run, image: busybox }]
        "#;
    let errs = errors_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/x.yaml
                with: { replicas: "not-a-number" }
            "#,
        &libs(&[(".scarab/lib/x.yaml", lib)]),
    );
    assert!(
        errs.iter().any(|e| e.contains("is not a number")),
        "{errs:?}"
    );
}

#[test]
fn compile_yaml_still_works_without_libraries() {
    // The no-library convenience entrypoint compiles an invoke-free pipeline.
    let ir = compile("steps: [{ id: a, image: busybox }]");
    assert_eq!(ir.steps.len(), 1);
}

#[test]
fn malformed_yaml_is_a_parse_error() {
    match compile_yaml("steps: [ this is : not valid") {
        Err(PipelineError::Parse(_)) => {}
        other => panic!("expected parse error, got {other:?}"),
    }
}
