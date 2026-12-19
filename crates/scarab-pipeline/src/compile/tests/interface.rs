//! Library interfaces and typed parameters.

use super::{compile, compile_with, errors, errors_with, launch, libs, parse_error};
use crate::compile::compile_yaml;
use crate::diagnostic::PipelineError;
use crate::ir::{PipelineIr, IR_VERSION_FILE_PARAMS, IR_VERSION_MATRIX_LISTS};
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

// --- `type: file` inputs (ADR-0096) -----------------------------------------

/// A Pipeline started by `on`, whose interface lists `inputs` (flow-style
/// items) and whose Steps are `steps` (flow-style items).
fn with_inputs(on: &str, inputs: &str, steps: &str) -> String {
    format!("on: {on}\ninterface: {{ inputs: [{inputs}] }}\nsteps: [{steps}]\n")
}

const MANUAL: &str = "{ manual: {} }";
const NOTES: &str = "{ name: notes, type: file, path: notes/release.md }";
const STEP: &str = "{ id: a, image: busybox }";

/// Whether `errs` holds a diagnostic containing `want`.
fn has(errs: &[String], want: &str) -> bool {
    errs.iter().any(|e| e.contains(want))
}

#[test]
fn a_file_input_raises_the_ir_version_to_8_and_nothing_else_does() {
    let ir = compile(&with_inputs(MANUAL, NOTES, STEP));
    assert_eq!(ir.ir_version, IR_VERSION_FILE_PARAMS);
    let notes = &ir.interface.inputs[0];
    assert_eq!(
        (notes.r#type, notes.path.as_deref(), notes.max_size),
        (ParamType::File, Some("notes/release.md"), None)
    );
    // Without a file input the Pipeline keeps the version it had.
    let plain = compile(&with_inputs(MANUAL, "{ name: v, type: string }", STEP));
    assert_eq!(plain.ir_version, compile(STEP_ONLY).ir_version);
    assert!(plain.ir_version < IR_VERSION_FILE_PARAMS);
    // A matrix Step read as a list (7) and a file input: the higher one.
    let lists = "{ id: build, image: alpine, command: [echo], matrix: { dimensions: { arch: [a, b] } } }, \
                 { id: post, image: alpine, command: [echo], needs: [build], env: [[N, \"${{ size(outputs.build) }}\"]] }";
    let v = "{ name: v, type: string }";
    assert_eq!(
        compile(&with_inputs(MANUAL, v, lists)).ir_version,
        IR_VERSION_MATRIX_LISTS
    );
    assert_eq!(
        compile(&with_inputs(MANUAL, NOTES, lists)).ir_version,
        IR_VERSION_FILE_PARAMS
    );
}

const STEP_ONLY: &str = "steps: [{ id: a, image: busybox }]";

#[test]
fn a_file_input_path_must_stay_in_the_workspace_and_out_of_git_and_scarab() {
    let refused: &[(&str, &str)] = &[
        (
            "/a",
            "must be relative to the Workspace root (no leading `/`)",
        ),
        ("", "is empty"),
        ("a//b", "must not contain an empty, `.` or `..` segment"),
        ("a/", "must not contain an empty, `.` or `..` segment"),
        ("./a", "must not contain an empty, `.` or `..` segment"),
        ("a/../b", "must not contain an empty, `.` or `..` segment"),
        (
            "a\0b",
            "must not contain a control, bidi or zero-width character",
        ),
        (
            "a\u{7}b",
            "must not contain a control, bidi or zero-width character",
        ),
        (
            "notes/\u{202E}dm.txt",
            "must not contain a control, bidi or zero-width character",
        ),
        (
            "no\u{200B}tes/x",
            "must not contain a control, bidi or zero-width character",
        ),
        (
            "notes/re\u{00AD}lease.md",
            "must not contain a control, bidi or zero-width character",
        ),
        (
            "notes/x\u{E0041}.md",
            "must not contain a control, bidi or zero-width character",
        ),
        ("notes/*.md", "must not contain `*`"),
        (".git/x", "must not contain a `.git` segment"),
        ("a/.GIT/b", "must not contain a `.git` segment"),
        (".scarab/x", "must not be under `.scarab`"),
        (".SCARAB/x", "must not be under `.scarab`"),
        // The shell rule: a path a Step's command may hold.
        (
            "notes/a b.md",
            "has ` ` in `a b.md`: each part of the path may hold only letters, digits, `.`, \
             `_`, `+` and `-`",
        ),
        (
            "a;b",
            "has `;` in `a;b`: each part of the path may hold only letters, digits, `.`, `_`, \
             `+` and `-`",
        ),
        (
            "$(x)",
            "has `$` in `$(x)`: each part of the path may hold only letters, digits, `.`, `_`, \
             `+` and `-`",
        ),
        (
            "a'b",
            "has `'` in `a'b`: each part of the path may hold only letters, digits, `.`, `_`, \
             `+` and `-`",
        ),
        (
            "-x/y",
            "has a part that starts with `-` (`-x`), which a program reads as an option",
        ),
        (
            "x/-y",
            "has a part that starts with `-` (`-y`), which a program reads as an option",
        ),
    ];
    for (path, why) in refused {
        // JSON quoting is a valid YAML double-quoted scalar, escapes included.
        let quoted = serde_json::to_string(path).unwrap();
        let input = format!("{{ name: notes, type: file, path: {quoted} }}");
        let errs = errors(&with_inputs(MANUAL, &input, STEP));
        let prefix = format!(
            "interface: file input `notes` path `{}` ",
            path.escape_debug()
        );
        assert!(
            errs.iter()
                .any(|e| e.starts_with(&prefix) && e.ends_with(why)),
            "{path:?}: {errs:?}"
        );
    }
    // A name that only starts with `.git` is not source control state; the
    // shell rule's characters all pass.
    for path in [
        ".github/x",
        ".gitignore",
        "a/.gitattributes",
        "notes/release-1.2_final+v.md",
    ] {
        let input = format!("{{ name: notes, type: file, path: {path} }}");
        compile(&with_inputs(MANUAL, &input, STEP));
    }
}

#[test]
fn a_file_input_declaration_is_checked() {
    let refused: &[(&str, &str)] = &[
        (
            "{ name: notes, type: file, path: n, required: false }",
            "interface: file input `notes` must be required (a file input has no default)",
        ),
        (
            "{ name: notes, type: file, path: n, default: x }",
            "interface: file input `notes` cannot have a `default`",
        ),
        (
            "{ name: notes, type: file }",
            "interface: file input `notes` needs a `path:`, where the file lands in the Workspace",
        ),
        (
            "{ name: v, type: string, path: n }",
            "interface: parameter `v` declares `path:`/`max_size:`, which only a `type: file` input takes",
        ),
        (
            "{ name: v, type: number, max_size: 10 }",
            "interface: parameter `v` declares `path:`/`max_size:`, which only a `type: file` input takes",
        ),
        (
            "{ name: notes, type: file, path: n, options: [a] }",
            "interface: file input `notes` cannot have `options`/`validate`",
        ),
        (
            "{ name: notes, type: file, path: n, validate: \"true\" }",
            "interface: file input `notes` cannot have `options`/`validate`",
        ),
        (
            "{ name: notes, type: file, path: n, max_size: 0 }",
            "interface: file input `notes` `max_size` must be between 1 byte and 10 MiB",
        ),
        (
            "{ name: notes, type: file, path: n, max_size: 10485761 }",
            "interface: file input `notes` `max_size` must be between 1 byte and 10 MiB",
        ),
    ];
    for (input, want) in refused {
        let errs = errors(&with_inputs(MANUAL, input, STEP));
        assert!(has(&errs, want), "{input}: {errs:?}");
    }
    for max in ["10485760", "10MiB", "1"] {
        let input = format!("{{ name: notes, type: file, path: n, max_size: {max} }}");
        compile(&with_inputs(MANUAL, &input, STEP));
    }
}

#[test]
fn a_pipeline_with_a_file_input_starts_only_by_hand_or_api() {
    let errs = errors(&with_inputs("{ manual: {}, push: {} }", NOTES, STEP));
    assert!(
        has(
            &errs,
            "trigger `push`: a pipeline with a file input (`notes`) may only start on `manual` or `api`"
        ),
        "{errs:?}"
    );
    assert!(!has(&errs, "trigger `manual`"), "{errs:?}");
    for on in ["{ manual: {}, api: {} }", "{ api: {} }", "{}"] {
        compile(&with_inputs(on, NOTES, STEP));
    }
}

#[test]
fn nothing_written_in_the_pipeline_may_cache_or_publish_the_file() {
    let refused: &[(&str, &str, &str)] = &[
        (
            NOTES,
            "{ id: a, image: busybox, outputs: [./notes] }",
            "step `a`: output `./notes` overlaps file input `notes` (`notes/release.md`)",
        ),
        (
            NOTES,
            "{ id: a, image: busybox, outputs: [notes//] }",
            "step `a`: output `notes//` overlaps file input `notes` (`notes/release.md`)",
        ),
        (
            NOTES,
            "{ id: a, image: busybox, cache: { dirs: [notes], key: [k] } }",
            "step `a`: cache dir `notes` overlaps file input `notes` (`notes/release.md`)",
        ),
        (
            "{ name: a, type: file, path: notes }, { name: b, type: file, path: notes/release.md }",
            STEP,
            "interface: file inputs `a` and `b` overlap at `notes`",
        ),
    ];
    for (inputs, steps, want) in refused {
        let errs = errors(&with_inputs(MANUAL, inputs, steps));
        assert!(has(&errs, want), "{want}: {errs:?}");
    }
    // A sibling folder whose name only starts the same does not overlap.
    compile(&with_inputs(
        MANUAL,
        "{ name: a, type: file, path: notes/a.md }, { name: b, type: file, path: notes2/b.md }",
        "{ id: a, image: busybox, outputs: [notes3], cache: { dirs: [notesx], key: [k] } }",
    ));
    // A library's Steps never get the file: their Cache is their own.
    compile_with(
        &with_inputs(
            MANUAL,
            NOTES,
            "{ id: lib, invoke: file:.scarab/lib/c.yaml }",
        ),
        &libs(&[(
            ".scarab/lib/c.yaml",
            "steps: [{ id: warm, image: busybox, cache: { dirs: [notes], key: [k] } }]",
        )]),
    );
}

#[test]
fn a_library_or_a_plugin_gate_takes_no_file() {
    let errs = errors_with(
        "steps: [{ id: lib, invoke: file:.scarab/lib/f.yaml }]",
        &libs(&[(
            ".scarab/lib/f.yaml",
            "interface: { inputs: [{ name: doc, type: file, path: doc.md }] }\nsteps: [{ id: s, image: busybox }]",
        )]),
    );
    assert!(
        has(
            &errs,
            "input `doc` is `type: file`; a library file input is not supported yet"
        ),
        "{errs:?}"
    );

    let mut d = Vec::new();
    crate::validate_gate_interface(
        &serde_yaml::from_str(
            "inputs: [{ name: doc, type: file, path: doc.md }]\noutputs: [{ name: out, type: file }]",
        )
        .unwrap(),
        "gate",
        &mut d,
    );
    assert!(
        has(
            &d,
            "gate: input `doc` is `type: file`; a plugin gate takes no file"
        ),
        "{d:?}"
    );
    assert!(
        has(
            &d,
            "gate: output `out` is a `file`; an output is a `string`, `boolean` or `number`"
        ),
        "{d:?}"
    );
}

#[test]
fn a_file_input_resolves_to_its_declared_path_and_takes_no_text() {
    let ir = compile(&with_inputs(MANUAL, NOTES, STEP));
    for (supplied, want) in [
        (json!({}), "`notes`: required parameter not supplied"),
        (
            json!({ "notes": "release.md" }),
            "`notes`: a file input takes an uploaded file, not text",
        ),
    ] {
        let supplied: BTreeMap<String, serde_json::Value> =
            serde_json::from_value(supplied).unwrap();
        let err = crate::params::resolve_params(&ir.interface, &supplied).unwrap_err();
        assert!(err.to_string().contains(want), "{err}");
    }
    let supplied: BTreeMap<String, serde_json::Value> =
        serde_json::from_value(json!({ "notes": { "upload": "u1" } })).unwrap();
    let resolved = crate::params::resolve_params(&ir.interface, &supplied).unwrap();
    assert_eq!(resolved["notes"], json!("notes/release.md"));
}

/// The text view: each declared file input's stored object reads as its
/// path, other values and undeclared keys pass through.
/// Kills: a text view keyed on the value's shape rather than the
/// declaration, or one that drops other params.
#[test]
fn the_text_view_gives_each_file_input_its_path() {
    let ir = compile(&with_inputs(
        MANUAL,
        &format!("{NOTES}, {{ name: v, type: string }}"),
        STEP,
    ));
    let stored: BTreeMap<String, serde_json::Value> = serde_json::from_value(json!({
        "notes": { "filename": "x.md", "size": 1, "sha256": "ab" },
        "v": "kept"
    }))
    .unwrap();
    let text = crate::params::text_view(&ir.interface.inputs, &stored);
    assert_eq!(text["notes"], json!("notes/release.md"));
    assert_eq!(text["v"], json!("kept"));
    assert_eq!(text.len(), 2);
}

/// A Pipeline declares at most 8 file inputs, the length of the list a
/// `run.create` Policy reads.
/// Kills: a Pipeline whose Runs no Policy could check.
#[test]
fn a_pipeline_declares_at_most_eight_file_inputs() {
    let inputs = |n: usize| {
        (0..n)
            .map(|i| format!("{{ name: f{i}, type: file, path: f{i}.md }}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    compile(&with_inputs(MANUAL, &inputs(8), STEP));
    let errs = errors(&with_inputs(MANUAL, &inputs(9), STEP));
    assert!(
        has(
            &errs,
            "interface: 9 file inputs, more than the 8 a Pipeline may declare"
        ),
        "{errs:?}"
    );
}

#[test]
fn an_interface_stored_before_file_inputs_reads_and_writes_as_it_did() {
    // Byte for byte: no `path` or `max_size` key is added on the way back.
    let stored = r#"{"inputs":[{"name":"env","type":"choice","required":false,"default":"a","options":["a","b"],"validate":"value != ''","description":"d"},{"name":"v","type":"string","required":true}],"outputs":["url"]}"#;
    let iface: crate::Interface = serde_json::from_str(stored).unwrap();
    assert!(iface
        .inputs
        .iter()
        .all(|p| p.path.is_none() && p.max_size.is_none()));
    assert_eq!(serde_json::to_string(&iface).unwrap(), stored);
    // A whole compiled IR without a file input round-trips with no new key.
    let ir = compile(&with_inputs(MANUAL, "{ name: v, type: string }", STEP));
    let text = serde_json::to_string(&ir).unwrap();
    assert!(
        !text.contains("\"path\"") && !text.contains("\"max_size\""),
        "{text}"
    );
    let back: PipelineIr = serde_json::from_str(&text).unwrap();
    assert_eq!(serde_json::to_string(&back).unwrap(), text);
}

#[test]
fn max_size_is_bytes_or_binary_units() {
    for (written, bytes) in [
        ("5MiB", 5 * 1024 * 1024),
        ("5242880", 5_242_880),
        ("512KiB", 512 * 1024),
        ("7B", 7),
    ] {
        let input = format!("{{ name: notes, type: file, path: n, max_size: {written} }}");
        let ir = compile(&with_inputs(MANUAL, &input, STEP));
        assert_eq!(ir.interface.inputs[0].max_size, Some(bytes), "{written}");
        // Stored as the number of bytes.
        let json = serde_json::to_value(&ir.interface).unwrap();
        assert_eq!(json["inputs"][0]["max_size"], json!(bytes), "{written}");
    }
    for written in ["5MB", "99999999999999MiB", "MiB", "-1"] {
        let input = format!("{{ name: notes, type: file, path: n, max_size: \"{written}\" }}");
        let msg = parse_error(&with_inputs(MANUAL, &input, STEP));
        assert!(msg.contains("is not a size"), "{written}: {msg}");
    }
}
