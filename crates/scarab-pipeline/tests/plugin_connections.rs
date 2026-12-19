//! The `invoke:` map and a plugin gate's `connections:` (ADR 0097 §2): the
//! short and map forms compile alike, a connection is a name or exactly one
//! `inputs` read known when the Run is created, every misuse is refused at
//! compile with its text, and only a gate that names a connection raises
//! the IR version.

use std::collections::{BTreeMap, BTreeSet};

use scarab_pipeline::{
    compile_with_libraries, decide_plugin_connections, invoke_refs, unresolved_plugin_gate_stubs,
    Binding, ConnectionChoice, Interface, Libraries, ParamSpec, PipelineError, PipelineIr,
    PluginGateDef, PluginGateSpec, ScopeInputs, IR_VERSION_FILE_PARAMS,
    IR_VERSION_PLUGIN_CONNECTIONS, IR_VERSION_SCOPED,
};
use serde_json::json;

const LIB_PATH: &str = ".scarab/lib/deploy.yaml";

fn param(name: &str) -> ParamSpec {
    serde_json::from_value(json!({ "name": name, "type": "string" })).unwrap()
}

/// A gate whose manifest declares the connection slots `slots`.
fn gate(slots: &[&str]) -> PluginGateDef {
    PluginGateDef {
        interface: Interface {
            inputs: vec![param("app"), param("image")],
            outputs: vec![],
        },
        manifest_sha256: "a".repeat(64),
        connection_slots: Some(slots.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>()),
    }
}

/// `argocd-prod/wait-live` declares the slot `argocd`; `bare/wait` declares
/// none. `LIB_PATH` holds `lib`, when given.
fn libraries(lib: Option<&str>) -> Libraries {
    Libraries {
        plugin_gates: BTreeMap::from([
            ("argocd-prod/wait-live".to_string(), gate(&["argocd"])),
            ("bare/wait".to_string(), gate(&[])),
        ]),
        files: lib
            .map(|src| BTreeMap::from([(LIB_PATH.to_string(), src.to_string())]))
            .unwrap_or_default(),
        ..Default::default()
    }
}

fn compile(yaml: &str) -> Result<PipelineIr, PipelineError> {
    compile_with_libraries(yaml, &libraries(None))
}

fn errors_with(yaml: &str, libs: &Libraries) -> Vec<String> {
    match compile_with_libraries(yaml, libs) {
        Err(PipelineError::Validation(d)) => d,
        other => panic!("expected validation errors, got {other:?}"),
    }
}

/// A Pipeline whose one plugin gate is invoked as `invoke`.
fn pipeline(invoke: &str) -> String {
    format!(
        "interface: {{ inputs: [{{ name: argo, type: string }}] }}\n\
         steps:\n  \
           - {{ id: bump, image: alpine, results: [image] }}\n  \
           - id: live\n    \
             needs: [bump]\n    \
             invoke: {invoke}\n    \
             with: {{ app: payments-api, image: x }}\n    \
             gate: {{ expires_after: 1800 }}\n"
    )
}

fn plugin_gate<'a>(ir: &'a PipelineIr, id: &str) -> &'a PluginGateSpec {
    ir.steps
        .iter()
        .find(|s| s.id == id)
        .and_then(|s| s.plugin_gate.as_ref())
        .unwrap_or_else(|| panic!("no plugin gate `{id}`"))
}

// ---- 22: the forms that compile, and the IR version ----

#[test]
fn the_short_and_map_forms_compile_to_the_same_ir_bytes() {
    let short = compile(&pipeline("plugin:argocd-prod/wait-live")).unwrap();
    let map = compile(&pipeline("{ plugin: argocd-prod/wait-live }")).unwrap();
    let empty = compile(&pipeline(
        "{ plugin: argocd-prod/wait-live, connections: {} }",
    ))
    .unwrap();
    let bytes = serde_json::to_vec(&short).unwrap();
    assert_eq!(bytes, serde_json::to_vec(&map).unwrap());
    assert_eq!(
        bytes,
        serde_json::to_vec(&empty).unwrap(),
        "`connections: {{}}` compiles as if absent"
    );
}

#[test]
fn a_pipeline_that_names_no_connection_keeps_its_ir_version_and_gate() {
    let ir = compile(&pipeline("plugin:argocd-prod/wait-live")).unwrap();
    assert_eq!(ir.ir_version, IR_VERSION_SCOPED);
    assert!(ir.ir_version <= IR_VERSION_FILE_PARAMS);
    // The stored gate holds exactly the fields it held before connections.
    let stored = serde_json::to_value(plugin_gate(&ir, "live")).unwrap();
    let keys: BTreeSet<&str> = stored
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, BTreeSet::from(["gate", "installation"]), "{stored}");
}

#[test]
fn a_literal_connection_compiles_into_the_gate_at_ir_9() {
    let ir = compile(&pipeline(
        "{ plugin: argocd-prod/wait-live, connections: { argocd: qa } }",
    ))
    .unwrap();
    assert_eq!(ir.ir_version, IR_VERSION_PLUGIN_CONNECTIONS);
    let pg = plugin_gate(&ir, "live");
    assert_eq!(
        pg.connections,
        BTreeMap::from([("argocd".to_string(), ConnectionChoice::Name("qa".into()))])
    );
    assert_eq!(
        serde_json::to_value(pg).unwrap()["connections"],
        json!({ "argocd": "qa" }),
        "stored as the plain string"
    );
}

#[test]
fn a_launch_parameter_chooses_the_connection_at_ir_9() {
    let ir = compile(&pipeline(
        "{ plugin: argocd-prod/wait-live, connections: { argocd: \"${{ inputs.argo }}\" } }",
    ))
    .unwrap();
    assert_eq!(ir.ir_version, IR_VERSION_PLUGIN_CONNECTIONS);
    let choice = &plugin_gate(&ir, "live").connections["argocd"];
    assert_eq!(
        choice,
        &ConnectionChoice::Input("${{ inputs.argo }}".into())
    );
    assert_eq!(choice.input_name().as_deref(), Some("argo"));
}

const LIBRARY: &str = r#"
kind: library
interface: { inputs: [{ name: argo, type: string }] }
steps:
  - id: live
    invoke: { plugin: argocd-prod/wait-live, connections: { argocd: "${{ inputs.argo }}" } }
    with: { app: web, image: x }
    gate: { expires_after: 60 }
"#;

#[test]
fn a_library_input_chooses_the_connection_at_ir_9() {
    let ir = compile_with_libraries(
        "steps: [{ id: d, invoke: file:.scarab/lib/deploy.yaml, with: { argo: qa } }]",
        &libraries(Some(LIBRARY)),
    )
    .unwrap();
    assert_eq!(ir.ir_version, IR_VERSION_PLUGIN_CONNECTIONS);
    assert_eq!(
        plugin_gate(&ir, "d/live").connections["argocd"],
        ConnectionChoice::Input("${{ inputs.argo }}".into())
    );
}

#[test]
fn every_leg_of_a_matrixed_plugin_invoke_gets_the_same_connections() {
    let yaml = r#"
steps:
  - id: live
    invoke: { plugin: argocd-prod/wait-live, connections: { argocd: qa } }
    matrix: { dimensions: { app: [api, web] } }
    with: { app: "${{ matrix.app }}", image: x }
    gate: { expires_after: 60 }
"#;
    let ir = compile(yaml).unwrap();
    let legs: Vec<&PluginGateSpec> = ir
        .steps
        .iter()
        .filter_map(|s| s.plugin_gate.as_ref())
        .collect();
    assert_eq!(legs.len(), 2);
    for leg in legs {
        assert_eq!(
            leg.connections,
            BTreeMap::from([("argocd".to_string(), ConnectionChoice::Name("qa".into()))])
        );
    }
    assert_eq!(ir.ir_version, IR_VERSION_PLUGIN_CONNECTIONS);
}

// ---- 23: every refusal, by its text ----

#[test]
fn each_misuse_of_the_invoke_map_is_refused_with_its_text() {
    let cases: Vec<(&str, String)> = vec![
        (
            "{ plugin: argocd-prod/wait-live, lib: acme::deploy }",
            "step `live`: `invoke:` names `plugin:` and `lib:`; name one of `plugin:`, `lib:` or \
             `file:`"
                .into(),
        ),
        (
            "{ connections: { argocd: qa } }",
            "step `live`: `invoke:` names no target; name one of `plugin:`, `lib:` or `file:`"
                .into(),
        ),
        (
            "{ plugin: argocd-prod/wait-live, target: x }",
            "step `live`: `invoke:` has an unknown key `target`; it takes one of `plugin:`, \
             `lib:` or `file:`, and `connections:` beside `plugin:`"
                .into(),
        ),
        (
            "{ lib: acme::deploy, connections: { argocd: qa } }",
            "step `live`: `connections:` is allowed only beside `plugin:`".into(),
        ),
        (
            "{ file: .scarab/lib/deploy.yaml, connections: { argocd: qa } }",
            "step `live`: `connections:` is allowed only beside `plugin:`".into(),
        ),
        (
            "{ plugin: argocd-prod/wait-live, connections: { argo: qa } }",
            "step `live`: plugin `argocd-prod` declares no connection slot `argo`; it declares \
             `argocd`"
                .into(),
        ),
        (
            "{ plugin: bare/wait, connections: { argocd: qa } }",
            "step `live`: plugin `bare` declares no connection slot `argocd`; it declares none"
                .into(),
        ),
        (
            "{ plugin: argocd-prod/wait-live, connections: { argocd: \"${{ inputs.argo }}-eu\" } }",
            "step `live`: `connections.argocd` must be a connection name or exactly \
             `${{ inputs.<name> }}`, not `${{ inputs.argo }}-eu`"
                .into(),
        ),
        (
            "{ plugin: argocd-prod/wait-live, connections: { argocd: \"${{ inputs.other }}\" } }",
            "step `live`: `connections.argocd` reads `inputs.other`, which the Pipeline does not \
             declare in `interface.inputs`"
                .into(),
        ),
    ];
    for (invoke, want) in cases {
        let errs = errors_with(&pipeline(invoke), &libraries(None));
        assert!(errs.contains(&want), "{invoke}:\nwant {want}\ngot {errs:?}");
    }
}

#[test]
fn a_boolean_input_cannot_choose_a_connection() {
    let yaml = pipeline(
        "{ plugin: argocd-prod/wait-live, connections: { argocd: \"${{ inputs.argo }}\" } }",
    )
    .replace("type: string", "type: boolean");
    let errs = errors_with(&yaml, &libraries(None));
    let want = "step `live`: `connections.argocd` reads `inputs.argo`, which is a `boolean`; a \
                connection name comes only from a `string` or `choice` input";
    assert!(errs.iter().any(|e| e == want), "{errs:?}");
}

#[test]
fn an_undeclared_library_input_cannot_choose_a_connection() {
    let lib = LIBRARY.replace("name: argo", "name: app");
    let errs = errors_with(
        "steps: [{ id: d, invoke: file:.scarab/lib/deploy.yaml, with: { app: qa } }]",
        &libraries(Some(&lib)),
    );
    let want = "library `.scarab/lib/deploy.yaml`, step `live`: `connections.argocd` reads \
                `inputs.argo`, which the library does not declare in `interface.inputs`";
    assert!(errs.iter().any(|e| e == want), "{errs:?}");
}

/// A library input its caller binds to a Step's output has no value when
/// the Run is created, which is when the connection is decided.
#[test]
fn a_library_input_bound_to_outputs_cannot_choose_a_connection() {
    let yaml = r#"
steps:
  - { id: bump, image: alpine, results: [env] }
  - { id: d, needs: [bump], invoke: file:.scarab/lib/deploy.yaml, with: { argo: "${{ outputs.bump.env }}" } }
"#;
    let errs = errors_with(yaml, &libraries(Some(LIBRARY)));
    let want = "library `.scarab/lib/deploy.yaml`, step `live`: `connections.argocd` reads \
                `inputs.argo`: a connection is decided when the Run is created; `inputs.argo` \
                has no value until a step launches";
    assert!(errs.iter().any(|e| e == want), "{errs:?}");
}

/// [S] A connection name is never taken from a secret, the server's
/// environment, a matrix coordinate, a Step's output or the event: only a
/// literal or exactly one `inputs` read.
#[test]
fn a_connection_reads_no_secret_env_matrix_output_or_event() {
    for read in [
        "secrets.TOKEN",
        "env.HOME",
        "matrix.app",
        "outputs.bump.image",
        "event.ref",
    ] {
        let invoke = format!(
            "{{ plugin: argocd-prod/wait-live, connections: {{ argocd: \"${{{{ {read} }}}}\" }} }}"
        );
        let errs = errors_with(&pipeline(&invoke), &libraries(None));
        let want = format!(
            "step `live`: `connections.argocd` must be a connection name or exactly \
             `${{{{ inputs.<name> }}}}`, not `${{{{ {read} }}}}`"
        );
        assert!(errs.contains(&want), "{read}: {errs:?}");
    }
}

// ---- 24: choice inputs, the offline stand-in, invoke_refs ----

#[test]
fn a_choice_input_whose_options_are_all_names_chooses_a_connection() {
    let yaml = pipeline(
        "{ plugin: argocd-prod/wait-live, connections: { argocd: \"${{ inputs.argo }}\" } }",
    )
    .replace("type: string", "type: choice, options: [qa, prod-eu]");
    let ir = compile(&yaml).unwrap();
    assert_eq!(ir.ir_version, IR_VERSION_PLUGIN_CONNECTIONS);
    assert_eq!(
        plugin_gate(&ir, "live").connections["argocd"],
        ConnectionChoice::Input("${{ inputs.argo }}".into())
    );
}

#[test]
fn a_choice_input_with_an_option_that_is_not_a_name_is_refused() {
    let yaml = pipeline(
        "{ plugin: argocd-prod/wait-live, connections: { argocd: \"${{ inputs.argo }}\" } }",
    )
    .replace("type: string", "type: choice, options: [qa, Prod_EU]");
    let errs = errors_with(&yaml, &libraries(None));
    let want = "step `live`: `connections.argocd` reads `inputs.argo`, whose option `Prod_EU` is \
                not a connection name: lowercase letters, digits and `-`, at most 63 characters, \
                starting and ending with a letter or digit";
    assert!(errs.iter().any(|e| e == want), "{errs:?}");
}

/// `scarab validate` offline compiles against stand-ins, which know no
/// manifest: any slot is accepted, and the value is still checked.
#[test]
fn the_offline_stand_in_accepts_any_slot() {
    let yaml = pipeline(
        "{ plugin: argocd-prod/wait-live, connections: { anything: qa, other: \"${{ inputs.argo }}\" } }",
    );
    let stubs = unresolved_plugin_gate_stubs([yaml.as_str()]);
    assert_eq!(stubs["argocd-prod/wait-live"].connection_slots, None);
    let libs = Libraries {
        plugin_gates: stubs,
        ..Default::default()
    };
    let ir = compile_with_libraries(&yaml, &libs).unwrap();
    let keys: Vec<&str> = plugin_gate(&ir, "live")
        .connections
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["anything", "other"]);

    let bad = yaml.replace("anything: qa", "anything: Qa");
    let errs = errors_with(&bad, &libs);
    assert!(
        errs.iter()
            .any(|e| e.contains("`connections.anything` must be a connection name")),
        "{errs:?}"
    );
}

#[test]
fn invoke_refs_lists_a_file_target_written_as_a_map() {
    let yaml = "steps:\n  - { id: a, invoke: { file: .scarab/lib/deploy.yaml } }\n  - { id: b, \
                invoke: file:.scarab/lib/other.yaml }\n  - { id: c, invoke: { plugin: \
                argocd-prod/wait-live } }\n";
    assert_eq!(
        invoke_refs(yaml),
        [LIB_PATH.to_string(), ".scarab/lib/other.yaml".to_string()]
    );
}

// ---- review fixes: non-text values, strict decode, built text ----

#[test]
fn a_connection_that_is_not_text_is_refused_by_its_json() {
    for value in ["123", "true", "null"] {
        let invoke =
            format!("{{ plugin: argocd-prod/wait-live, connections: {{ argocd: {value} }} }}");
        let errs = errors_with(&pipeline(&invoke), &libraries(None));
        let want = format!(
            "step `live`: `connections.argocd` must be text: a connection name or exactly \
             `${{{{ inputs.<name> }}}}`, not `{value}`"
        );
        assert!(errs.contains(&want), "{value}: {errs:?}");
    }
}

/// A stored gate whose connection is neither a name nor exactly one input
/// read was not written by the compiler: it does not decode.
#[test]
fn a_stored_connection_that_is_not_a_name_or_an_input_read_does_not_decode() {
    let stored = |connection: &str| {
        serde_json::from_value::<PluginGateSpec>(json!({
            "installation": "argocd-prod",
            "gate": "wait-live",
            "connections": { "argocd": connection },
        }))
    };
    for bad in ["Prod!", "", "${{ inputs.argo }}-eu", "${{ secrets.TOKEN }}"] {
        assert!(stored(bad).is_err(), "{bad:?} decoded");
    }
    assert_eq!(
        stored("qa").unwrap().connections["argocd"],
        ConnectionChoice::Name("qa".into())
    );
    assert_eq!(
        stored("${{ inputs.argo }}").unwrap().connections["argocd"],
        ConnectionChoice::Input("${{ inputs.argo }}".into())
    );
}

const BUILT: &str = "library `.scarab/lib/deploy.yaml`, step `live`: `connections.argocd` reads \
                     `inputs.argo`, which a caller's `with:` binds to something other than a \
                     connection name or exactly `${{ inputs.<name> }}` of a `string` input or a \
                     `choice` of connection names; a connection comes only from a name or a \
                     launch parameter passed down unchanged";

/// `LIBRARY` at `LIB_PATH`, and `.scarab/lib/outer.yaml`, which passes its
/// own input `argo` down to it unchanged.
fn chained() -> Libraries {
    let mut libs = libraries(Some(LIBRARY));
    libs.files.insert(
        ".scarab/lib/outer.yaml".into(),
        "kind: library\n\
         interface: { inputs: [{ name: argo, type: string }] }\n\
         steps:\n  \
           - { id: x, invoke: file:.scarab/lib/deploy.yaml, with: { argo: \"${{ inputs.argo }}\" } }\n"
            .into(),
    );
    libs
}

/// A library input bound to text built from other values (an event field,
/// a matrix coordinate), directly or through a library between, or to a
/// literal that is not a name, cannot choose a connection.
#[test]
fn a_library_input_bound_to_built_text_cannot_choose_a_connection() {
    let direct = |with: &str| {
        format!(
            "steps: [{{ id: d, invoke: file:.scarab/lib/deploy.yaml, with: {{ argo: {with} }} }}]"
        )
    };
    let matrixed = "steps:\n  - id: d\n    invoke: file:.scarab/lib/deploy.yaml\n    \
                    matrix: { dimensions: { env: [qa, prod] } }\n    \
                    with: { argo: \"${{ matrix.env }}\" }\n";
    let cases: Vec<(String, Libraries)> = vec![
        (
            direct("\"prod-${{ event.branch }}\""),
            libraries(Some(LIBRARY)),
        ),
        (matrixed.to_string(), libraries(Some(LIBRARY))),
        (
            "steps: [{ id: d, invoke: file:.scarab/lib/outer.yaml, with: { argo: \"${{ event.branch }}\" } }]"
                .to_string(),
            chained(),
        ),
        (
            "steps: [{ id: d, invoke: file:.scarab/lib/deploy.yaml }]".to_string(),
            libraries(Some(&LIBRARY.replace(
                "{ name: argo, type: string }",
                "{ name: argo, type: string, required: false, default: Prod }",
            ))),
        ),
    ];
    for (yaml, libs) in cases {
        let errs = errors_with(&yaml, &libs);
        assert!(errs.iter().any(|e| e == BUILT), "{yaml}\n{errs:?}");
    }
}

/// What passes: a literal name, and a launch parameter passed down whole
/// through a library between.
#[test]
fn a_name_or_a_launch_parameter_passed_down_whole_chooses_a_connection() {
    let literal = compile_with_libraries(
        "steps: [{ id: d, invoke: file:.scarab/lib/deploy.yaml, with: { argo: qa } }]",
        &libraries(Some(LIBRARY)),
    )
    .unwrap();
    assert_eq!(literal.ir_version, IR_VERSION_PLUGIN_CONNECTIONS);

    let yaml = "interface: { inputs: [{ name: env, type: string }] }\n\
                steps: [{ id: d, invoke: file:.scarab/lib/outer.yaml, with: { argo: \"${{ inputs.env }}\" } }]\n";
    let ir = compile_with_libraries(yaml, &chained()).unwrap();
    assert_eq!(ir.ir_version, IR_VERSION_PLUGIN_CONNECTIONS);
    assert_eq!(
        plugin_gate(&ir, "d/x/live").connections["argocd"],
        ConnectionChoice::Input("${{ inputs.argo }}".into())
    );
}

/// A launch parameter passed down whole must itself be able to hold a
/// connection name, as it must when the Pipeline file reads it directly: a
/// `boolean`, or a `choice` with an option that is not a name, is refused
/// through a library as it is without one.
#[test]
fn a_launch_parameter_that_cannot_hold_a_name_is_refused_when_passed_down() {
    for param in [
        "{ name: env, type: boolean }",
        "{ name: env, type: number }",
        "{ name: env, type: choice, options: [qa, Prod!] }",
    ] {
        let yaml = format!(
            "interface: {{ inputs: [{param}] }}\n\
             steps: [{{ id: d, invoke: file:.scarab/lib/deploy.yaml, with: {{ argo: \"${{{{ inputs.env }}}}\" }} }}]\n"
        );
        let errs = errors_with(&yaml, &libraries(Some(LIBRARY)));
        assert!(errs.iter().any(|e| e == BUILT), "{param}\n{errs:?}");

        // Through a library between, too.
        let chained_yaml = yaml.replace("deploy.yaml", "outer.yaml");
        let errs = errors_with(&chained_yaml, &chained());
        assert!(
            errs.iter().any(|e| e == BUILT),
            "{param} (chained)\n{errs:?}"
        );
    }
}

// ---- s5: Run creation decides a connection read from an input ----

/// Bind the library input `argo` of gate `step`'s caller scope to
/// `template`, as a caller's `with:` the compiler refuses would.
fn bind_caller_input(ir: &mut PipelineIr, step: &str, template: &str) {
    let node = ir.steps.iter_mut().find(|s| s.id == step).unwrap();
    let caller = node
        .scope
        .as_mut()
        .and_then(|s| s.caller.as_deref_mut())
        .expect("a plugin gate node has a caller scope");
    let ScopeInputs::Bound(bindings) = &mut caller.inputs else {
        panic!("a library's scope binds its inputs");
    };
    bindings.insert(
        "argo".into(),
        Binding::template(template.into(), &param("argo")),
    );
}

/// ADR 0097 §9 (s5): Run creation decides `${{ inputs.argo }}` from the
/// launch parameters, or from the library input a caller binds, in the
/// gate's caller scope. A choice it cannot decide is left as written, for
/// Run creation to refuse: no value, a value that is not a connection name
/// (one of them would read back as another input once stored), and a
/// caller binding that reads `secrets`, `env`, `event` or `outputs`.
/// Kills: deciding in the gate's own scope (it binds the plugin's `with:`,
/// so nothing is decided); dropping the name check (`${{ inputs.x }}` is
/// stored and read back as an input); a secret or the server's environment
/// decided into the Run's stored Pipeline.
#[test]
fn a_choice_that_cannot_be_decided_is_left_as_written() {
    let undecided = ConnectionChoice::Input("${{ inputs.argo }}".into());
    let launch = compile(&pipeline(
        "{ plugin: argocd-prod/wait-live, connections: { argocd: \"${{ inputs.argo }}\" } }",
    ))
    .unwrap();
    for value in [None, Some("QA"), Some("-qa"), Some("${{ inputs.x }}")] {
        let mut ir = launch.clone();
        let params: BTreeMap<String, serde_json::Value> = value
            .map(|v| BTreeMap::from([("argo".to_string(), json!(v))]))
            .unwrap_or_default();
        assert!(!decide_plugin_connections(&mut ir, &params), "{value:?}");
        assert_eq!(
            plugin_gate(&ir, "live").connections["argocd"],
            undecided,
            "{value:?}"
        );
    }

    // A launch parameter that is a name is decided, and reads back as it.
    let mut ir = launch.clone();
    let params = BTreeMap::from([("argo".to_string(), json!("qa"))]);
    assert!(decide_plugin_connections(&mut ir, &params));
    let stored: PipelineIr = serde_json::from_str(&serde_json::to_string(&ir).unwrap()).unwrap();
    assert_eq!(
        plugin_gate(&stored, "live").connections["argocd"],
        ConnectionChoice::Name("qa".into())
    );
    assert_eq!(stored.ir_version, launch.ir_version);

    // A library input its caller binds to a name is decided in the
    // library's scope, with no launch parameter.
    let lib = compile_with_libraries(
        "steps: [{ id: d, invoke: file:.scarab/lib/deploy.yaml, with: { argo: qa } }]",
        &libraries(Some(LIBRARY)),
    )
    .unwrap();
    let mut ir = lib.clone();
    assert!(decide_plugin_connections(&mut ir, &BTreeMap::new()));
    assert_eq!(
        plugin_gate(&ir, "d/live").connections["argocd"],
        ConnectionChoice::Name("qa".into())
    );
    for template in [
        "${{ secrets.tok }}",
        "${{ env.HOME }}",
        "${{ event.ref }}",
        "${{ outputs.build.tag }}",
    ] {
        let mut ir = lib.clone();
        bind_caller_input(&mut ir, "d/live", template);
        assert!(
            !decide_plugin_connections(&mut ir, &BTreeMap::new()),
            "{template}"
        );
        assert_eq!(
            plugin_gate(&ir, "d/live").connections["argocd"],
            undecided,
            "{template}"
        );
    }
}

