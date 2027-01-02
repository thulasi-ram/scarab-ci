//! Library interfaces and typed parameters.

use crate::compile::tests::{
    compile, compile_with, errors, errors_with, installed, launch, libs, parse_error,
};
use crate::compile::{check_installed_library, compile_yaml};
use crate::diagnostic::PipelineError;
use crate::ir::{PipelineIr, IR_VERSION_FILE_PARAMS, IR_VERSION_MATRIX_LISTS};
use crate::params::{OutputSpec, ParamType};
use crate::scope::{file_placements, FilePlacement};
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
    // The YAML reader refuses a NUL in any string, before the path is looked at.
    let input = r#"{ name: notes, type: file, path: "a\0b" }"#;
    let refused = parse_error(&with_inputs(MANUAL, input, STEP));
    assert!(refused.contains("NUL"), "{refused}");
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
    // A library Step that binds no file gets none: its Cache is its own.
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

// --- library file inputs (ADR 0096 §4) ------------------------------------

/// A library with one file input `doc` at `path`, whose Step reads it.
fn doc_library(path: &str, extra: &str) -> String {
    format!(
        "interface: {{ inputs: [{{ name: doc, type: file, path: {path}{extra} }}] }}\n\
         steps: [{{ id: s, image: busybox, command: [cat, \"${{{{ inputs.doc }}}}\"] }}]\n"
    )
}

/// A Pipeline with the file input `notes` and the text input `version`,
/// invoking `.scarab/lib/doc.yaml` with `with.doc` set to `doc` (JSON-quoted).
fn invoking_doc(doc: &str, step_extra: &str) -> String {
    let doc = serde_json::to_string(doc).unwrap();
    with_inputs(
        MANUAL,
        &format!("{NOTES}, {{ name: version, type: string }}"),
        &format!(
            "{{ id: lib, invoke: file:.scarab/lib/doc.yaml, with: {{ doc: {doc} }}{step_extra} }}"
        ),
    )
}

/// A library file input binds only one of the caller's file inputs, by
/// name: never a literal, a digest, built text, a matrix value, a Step's
/// results or a text input.
/// Kills: `bind_file` letting a template that renders a path through (the
/// library Step would run on whatever is in the Workspace, with no root),
/// or treating a text input as a file.
#[test]
fn a_library_file_input_binds_only_a_file_input() {
    let not_a_file = "step `lib`: `with.doc`: `doc` is a file input; bind it to one of your \
                      file inputs as `${{ inputs.<name> }}`; a literal, a digest, an \
                      expression or a `matrix` value is not a file";
    let lib = libs(&[(
        ".scarab/lib/doc.yaml",
        doc_library("docs/in.md", "").as_str(),
    )]);
    let cases: &[(&str, &str, &str)] = &[
        ("notes.md", "", not_a_file),
        (
            "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "",
            not_a_file,
        ),
        ("${{ inputs.notes }}-x", "", not_a_file),
        (
            "${{ matrix.f }}",
            ", matrix: { dimensions: { f: [a] } }",
            not_a_file,
        ),
        ("${{ outputs.a.b }}", "", not_a_file),
        (
            "${{ inputs.version }}",
            "",
            "step `lib`: `with.doc`: `inputs.version` is a `string` input, not a file input",
        ),
        (
            "${{ inputs.nope }}",
            "",
            "step `lib`: `with.doc`: `inputs.nope` is not an input of this pipeline",
        ),
    ];
    for (doc, extra, want) in cases {
        let errs = errors_with(&invoking_doc(doc, extra), &lib);
        assert!(has(&errs, want), "{doc}: {errs:?}");
    }

    // A library passing its own text input on to an inner file input.
    let nested = libs(&[
        (
            ".scarab/lib/outer.yaml",
            "interface: { inputs: [s] }\n\
             steps: [{ id: in, invoke: file:.scarab/lib/doc.yaml, with: { doc: \"${{ inputs.s }}\" } }]\n",
        ),
        (".scarab/lib/doc.yaml", doc_library("docs/in.md", "").as_str()),
    ]);
    let errs = errors_with(
        &with_inputs(
            MANUAL,
            NOTES,
            "{ id: lib, invoke: file:.scarab/lib/outer.yaml, with: { s: hi } }",
        ),
        &nested,
    );
    assert!(
        has(
            &errs,
            "library `.scarab/lib/outer.yaml`, step `in`: `with.doc`: `inputs.s` is not a file \
             input of library `.scarab/lib/outer.yaml`"
        ),
        "{errs:?}"
    );

    // Bound to the file input, it compiles to the Run's input at the
    // library's path.
    let ir = compile_with(&invoking_doc("${{ inputs.notes }}", ""), &lib);
    let s = ir.steps.iter().find(|s| s.id == "lib/s").unwrap();
    assert_eq!(
        file_placements(s.scope.as_ref(), &ir.interface.inputs),
        [FilePlacement::new("notes", "docs/in.md", None)]
    );
}

/// Every placement names the Run's file input, through nested invokes,
/// a library invoked twice with different inputs, and a matrix.
/// Kills: a lookup keyed by library that gives the second invocation the
/// first one's input; nested binding stopping at the outer library; a
/// matrix leg that drops the binding; a placement no Step receives (a
/// wasted drain) or one missing (a Config failure at launch).
#[test]
fn every_placement_resolves_to_the_runs_input_through_nested_and_repeated_invokes() {
    let lib = libs(&[
        (
            ".scarab/lib/a.yaml",
            "interface: { inputs: [{ name: doc, type: file, path: a/doc.md }] }\n\
             steps:\n\
             \x20 - { id: s, image: busybox, command: [cat, \"${{ inputs.doc }}\"] }\n\
             \x20 - { id: inner, invoke: file:.scarab/lib/b.yaml, with: { x: \"${{ inputs.doc }}\" } }\n",
        ),
        (
            ".scarab/lib/b.yaml",
            "interface: { inputs: [{ name: x, type: file, path: b/x.md }] }\n\
             steps: [{ id: t, image: busybox, command: [cat, \"${{ inputs.x }}\"] }]\n",
        ),
    ]);
    let ir = compile_with(
        &with_inputs(
            MANUAL,
            &format!("{NOTES}, {{ name: data, type: file, path: data/set.csv }}"),
            "{ id: one, invoke: file:.scarab/lib/a.yaml, with: { doc: \"${{ inputs.notes }}\" } }, \
             { id: two, invoke: file:.scarab/lib/a.yaml, with: { doc: \"${{ inputs.data }}\" } }, \
             { id: legs, invoke: file:.scarab/lib/a.yaml, matrix: { dimensions: { k: [\"1\", \"2\"] } }, \
               with: { doc: \"${{ inputs.notes }}\" } }, \
             { id: p, image: busybox }",
        ),
        &lib,
    );
    assert_eq!(ir.ir_version, IR_VERSION_FILE_PARAMS);
    let at = |input: &str, path: &str| FilePlacement::new(input, path, None);
    assert_eq!(
        ir.file_placements(),
        [
            at("data", "a/doc.md"),
            at("notes", "a/doc.md"),
            at("data", "b/x.md"),
            at("notes", "b/x.md"),
            at("data", "data/set.csv"),
            at("notes", "notes/release.md"),
        ]
    );
    let of = |id: &str| {
        let s = ir.steps.iter().find(|s| s.id == id).unwrap();
        file_placements(s.scope.as_ref(), &ir.interface.inputs)
    };
    assert_eq!(of("one/s"), [at("notes", "a/doc.md")]);
    assert_eq!(of("one/inner/t"), [at("notes", "b/x.md")]);
    assert_eq!(of("two/s"), [at("data", "a/doc.md")]);
    assert_eq!(of("two/inner/t"), [at("data", "b/x.md")]);
    assert_eq!(
        of("p"),
        [at("data", "data/set.csv"), at("notes", "notes/release.md")]
    );
    let legs: Vec<&crate::StepSpec> = ir
        .steps
        .iter()
        .filter(|s| s.id.starts_with("legs"))
        .collect();
    assert_eq!(
        legs.len(),
        4,
        "{:?}",
        ir.steps.iter().map(|s| &s.id).collect::<Vec<_>>()
    );
    for s in legs {
        let want = if s.id.contains("inner") {
            at("notes", "b/x.md")
        } else {
            at("notes", "a/doc.md")
        };
        assert_eq!(
            file_placements(s.scope.as_ref(), &ir.interface.inputs),
            [want],
            "{}",
            s.id
        );
    }
}

/// A library file input is declared as the Pipeline's is: the path rule,
/// the shell rule, no overlap among its own paths, and its Steps' Cache and
/// `outputs:` clear of the file. A plugin gate still takes no file.
/// Kills: a library path that skips the path or shell rule; the overlap
/// check still keeping to Steps written in the Pipeline file.
#[test]
fn a_library_file_input_is_declared_as_a_pipelines_is() {
    let bound = |lib: &str, doc: bool| {
        let with = if doc {
            ", with: { doc: \"${{ inputs.notes }}\" }"
        } else {
            ""
        };
        errors_with(
            &with_inputs(
                MANUAL,
                NOTES,
                &format!("{{ id: lib, invoke: file:.scarab/lib/f.yaml{with} }}"),
            ),
            &libs(&[(".scarab/lib/f.yaml", lib)]),
        )
    };
    let shell = "each part of the path may hold only letters, digits, `.`, `_`, `+` and `-`";
    for (path, why) in [
        ("$(id).md", shell),
        ("a;b.md", shell),
        ("a`b", shell),
        ("../x", "must not contain an empty, `.` or `..` segment"),
    ] {
        let quoted = serde_json::to_string(path).unwrap();
        let errs = bound(&doc_library(&quoted, ""), true);
        let prefix = format!(
            "library `.scarab/lib/f.yaml`: file input `doc` path `{}` ",
            path.escape_debug()
        );
        assert!(
            errs.iter()
                .any(|e| e.starts_with(&prefix) && e.contains(why)),
            "{path:?}: {errs:?}"
        );
    }
    let cases: &[(String, &str)] = &[
        (
            "interface: { inputs: [{ name: doc, type: file, path: d }, { name: e, type: file, path: d/x }] }\n\
             steps: [{ id: s, image: busybox }]\n"
                .to_string(),
            "library `.scarab/lib/f.yaml`: file inputs `doc` and `e` overlap at `d`",
        ),
        (
            "interface: { inputs: [{ name: doc, type: file, path: docs/in.md }] }\n\
             steps: [{ id: s, image: busybox, outputs: [docs] }]\n"
                .to_string(),
            "step `lib/s`: output `docs` overlaps file input `doc` (`docs/in.md`)",
        ),
        (
            "interface: { inputs: [{ name: doc, type: file, path: docs/in.md }] }\n\
             steps: [{ id: s, image: busybox, cache: { dirs: [docs], key: [k] } }]\n"
                .to_string(),
            "step `lib/s`: cache dir `docs` overlaps file input `doc` (`docs/in.md`)",
        ),
        (
            "interface: { inputs: [{ name: v, type: string, path: n }] }\n\
             steps: [{ id: s, image: busybox }]\n"
                .to_string(),
            "library `.scarab/lib/f.yaml`: parameter `v` declares `path:`/`max_size:`, which \
             only a `type: file` input takes",
        ),
    ];
    for (lib, want) in cases {
        let doc = lib.contains("name: doc");
        let errs = bound(lib, doc);
        assert!(has(&errs, want), "{want}: {errs:?}");
    }

    let mut d = Vec::new();
    crate::validate_gate_interface(
        &scarab_yaml::from_str(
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

/// A Run stores its files at no more than 16 places; each library file
/// input adds one.
/// Kills: an off-by-one cap, or one that counts declared inputs instead of
/// placements.
#[test]
fn a_run_stores_at_most_16_placements() {
    let pipeline = |n: usize| {
        let inputs: Vec<String> = (0..n)
            .map(|i| format!("{{ name: f{i}, type: file, path: l/f{i}.md }}"))
            .collect();
        let with: Vec<String> = (0..n)
            .map(|i| format!("f{i}: \"${{{{ inputs.notes }}}}\""))
            .collect();
        let lib = format!(
            "interface: {{ inputs: [{}] }}\nsteps: [{{ id: s, image: busybox }}]\n",
            inputs.join(", ")
        );
        (
            with_inputs(
                MANUAL,
                NOTES,
                &format!(
                    "{{ id: lib, invoke: file:.scarab/lib/m.yaml, with: {{ {} }} }}",
                    with.join(", ")
                ),
            ),
            libs(&[(".scarab/lib/m.yaml", lib.as_str())]),
        )
    };
    // The Pipeline's own path and 15 library paths.
    let (yaml, lib) = pipeline(15);
    assert_eq!(compile_with(&yaml, &lib).file_placements().len(), 16);
    let (yaml, lib) = pipeline(16);
    let errs = errors_with(&yaml, &lib);
    assert!(
        has(
            &errs,
            "interface: file inputs land at 17 paths, more than the 16 a Run stores; each \
             library file input adds its path"
        ),
        "{errs:?}"
    );
}

/// A library input's own `max_size` holds: the Run input it is bound to
/// must not allow more, at any level of nesting.
/// Kills: a library that declares 4 bytes receiving 10 MiB, because the
/// dispatch checks only the Run input's limit.
#[test]
fn a_library_max_size_is_enforced() {
    let outer = "interface: { inputs: [{ name: doc, type: file, path: a/doc.md, max_size: 4 }] }\n\
                 steps:\n\
                 \x20 - { id: s, image: busybox }\n\
                 \x20 - { id: inner, invoke: file:.scarab/lib/b.yaml, with: { x: \"${{ inputs.doc }}\" } }\n";
    let inner = "interface: { inputs: [{ name: x, type: file, path: b/x.md }] }\n\
                 steps: [{ id: t, image: busybox }]\n";
    let lib = libs(&[(".scarab/lib/a.yaml", outer), (".scarab/lib/b.yaml", inner)]);
    let pipeline = |notes_max: &str| {
        with_inputs(
            MANUAL,
            &format!("{{ name: notes, type: file, path: notes/release.md{notes_max} }}"),
            "{ id: lib, invoke: file:.scarab/lib/a.yaml, with: { doc: \"${{ inputs.notes }}\" } }",
        )
    };
    let errs = errors_with(&pipeline(""), &lib);
    assert!(
        has(
            &errs,
            "step `lib/s`: library input `doc` takes at most 4 bytes, and file input `notes` \
             allows 10485760 bytes; set `max_size` of `notes` to at most 4 bytes"
        ),
        "{errs:?}"
    );
    let errs = errors_with(&pipeline(", max_size: 5"), &lib);
    assert!(
        has(
            &errs,
            "step `lib/inner/t`: library input `x` takes at most 4 bytes, and file input \
             `notes` allows 5 bytes; set `max_size` of `notes` to at most 4 bytes"
        ),
        "{errs:?}"
    );
    let ir = compile_with(&pipeline(", max_size: 4"), &lib);
    assert!(ir
        .file_placements()
        .iter()
        .filter(|p| p.path() != "notes/release.md")
        .all(|p| p.max_size() == Some(4)));
}

/// Two libraries whose file inputs share a name but not a limit, bound to
/// one Run input, each report their own limit.
/// Kills: a check that reports once per library input name, so the second
/// library's smaller limit goes unreported.
#[test]
fn each_library_limit_is_reported() {
    let lib = |max: u64| {
        format!(
            "interface: {{ inputs: [{{ name: doc, type: file, path: d{max}/doc.md, max_size: {max} }}] }}\n\
             steps: [{{ id: s, image: busybox }}]\n"
        )
    };
    let (five, three) = (lib(5), lib(3));
    let errs = errors_with(
        &with_inputs(
            MANUAL,
            "{ name: notes, type: file, path: notes/release.md, max_size: 10 }",
            "{ id: a, invoke: file:.scarab/lib/a.yaml, with: { doc: \"${{ inputs.notes }}\" } }, \
             { id: b, invoke: file:.scarab/lib/b.yaml, with: { doc: \"${{ inputs.notes }}\" } }",
        ),
        &libs(&[
            (".scarab/lib/a.yaml", five.as_str()),
            (".scarab/lib/b.yaml", three.as_str()),
        ]),
    );
    for (step, limit) in [("a/s", 5), ("b/s", 3)] {
        assert!(
            has(
                &errs,
                &format!(
                    "step `{step}`: library input `doc` takes at most {limit} bytes, and file \
                     input `notes` allows 10 bytes; set `max_size` of `notes` to at most {limit} \
                     bytes"
                )
            ),
            "{errs:?}"
        );
    }
}

/// An installed library with a file input passes the install check, alone
/// and when it binds its file input to an inner installed library.
/// Kills: the check's own wrapper declaring every input as `string`, which
/// refuses every library with a file input.
#[test]
fn an_installed_library_with_a_file_input_passes_the_install_check() {
    let inner = format!(
        "kind: library\n{}",
        doc_library("docs/in.md", ", max_size: 4")
    );
    check_installed_library("acme/doc", &inner, &BTreeMap::new())
        .unwrap_or_else(|e| panic!("{e:?}"));
    let outer = "kind: library\n\
                 interface: { inputs: [{ name: doc, type: file, path: o/doc.md }] }\n\
                 steps: [{ id: in, invoke: \"lib:acme/doc\", with: { doc: \"${{ inputs.doc }}\" } }]\n";
    check_installed_library(
        "acme/outer",
        outer,
        &installed(&[(
            "acme/doc",
            "github.com/acme/libs//doc.yaml@0",
            inner.as_str(),
        )]),
    )
    .unwrap_or_else(|e| panic!("{e:?}"));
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
