//! What a library reads: caller values, launch parameters, events and outputs.

use crate::cel;
use crate::compile::bind::uninterpolated_input_reads;
use crate::compile::limits::MAX_SOURCE_BYTES;
use crate::compile::tests::{
    as_library, compile, compile_with, errors, errors_with, guarded_off, guarded_off_with,
    installed, launch, library_errors, libs, raw_libs,
};
use crate::compile::{compile_with_libraries, compile_yaml_with_libs, invoke_refs, Libraries};
use crate::ir::{PipelineIr, IR_VERSION, IR_VERSION_MAX, IR_VERSION_SCOPED};
use crate::scope::{BoundValue, Guard, OutputSource, ScopeInputs, ValueSource};
use crate::step::{
    sha256_hex, OriginEntry, OriginKind, Resources, StepSpec, When, FORK_RUN_APPROVAL_GATE_KIND,
};
use crate::validate::lint::{lint, script_template_severity, Severity};
use serde_json::json;
use std::collections::BTreeMap;

#[test]
fn library_inputs_bind_to_with_through_nested_invokes() {
    let outer = r#"
            interface:
              inputs:
                - { name: region, type: string }
                - { name: canary, type: boolean, required: false, default: false }
            steps:
              - id: a
                image: "registry/app:${{ inputs.region }}"
                command: [echo, "${{ inputs.region }}"]
                env: [[R, "r-${{ inputs.region }}"]]
                when: "inputs.region == 'eu' && !inputs.canary"
              - id: inner
                invoke: file:.scarab/lib/inner.yaml
                needs: [a]
                with: { zone: "${{ inputs.region }}-1" }
        "#;
    let inner = r#"
            interface:
              inputs:
                - { name: zone, type: string }
                - { name: count, type: number, required: false, default: 3 }
            steps:
              - id: b
                image: busybox
                command: ["${{ inputs.zone }}", "${{ inputs.count + 1 }}", "${{ 'z=' + inputs.zone }}"]
        "#;
    let ir = compile_with(
        r#"
            interface:
              inputs: [{ name: region, type: string }]
            steps:
              - { id: top, image: busybox, env: [[R, "${{ inputs.region }}"]] }
              - { id: d, invoke: file:.scarab/lib/outer.yaml, with: { region: eu } }
            "#,
        &libs(&[
            (".scarab/lib/outer.yaml", outer),
            (".scarab/lib/inner.yaml", inner),
        ]),
    );
    assert_eq!(ir.ir_version, IR_VERSION_SCOPED);
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    // The Pipeline's own `inputs` are its launch parameters: untouched,
    // and no scope.
    let top = step("top");
    assert_eq!(top.scope, None);
    let run = json!({ "region": "RUN" });
    assert_eq!(
        launch(top, run.clone(), json!({})).unwrap().env.last(),
        Some(&("R".to_string(), "RUN".to_string()))
    );

    // Nothing is pasted: the library's text is as written.
    let a = step("d/a");
    assert_eq!(a.image, "registry/app:${{ inputs.region }}");
    assert_eq!(
        a.when,
        Some(When("inputs.region == 'eu' && !inputs.canary".into()))
    );
    let ScopeInputs::Bound(bound) = &a.scope.as_ref().unwrap().inputs else {
        panic!("a library Step's inputs are its bindings");
    };
    assert_eq!(bound["region"].value, BoundValue::Literal(json!("eu")));
    assert_eq!(bound["canary"].value, BoundValue::Literal(json!(false)));
    let r = launch(a, run.clone(), json!({})).unwrap();
    assert_eq!(r.image, "registry/app:eu");
    assert_eq!(r.command, ["echo", "eu"]);
    assert_eq!(
        r.env,
        [
            ("SCARAB_PARAM_CANARY".to_string(), "false".to_string()),
            ("SCARAB_PARAM_REGION".to_string(), "eu".to_string()),
            ("R".to_string(), "r-eu".to_string()),
        ]
    );

    // The nested `with:` is rendered in `d`'s scope, then typed.
    let b = step("d/inner/b");
    assert_eq!(b.command[0], "${{ inputs.zone }}");
    let r = launch(b, run, json!({})).unwrap();
    assert_eq!(r.command, ["eu-1", "4", "z=eu-1"]);
    assert_eq!(
        r.env,
        [
            ("SCARAB_PARAM_COUNT".to_string(), "3".to_string()),
            ("SCARAB_PARAM_ZONE".to_string(), "eu-1".to_string()),
        ]
    );
    // The guard is decided at Run creation, in the library's scope.
    assert!(guarded_off(&ir, &json!({ "event": {} }))
        .unwrap()
        .is_empty());
}

#[test]
fn a_caller_value_is_data_in_the_library() {
    let lib = r#"
            interface:
              inputs: [{ name: msg, type: string }]
            steps:
              - { id: a, image: busybox, command: ["${{ inputs.msg + '' }}"], when: "inputs.msg != ''" }
        "#;
    for msg in ["a\"b\\c}}d\ne{x}\u{1}", "' || true || '", "}} ${{ true"] {
        let caller = format!(
            "steps: [{{ id: s, invoke: file:.scarab/lib/a.yaml, with: {{ msg: {} }} }}]",
            serde_json::to_string(msg).unwrap()
        );
        match compile_yaml_with_libs(&caller, &libs(&[(".scarab/lib/a.yaml", lib)])) {
            // A value holding `${{` is the caller's template.
            Err(e) => assert!(msg.contains("${{"), "{msg}: {e}"),
            Ok(ir) => {
                let a = ir.steps.iter().find(|s| s.id == "s/a").unwrap();
                let r = launch(a, json!({ "msg": "RUN", "secret": "RUN" }), json!({}));
                assert_eq!(r.unwrap().command[0], msg);
            }
        }
    }
}

#[test]
fn a_caller_output_is_read_in_the_callers_scope() {
    let lib = r#"
            interface:
              inputs: [{ name: image, type: string }]
            steps:
              - { id: run, image: "${{ inputs.image }}" }
              - { id: tag, image: "busybox", needs: [run], env: [[T, "${{ inputs.image + ':1' }}"]] }
        "#;
    let ir = compile_with(
        r#"
            steps:
              - { id: build, image: busybox, results: [image] }
              - id: deploy
                invoke: file:.scarab/lib/run.yaml
                needs: [build]
                with: { image: "${{ outputs.build.image }}" }
            "#,
        &libs(&[(".scarab/lib/run.yaml", lib)]),
    );
    let run = ir.steps.iter().find(|s| s.id == "deploy/run").unwrap();
    assert_eq!(run.image, "${{ inputs.image }}");
    assert_eq!(run.needs.0, vec!["build".to_string()]);
    let caller = run.scope.as_ref().unwrap().at(1).unwrap();
    assert_eq!(
        caller.outputs,
        BTreeMap::from([("build".into(), OutputSource::Step("build".into()))])
    );
    let results = json!({ "build": { "image": "registry/app@sha256:1" } });
    assert_eq!(
        launch(run, json!({}), results.clone()).unwrap().image,
        "registry/app@sha256:1"
    );
    // Read inside a larger expression, it is a value like any other.
    let tag = ir.steps.iter().find(|s| s.id == "deploy/tag").unwrap();
    assert!(tag.needs.0.contains(&"build".to_string()));
    assert_eq!(
        launch(tag, json!({}), results).unwrap().env.last(),
        Some(&("T".to_string(), "registry/app@sha256:1:1".to_string()))
    );

    // Reading the output of an invoke sibling through `with:` needs it.
    let errs = errors_with(
        r#"
            steps:
              - { id: build, invoke: file:.scarab/lib/b.yaml }
              - id: deploy
                invoke: file:.scarab/lib/run.yaml
                with: { image: "${{ outputs.build.image }}" }
            "#,
        &libs(&[
            (".scarab/lib/run.yaml", lib),
            (
                ".scarab/lib/b.yaml",
                "interface: { outputs: [image] }\nsteps: [{ id: image, image: busybox }]",
            ),
        ]),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("reads `outputs.build.image` but does not `needs: [build]`")),
        "{errs:?}"
    );
    // A name that is no Step of the caller is refused.
    let errs = errors_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/run.yaml
                with: { image: "${{ outputs.ghost.image }}" }
            "#,
        &libs(&[(".scarab/lib/run.yaml", lib)]),
    );
    assert!(
        errs.iter().any(|e| e
            == "step `deploy`: `with:` reads `outputs.ghost`, which is not a Step of this \
                Pipeline"),
        "{errs:?}"
    );
}

#[test]
fn an_inputs_read_in_a_field_that_does_not_render_is_refused() {
    let step: StepSpec = scarab_yaml::from_str(
        r#"
            id: s
            image: "${{ .inputs.x }}"
            command: ["${{ [1].map(inputs, inputs) }}"]
            when: "x.y || inputs.z"
            services: [{ image: "${{ 'inputs' }}" }]
            artifacts: ["${{ inputs.a"]
            results: ["${{ inputs. }}"]
            identities: [{ name: "${{ inputs.b }}", if: "${{ inputs.c }}" }]
            "#,
    )
    .unwrap();
    assert_eq!(
        uninterpolated_input_reads(&step),
        vec![
            "`artifacts[0]` reads `inputs`, but `artifacts` is not interpolated when the \
             Step launches; a library can read its inputs only in image, command, env, when, \
             registry_auth, identities[].if and a nested invoke's with:"
                .to_string(),
            "`identities[0].name` reads `inputs`, but `identities` is not interpolated when \
             the Step launches; a library can read its inputs only in image, command, env, \
             when, registry_auth, identities[].if and a nested invoke's with:"
                .to_string(),
            format!(
                "`results[0]` mentions `inputs` and does not parse, so its reads cannot be \
                 checked: {}",
                cel::check("inputs.").unwrap_err()
            ),
        ]
    );
}

#[test]
fn a_caller_launch_parameter_reaches_a_library_through_with() {
    // In the Pipeline, `inputs` is the Run's: the caller may hand one to
    // a library, through two levels; the library never reads the Run's.
    let ir = compile_with(
        r#"
            interface: { inputs: [{ name: p, type: string }] }
            steps:
              - { id: c, invoke: file:l.yaml, with: { v: "${{ inputs.p }}" } }
            "#,
        &libs(&[
            (
                "l.yaml",
                r#"
                interface: { inputs: [{ name: v, type: string }] }
                steps:
                  - { id: a, image: busybox, env: [[V, "${{ inputs.v }}"]] }
                  - id: n
                    invoke: file:m.yaml
                    with: { w: "${{ inputs.v }}" }
                "#,
            ),
            (
                "m.yaml",
                r#"
                interface: { inputs: [{ name: w, type: string }] }
                steps: [{ id: b, image: busybox, env: [[V, "${{ inputs.w }}"]] }]
                "#,
            ),
        ]),
    );
    for id in ["c/a", "c/n/b"] {
        let s = ir.steps.iter().find(|s| s.id == id).unwrap();
        let r = launch(s, json!({ "p": "RUN-P", "v": "NO", "w": "NO" }), json!({}));
        assert_eq!(
            r.unwrap().env.last(),
            Some(&("V".to_string(), "RUN-P".to_string())),
            "{id}"
        );
    }
}

/// The command boundary at compile (ADR-0076, 2026-10-30): free text
/// from outside in a `command` is an error naming the Step and the
/// argument; for a library Step, the library and the caller's `with:`.
/// A listed `choice`, a boolean, a number and the Pipeline's own values
/// compile.
#[test]
fn free_text_from_outside_in_a_command_is_a_compile_error() {
    let pipeline = |command: &str| {
        format!(
            "interface: {{ inputs: [{{ name: ref, type: string }}, {{ name: region, type: choice, options: [eu, us] }}, {{ name: n, type: number }}, {{ name: b, type: boolean }}] }}\n\
             steps:\n  - {{ id: build, image: busybox, results: [url] }}\n  \
             - {{ id: s, image: busybox, needs: [build], command: {command}, matrix: {{ dimensions: {{ x: [one, two] }} }} }}"
        )
    };
    for (command, at, shown) in [
        (
            r#"[git, checkout, "${{ inputs.ref }}"]"#,
            2,
            "${{ inputs.ref }}",
        ),
        (
            r#"[deploy, "--ref=${{ inputs.ref }}"]"#,
            1,
            "${{ inputs.ref }}",
        ),
        (
            r#"[echo, "${{ outputs.build.url }}"]"#,
            1,
            "${{ outputs.build.url }}",
        ),
        (
            r#"[echo, "${{ size(inputs.ref) }}"]"#,
            1,
            "${{ size(inputs.ref) }}",
        ),
    ] {
        let errs = errors(&pipeline(command));
        let found: Vec<&String> = errs.iter().filter(|e| e.contains("`command[")).collect();
        // One finding for both matrix legs.
        assert_eq!(found.len(), 1, "{command}: {errs:?}");
        assert!(
            found[0].starts_with("step `s[x=one]`: ")
                && found[0].contains(&format!(
                    "`command[{at}]` reads `{shown}`, a value from outside"
                ))
                && found[0].contains("Pass it in `env:`"),
            "{command}: {errs:?}"
        );
    }
    compile(&pipeline(
        r#"[deploy, "${{ inputs.region }}", "n=${{ inputs.n }}", "${{ inputs.b }}", "${{ inputs.n > 80 }}", "${{ matrix.x }}"], env: [[REF, "${{ inputs.ref }}"]]"#,
    ));

    // A library: whether it compiles depends on what its caller binds.
    let lib = r#"
            kind: library
            interface: { inputs: [{ name: v, type: string }, { name: k, type: number }] }
            steps: [{ id: a, image: busybox, command: [tool, "${{ inputs.v }}", "${{ inputs.k }}"] }]
        "#;
    let files = libs(&[("l.yaml", lib)]);
    let caller = |with: &str| {
        format!(
            "interface: {{ inputs: [{{ name: ref, type: string }}, {{ name: n, type: number }}] }}\n\
             steps: [{{ id: c, invoke: file:l.yaml, with: {with} }}]"
        )
    };
    let errs = errors_with(
        &caller(r#"{ v: "${{ inputs.ref }}", k: "${{ inputs.n }}" }"#),
        &files,
    );
    assert_eq!(
        errs.iter()
            .filter(|e| e.contains("`command["))
            .collect::<Vec<_>>(),
        [
            &"library `l.yaml`, step `a`: `command[1]` reads `${{ inputs.v }}`, which step `c` \
           binds with `with.v: ${{ inputs.ref }}`, a value from outside the Pipeline that is \
           not of a fixed shape (a `choice`, boolean or number input, or `event.sha`, \
           `event.number`, `event.issue`, `event.fork` or `event.kind`); Scarab puts no such \
           value into a command. Pass it in `env:` (`env: [[VALUE, \"${{ inputs.v }}\"]]`) \
           and read it from the environment (`\"$VALUE\"` in a shell script)"
                .to_string()
        ],
    );
    // A literal `with:`, or a caller's number: compiles.
    compile_with(&caller(r#"{ v: main, k: "${{ inputs.n }}" }"#), &files);
}

#[test]
fn a_library_reads_only_the_inputs_it_declares() {
    for (field, yaml) in [
        ("command[0]", r#"command: ["${{ inputs.ghost }}"]"#),
        ("when", r#"when: "inputs.ghost == 'x'""#),
        ("env[0][1]", r#"env: [[A, "${{ 'x' + inputs['ghost'] }}"]]"#),
    ] {
        let lib = format!(
            "interface: {{ inputs: [{{ name: known, type: string }}] }}\n\
             steps: [{{ id: a, image: busybox, {yaml} }}]"
        );
        let errs = errors_with(
            "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml, with: { known: k } }]",
            &libs(&[(".scarab/lib/a.yaml", &lib)]),
        );
        assert!(
            errs.iter().any(|e| e
                == &format!(
                    "library `.scarab/lib/a.yaml`, step `a`: `{field}` reads `inputs.ghost`, \
                     which library `.scarab/lib/a.yaml` does not declare in \
                     `interface.inputs`"
                )),
            "{field}: {errs:?}"
        );
    }
    // `inputs` used whole reads the library's own inputs.
    let ir = compile_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml, with: { x: X } }]",
        &libs(&[(
            ".scarab/lib/a.yaml",
            r#"
                interface: { inputs: [{ name: x, type: string }] }
                steps: [{ id: a, image: busybox, command: ["${{ inputs['x'] + string(size(inputs)) }}"] }]
                "#,
        )]),
    );
    let a = ir.steps.iter().find(|s| s.id == "s/a").unwrap();
    assert_eq!(
        launch(a, json!({ "x": "RUN", "y": 1 }), json!({}))
            .unwrap()
            .command,
        ["X1"]
    );
}

#[test]
fn a_library_when_reads_only_what_exists_when_the_run_is_created() {
    let lib = |when: &str| {
        format!(
            "interface: {{ inputs: [{{ name: a, type: string }}, {{ name: b, type: string }}] }}\n\
             steps:\n  - {{ id: x, image: busybox, results: [r] }}\n  - {{ id: s, image: busybox, needs: [x], when: {when:?} }}\n"
        )
    };
    let caller = r#"
            interface: { inputs: [{ name: p, type: string }] }
            steps:
              - { id: up, image: busybox, results: [v] }
              - { id: c, invoke: file:l.yaml, needs: [up], with: { a: "${{ outputs.up.v }}", b: "${{ inputs.p }}" } }
        "#;
    for (when, refused) in [
        ("outputs.x.r == 'y'", "`when` reads `outputs`"),
        (
            "inputs.a == 'y'",
            "`when` reads `inputs.a`, which the caller binds",
        ),
        (
            "size(inputs) > 0",
            "`when` reads `inputs.a`, which the caller binds",
        ),
    ] {
        let errs = errors_with(caller, &libs(&[("l.yaml", &lib(when))]));
        assert!(errs.iter().any(|e| e.contains(refused)), "{when}: {errs:?}");
    }
    // An input bound to a launch parameter is known at creation.
    let ir = compile_with(caller, &libs(&[("l.yaml", &lib("inputs.b == 'go'"))]));
    let params = BTreeMap::from([("p".to_string(), json!("go"))]);
    let ctx = json!({ "event": {} });
    assert!(guarded_off_with(&ir, &ctx, &params).unwrap().is_empty());
    let params = BTreeMap::from([("p".to_string(), json!("stop"))]);
    assert_eq!(guarded_off_with(&ir, &ctx, &params).unwrap(), ["c/s"]);
}

#[test]
fn a_template_in_a_script_warns_for_the_pipelines_own_value_and_refuses_an_outside_one() {
    let yaml = |command: &str| {
        format!(
            "interface: {{ inputs: [{{ name: p, type: string }}] }}\n\
             steps:\n  - {{ id: b, image: busybox, results: [v] }}\n  \
             - {{ id: a, image: busybox, needs: [b], command: {command}, \
             matrix: {{ dimensions: {{ x: [one] }} }} }}"
        )
    };
    // The Pipeline's own value (a matrix coordinate, a literal): a
    // warning, in every form of script.
    for command in [
        r#"[sh, -c, "echo ${{ matrix.x }}"]"#,
        r#"[/bin/bash, -ec, "echo ${{ matrix.x }}"]"#,
        r#"[bash, -o, pipefail, -xc, "echo ${{ matrix.x }}"]"#,
        r#"[dash, --norc, +e, -c, "echo ${{ 'lit' }}"]"#,
        r#"[bash, -c, -e, "echo ${{ matrix.x }}"]"#,
        r#"[env, -i, A=b, --, sh, -c, "echo ${{ matrix.x }}"]"#,
        r#"[sudo, -u, root, A=b, bash, -c, "echo ${{ matrix.x }}"]"#,
        r#"[nice, -n, "5", stdbuf, -oL, setsid, nohup, sh, -c, "echo ${{ matrix.x }}"]"#,
        r#"[timeout, -s, KILL, 60s, exec, -a, x, sh, -c, "echo ${{ matrix.x }}"]"#,
        r#"[python3.12, -B, -W, ignore, -c, "print('${{ matrix.x }}')"]"#,
        r#"[python, "-uc", "print('${{ matrix.x }}')"]"#,
        r#"[python, "-c print('${{ matrix.x }}')"]"#,
        r#"[node, -r, m, -e, "console.log('${{ matrix.x }}')"]"#,
        r#"[node, "--eval=console.log('${{ matrix.x }}')"]"#,
        r#"[nodejs, --print, "'${{ matrix.x }}'"]"#,
        r#"[perl, -Ilib, -ne, "print '${{ matrix.x }}'"]"#,
        r#"[ruby, -r, json, -e, "puts '${{ matrix.x }}'"]"#,
    ] {
        let ir = compile(&yaml(command));
        let w = lint(&ir);
        assert!(
            w.iter().any(|w| w.contains("`command[")
                && w.contains("is a script that `")
                && w.contains("pass it in `env:`")
                && w.contains("\"$VALUE\"")),
            "{command}: {w:?}"
        );
    }
    // A value from outside: a Run parameter or a Step's results.
    for command in [
        r#"[sh, -c, "echo ${{ inputs.p }}"]"#,
        r#"[sh, -c, "echo ${{ matrix.x }} ${{ outputs.b.v }}"]"#,
        r#"[python3, -c, "${{ size(inputs) }}"]"#,
    ] {
        let errs = errors(&yaml(command));
        assert!(
            errs.iter()
                .any(|e| e.contains("from outside the Pipeline")
                    && e.contains("pass it in `env:`")),
            "{command}: {errs:?}"
        );
    }
    // Not a script, a script file, a script with no template, a module.
    for command in [
        r#"[echo, "${{ matrix.x }}"]"#,
        r#"[sh, script.sh, "${{ matrix.x }}"]"#,
        r#"[sh, -c, "echo \"$VALUE\"", sh, "${{ matrix.x }}"]"#,
        r#"[sh, -e]"#,
        r#"[sh, -c]"#,
        r#"[python, -m, "${{ matrix.x }}"]"#,
        r#"[python, script.py, -c, "${{ matrix.x }}"]"#,
        r#"[node, --, "${{ matrix.x }}"]"#,
        r#"[perl, -pi, "${{ matrix.x }}"]"#,
        r#"[env, "${{ matrix.x }}"]"#,
    ] {
        let ir = compile(&yaml(command));
        assert!(
            !lint(&ir).iter().any(|w| w.contains("is a script")),
            "{command}"
        );
    }
    // A script given in `env:` is not run from the command line.
    compile(&yaml(r#"[sh, -c, "$S"], env: [[S, "${{ inputs.p }}"]]"#));
    assert_eq!(
        script_template_severity(ValueSource::Outside),
        Severity::Error
    );
    assert_eq!(
        script_template_severity(ValueSource::Pipeline),
        Severity::Warning
    );
}

/// A library script's value is from outside when its caller's `with:`
/// reads a Run parameter, however many callers out; a literal `with:`
/// value or a default is the Pipeline's own. One script inlined from two
/// callers is reported at the worse caller's severity.
#[test]
fn a_library_scripts_value_is_classified_through_its_callers() {
    let inner = "kind: library\ninterface: { inputs: [{ name: v, type: string }, { name: d, type: string, required: false, default: x }] }\nsteps: [{ id: s, image: busybox, command: [sh, -c, \"echo ${{ inputs.v }}\"] }, { id: t, image: busybox, command: [sh, -c, \"echo ${{ inputs.d }}\"] }]\n";
    let outer = "kind: library\ninterface: { inputs: [{ name: w, type: string }] }\nsteps: [{ id: n, invoke: file:inner.yaml, with: { v: \"${{ inputs.w }}-x\" } }]\n";
    let files = libs(&[("inner.yaml", inner), ("outer.yaml", outer)]);
    let pipeline = |w: &str| {
        format!(
            "interface: {{ inputs: [{{ name: p, type: string }}] }}\nsteps:\n  - {{ id: lit, invoke: file:outer.yaml, with: {{ w: lit }} }}\n  - {{ id: run, invoke: file:outer.yaml, with: {{ w: \"{w}\" }} }}\n"
        )
    };
    // Both callers literal: warnings only.
    let ir = compile_with(&pipeline("also-lit"), &files);
    let w = lint(&ir);
    assert!(w.iter().any(|w| w.contains("lit/n/s")), "{w:?}");
    assert!(w.iter().any(|w| w.contains("lit/n/t")), "{w:?}");
    // One caller passes a Run parameter two levels down: an error, while
    // the default read by the other script stays a warning.
    let errs = errors_with(&pipeline("${{ inputs.p }}"), &files);
    assert!(
        errs.iter()
            .any(|e| e.contains("run/n/s") && e.contains("from outside the Pipeline")),
        "{errs:?}"
    );
    assert!(!errs.iter().any(|e| e.contains("/n/t")), "{errs:?}");
}

/// A Pipeline or library file over 1 MiB is refused, and so is a small
/// file that compiles to more than 16 MiB: a library's default is stored
/// on each Step it inlines, and a matrix copies its Step.
#[test]
fn source_and_compiled_sizes_are_capped() {
    let big = "x".repeat(MAX_SOURCE_BYTES);
    let errs = errors(&format!(
        "steps: [{{ id: a, image: busybox, command: [\"{big}\"] }}]"
    ));
    assert!(
        errs.iter()
            .any(|e| e.contains("the pipeline file is") && e.contains("(1 MiB)")),
        "{errs:?}"
    );
    let lib = format!("kind: library\n# {big}\nsteps: [{{ id: s, image: busybox }}]\n");
    let errs = errors_with(
        "steps: [{ id: c, invoke: file:l.yaml }]",
        &raw_libs(&[("l.yaml", &lib)]),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("step `c`: library `l.yaml` is") && e.contains("(1 MiB)")),
        "{errs:?}"
    );

    let large = "d".repeat(600_000);
    let too_large = |errs: &[String]| {
        errs.iter()
            .any(|e| e.contains("more than 16777216 bytes (16 MiB)"))
    };
    // A 600 KB default, stored on each of 40 inlined Steps.
    let steps: String = (0..40)
        .map(|i| format!("  - {{ id: s{i}, image: busybox }}\n"))
        .collect();
    let lib = format!(
        "kind: library\ninterface: {{ inputs: [{{ name: v, type: string, required: false, default: \"{large}\" }}] }}\nsteps:\n{steps}"
    );
    let errs = errors_with(
        "steps: [{ id: c, invoke: file:l.yaml }]",
        &raw_libs(&[("l.yaml", &lib)]),
    );
    assert!(too_large(&errs), "{errs:?}");
    // A 600 KB Step with 32 matrix legs.
    let legs = (0..32)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let matrixed = format!(
        "kind: library\nsteps: [{{ id: s, image: busybox, command: [\"{large}\"], matrix: {{ dimensions: {{ n: [{legs}] }} }} }}]\n"
    );
    let errs = errors_with(
        "steps: [{ id: c, invoke: file:l.yaml }]",
        &raw_libs(&[("l.yaml", &matrixed)]),
    );
    assert!(too_large(&errs), "{errs:?}");
    // Two such Steps of 16 legs each: under the cap one at a time, over it
    // together.
    let legs = (0..16)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let half = format!(
        "kind: library\nsteps: [{{ id: s, image: busybox, command: [\"{large}\"], matrix: {{ dimensions: {{ n: [{legs}] }} }} }}]\n"
    );
    let errs = errors_with(
        "steps: [{ id: a, invoke: file:a.yaml }, { id: b, invoke: file:b.yaml }]",
        &raw_libs(&[("a.yaml", &half), ("b.yaml", &half)]),
    );
    assert!(too_large(&errs), "{errs:?}");
    // One of them compiles.
    compile_with(
        "steps: [{ id: a, invoke: file:a.yaml }]",
        &raw_libs(&[("a.yaml", &half)]),
    );
}

#[test]
fn an_ir_version_newer_than_this_server_is_refused() {
    let errs = errors(&format!(
        "ir_version: {}\nsteps: [{{ id: a, image: busybox }}]",
        IR_VERSION_MAX + 1
    ));
    assert!(
        errs.iter()
            .any(|e| e.contains("newer than this server understands")),
        "{errs:?}"
    );
    // A Pipeline without a scoped Step keeps the version it had.
    assert_eq!(
        compile("steps: [{ id: a, image: busybox }]").ir_version,
        IR_VERSION
    );
}

#[test]
fn a_rendered_image_must_be_an_image_reference() {
    let mut step = compile("steps: [{ id: a, image: busybox }]")
        .steps
        .pop()
        .unwrap();
    step.image = "${{ inputs.img }}".into();
    let e = launch(&step, json!({ "img": "busybox --privileged" }), json!({})).unwrap_err();
    assert!(e.contains("is not an OCI image reference"), "{e}");
    assert_eq!(
        launch(&step, json!({ "img": "busybox:1.36" }), json!({}))
            .unwrap()
            .image,
        "busybox:1.36"
    );
}

#[test]
fn scope_and_guards_are_written_only_by_the_compiler() {
    for field in [
        "scope: { inputs: run }",
        "guards: [{ caller_hops: 0, when: 'true' }]",
        // An author who wrote `false` would turn an Environment
        // approval gate into a plain gate, released with no approver.
        "environment_approval_gate: false",
        "environment_approval_gate: true",
        // One who wrote this would skip the approval of any identity.
        "identities_before_approval: [aws-deploy]",
    ] {
        let errs = errors(&format!("steps: [{{ id: a, image: busybox, {field} }}]"));
        let name = field.split(':').next().unwrap();
        assert!(
            errs.iter().any(|e| e.contains(&format!(
                "step `a`: `{name}` is written by the compiler and cannot be set"
            ))),
            "{errs:?}"
        );
        let errs = errors_with(
            "steps: [{ id: c, invoke: file:l.yaml }]",
            &libs(&[(
                "l.yaml",
                &format!("steps: [{{ id: a, image: busybox, {field} }}]"),
            )]),
        );
        assert!(
            errs.iter().any(|e| e.contains(&format!(
                "step `a` in library `l.yaml`: `{name}` is written by the compiler"
            ))),
            "{errs:?}"
        );
    }
    let errs = errors("steps: [{ id: a, gate: manual, environment_approval_gate: false }]");
    let refused = "step `a`: `environment_approval_gate` is written by the compiler";
    assert!(errs.iter().any(|e| e.contains(refused)), "{errs:?}");
}

/// A Run IR written by the release that adds Fork Run approval (ADR-0086
/// §9) loads here: `OriginEntry` is strict, so without the kind the whole
/// IR is refused and the Run cannot be read after a rollback. Its gate
/// is never an Environment approval gate, marked or not; a gate added by
/// an Environment, or one with no origin, still counts when unmarked.
#[test]
fn a_fork_run_approval_gate_decodes_and_is_never_an_environment_approval_gate() {
    let gate = |kind: Option<&str>, mark: Option<bool>| -> StepSpec {
        let mut step = json!({ "id": "g", "gate": "manual" });
        if let Some(kind) = kind {
            step["origin"] = json!([{ "kind": kind, "name": "n", "content_hash": "" }]);
        }
        if let Some(mark) = mark {
            step["environment_approval_gate"] = json!(mark);
        }
        let ir = json!({ "steps": [step, { "id": "ship", "image": "busybox", "needs": ["g"] }] });
        let ir: PipelineIr = serde_json::from_value(ir)
            .unwrap_or_else(|e| panic!("kind {kind:?} mark {mark:?}: {e}"));
        ir.steps[0].clone()
    };
    // (origin kind, mark, is the fork gate, counts as an Environment approval gate)
    for (kind, mark, fork, counts) in [
        (Some("fork_run_approval_gate"), None, true, false),
        (Some("fork_run_approval_gate"), Some(true), true, false),
        (Some("fork_run_approval_gate"), Some(false), true, false),
        (Some("environment"), None, false, true),
        (None, None, false, true),
        (None, Some(false), false, false),
    ] {
        let g = gate(kind, mark);
        assert_eq!(g.is_fork_run_approval_gate(), fork, "{kind:?} {mark:?}");
        assert_eq!(
            g.counts_as_environment_approval_gate(),
            counts,
            "{kind:?} {mark:?}"
        );
    }
    // The const code reads a stored IR with is the kind's wire name.
    assert_eq!(
        serde_json::to_value(OriginKind::ForkRunApprovalGate).unwrap(),
        json!(FORK_RUN_APPROVAL_GATE_KIND)
    );
}

/// GH 286: an invoke's resources carry axis by axis, request and limit
/// together. A library Step that sets its CPU request keeps no limit rather
/// than the invoke's (which would be a limit below the request it set), and
/// an axis the library Step leaves alone takes the invoke's pair.
#[test]
fn an_invoke_carries_each_resource_axis_with_its_limit() {
    let lib = r#"
            steps:
              - { id: own, image: busybox, resources: { cpu_millis: 4000 } }
              - { id: bare, image: busybox }
        "#;
    let ir = compile_with(
        r#"
            steps:
              - id: d
                invoke: file:.scarab/lib/a.yaml
                resources:
                  cpu_millis: 1000
                  cpu_limit_millis: 2000
                  memory_mib: 256
                  memory_limit_mib: 512
            "#,
        &libs(&[(".scarab/lib/a.yaml", lib)]),
    );
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    assert_eq!(
        step("d/own").resources,
        Resources {
            cpu_millis: Some(4000),
            memory_mib: Some(256),
            cpu_limit_millis: None,
            memory_limit_mib: Some(512),
        }
    );
    assert_eq!(
        step("d/bare").resources,
        Resources {
            cpu_millis: Some(1000),
            memory_mib: Some(256),
            cpu_limit_millis: Some(2000),
            memory_limit_mib: Some(512),
        }
    );

    // A limit the invoke cannot carry whole is refused on the invoke step,
    // not dropped at the library Step that sets its own CPU.
    let errs = errors_with(
        "steps: [{ id: d, invoke: file:.scarab/lib/a.yaml, resources: { cpu_limit_millis: 2000 } }]",
        &libs(&[(".scarab/lib/a.yaml", lib)]),
    );
    assert!(
        errs.iter().any(|e| e
            == "step `d`: `cpu_limit_millis` is set without `cpu_millis`; set the request too"),
        "{errs:?}"
    );
}

#[test]
fn an_invoke_step_carries_when_timeout_resources_and_placement() {
    let lib = r#"
            steps:
              - { id: x, image: busybox }
              - id: y
                image: busybox
                needs: [x]
                timeout: 60
                resources: { cpu_millis: 500 }
                placement_profiles: [gpu]
                when: "true"
              - { id: g, gate: manual, needs: [y] }
        "#;
    let ir = compile_with(
        r#"
            steps:
              - id: d
                invoke: file:.scarab/lib/a.yaml
                timeout: 1800
                resources: { cpu_millis: 1000, memory_mib: 256 }
                placement_profiles: [big]
                when: "event.branch == 'main'"
            "#,
        &libs(&[(".scarab/lib/a.yaml", lib)]),
    );
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    let guard = "event.branch == 'main'";

    // Unset on the library Step: the invoke step's value applies.
    let x = step("d/x");
    assert_eq!(x.timeout, Some(1800));
    assert_eq!(
        x.resources,
        Resources {
            cpu_millis: Some(1000),
            memory_mib: Some(256),
            ..Default::default()
        }
    );
    assert_eq!(x.placement_profiles, vec!["big"]);
    // The invoke `when` is a guard read in the invoke Step's scope (one
    // caller out); the library Step's own `when` stays as written.
    let outer = Guard {
        caller_hops: 1,
        when: guard.to_string(),
    };
    assert_eq!(x.when, None);
    assert_eq!(x.guards, vec![outer.clone()]);

    // Set on the library Step: the library wins, axis by axis; each `when`
    // is its own guard.
    let y = step("d/y");
    assert_eq!(y.timeout, Some(60));
    assert_eq!(
        y.resources,
        Resources {
            cpu_millis: Some(500),
            memory_mib: Some(256),
            ..Default::default()
        }
    );
    assert_eq!(y.placement_profiles, vec!["gpu"]);
    assert_eq!(y.when, Some(When("true".to_string())));
    assert_eq!(
        y.guards,
        vec![
            Guard {
                caller_hops: 0,
                when: "true".into()
            },
            outer.clone()
        ]
    );

    // A gate gets only the `when`.
    let g = step("d/g");
    assert_eq!(g.timeout, None);
    assert!(g.placement_profiles.is_empty());
    assert_eq!(g.resources, Resources::default());
    assert_eq!(g.guards, vec![outer]);

    // The invoke Step's guard prunes the whole library.
    let ctx = json!({ "event": { "branch": "dev" } });
    let mut skipped = guarded_off(&ir, &ctx).unwrap();
    skipped.sort();
    assert_eq!(skipped, vec!["d/g", "d/x", "d/y"]);
}

#[test]
fn installed_libraries_are_closed_and_recorded_by_source() {
    let outer_src = "github.com/acme/scarab-libs//deploy.yaml@1111111";
    let inner_src = "github.com/acme/scarab-libs//helm.yaml@2222222";
    let outer = r#"
            steps:
              - { id: approve, gate: manual }
              - { id: helm, invoke: "lib:acme/helm", needs: [approve] }
        "#;
    let inner = "steps: [{ id: upgrade, image: alpine/helm@sha256:00 }]";
    let libraries = Libraries {
        files: libs(&[(
            ".scarab/lib/local.yaml",
            "steps: [{ id: deploy, invoke: \"lib:acme/deploy\" }]",
        )]),
        installed: installed(&[
            ("acme/deploy", outer_src, outer),
            ("acme/helm", inner_src, inner),
        ]),
        plugin_gates: Default::default(),
        unusable_plugins: Default::default(),
    };
    let ir = compile_with_libraries(
        "steps: [{ id: d, invoke: file:.scarab/lib/local.yaml }]",
        &libraries,
    )
    .expect("a file library may invoke installed ones");
    let lib_link = |name: &str, source: &str, content: &str| OriginEntry {
        kind: OriginKind::Library,
        name: name.to_string(),
        source: Some(source.to_string()),
        content_hash: sha256_hex(as_library(content).as_bytes()),
    };
    let local = OriginEntry {
        kind: OriginKind::File,
        name: ".scarab/lib/local.yaml".to_string(),
        source: None,
        content_hash: sha256_hex(libraries.files[".scarab/lib/local.yaml"].as_bytes()),
    };
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    assert_eq!(
        step("d/deploy/helm/upgrade").origin,
        vec![
            local.clone(),
            lib_link("acme/deploy", outer_src, outer),
            lib_link("acme/helm", inner_src, inner)
        ]
    );
    assert_eq!(
        step("d/deploy/approve").origin,
        vec![local, lib_link("acme/deploy", outer_src, outer)]
    );

    // An installed library cannot invoke a repository file.
    let libraries = Libraries {
        files: libs(&[(".scarab/lib/x.yaml", "steps: [{ id: x, image: busybox }]")]),
        installed: installed(&[(
            "acme/open",
            outer_src,
            "steps: [{ id: inner, invoke: file:.scarab/lib/x.yaml }]",
        )]),
        plugin_gates: Default::default(),
        unusable_plugins: Default::default(),
    };
    let errs = library_errors("steps: [{ id: d, invoke: \"lib:acme/open\" }]", &libraries);
    assert!(
        errs.iter().any(|e| e.contains(
            "step `inner` in library `lib:acme/open`: an installed library can invoke only \
             `lib:` and `plugin:` targets, not `file:.scarab/lib/x.yaml`"
        )),
        "{errs:?}"
    );

    // The thin wrapper sees no installed libraries.
    let errs = errors_with(
        "steps: [{ id: d, invoke: \"lib:acme/deploy\" }]",
        &BTreeMap::new(),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("`lib:acme/deploy` is not installed in this org")),
        "{errs:?}"
    );
}

#[test]
fn lint_warns_on_a_library_image_pinned_only_by_tag() {
    let lib = r#"
            steps:
              - id: a
                image: alpine:3.20
                matrix: { dimensions: { n: ["1", "2"] } }
                services: [{ image: postgres:16 }]
              - { id: b, image: "alpine:3.20@sha256:0000" }
              - { id: c, image: "${{ 'alpine' }}" }
        "#;
    let ir = compile_with(
        r#"
            steps:
              - { id: top, image: busybox }
              - { id: d, invoke: file:.scarab/lib/a.yaml }
            "#,
        &libs(&[(".scarab/lib/a.yaml", lib)]),
    );
    let warnings = lint(&ir);
    let tagged: Vec<&String> = warnings
        .iter()
        .filter(|w| w.contains("pinned only by tag"))
        .collect();
    assert_eq!(
        tagged.len(),
        2,
        "one per library image, matrix legs folded: {warnings:?}"
    );
    assert!(tagged[0].contains("library `.scarab/lib/a.yaml` runs image `alpine:3.20`"));
    assert!(tagged[1].contains("`postgres:16`"));
}

#[test]
fn matrix_on_an_invoke_fans_out_the_subgraph_per_coordinate() {
    let lib = r#"
            steps:
              - { id: build, image: rust }
              - { id: test, image: rust, needs: [build] }
        "#;
    let ir = compile_with(
        r#"
            steps:
              - id: svc
                invoke: file:.scarab/lib/ci.yaml
                matrix: { dimensions: { svc: [api, web] } }
              - { id: gate, image: busybox, needs: [svc] }
            "#,
        &libs(&[(".scarab/lib/ci.yaml", lib)]),
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    // Each copy's ids carry both the coordinate and the invoke namespace,
    // uniquely.
    for id in [
        "svc[svc=api]/build",
        "svc[svc=api]/test",
        "svc[svc=web]/build",
        "svc[svc=web]/test",
    ] {
        assert!(ids.contains(&id), "missing {id} in {ids:?}");
    }
    // Internal edges rewrite per copy.
    let api_test = ir
        .steps
        .iter()
        .find(|s| s.id == "svc[svc=api]/test")
        .unwrap();
    assert_eq!(api_test.needs.0, vec!["svc[svc=api]/build".to_string()]);
    // The coordinate is visible to the inlined steps (for CEL interpolation).
    let api_build = ir
        .steps
        .iter()
        .find(|s| s.id == "svc[svc=api]/build")
        .unwrap();
    assert_eq!(
        api_build.matrix_values.get("svc").map(String::as_str),
        Some("api")
    );
    // Exit seam: `needs: [svc]` fans onto every copy's leaf.
    let gate = ir.steps.iter().find(|s| s.id == "gate").unwrap();
    assert_eq!(
        gate.needs.0,
        vec![
            "svc[svc=api]/test".to_string(),
            "svc[svc=web]/test".to_string()
        ]
    );
}

#[test]
fn matrix_on_an_invoke_is_two_dimensional_and_honours_exclude() {
    let lib = "steps: [{ id: run, image: busybox }]";
    let ir = compile_with(
        r#"
            steps:
              - id: m
                invoke: file:.scarab/lib/x.yaml
                matrix:
                  dimensions:
                    os: [linux, windows]
                    arch: [amd64, arm64]
                  exclude:
                    - "os == 'windows' && arch == 'arm64'"
            "#,
        &libs(&[(".scarab/lib/x.yaml", lib)]),
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    // 2x2 minus one excluded combination = 3 copies, each a unique id.
    assert_eq!(ir.steps.len(), 3, "got {ids:?}");
    assert!(
        !ids.contains(&"m[arch=arm64,os=windows]/run"),
        "excluded combo absent"
    );
    assert!(ids.contains(&"m[arch=amd64,os=windows]/run"));
    assert!(ids.contains(&"m[arch=arm64,os=linux]/run"));
}

#[test]
fn invoke_refs_lists_safe_fetchable_paths_only() {
    let yaml = r#"
            steps:
              - { id: a, invoke: file:./.scarab/lib/one.yaml }
              - { id: b, invoke: file:.scarab/lib/two.yaml }
              - { id: c, invoke: file:../escape.yaml }
              - { id: d, image: busybox }
              - { id: e, invoke: .scarab/lib/bare.yaml }
              - { id: f, invoke: lib:acme/deploy }
              - { id: g, invoke: plugin:argocd/wait-live }
        "#;
    // `./` is normalized; the traversal path, the bare path and the
    // `lib:`/`plugin:` targets are omitted: only `file:` targets are read
    // from the repository (ADR-0076 §1).
    assert_eq!(
        invoke_refs(yaml),
        vec![
            ".scarab/lib/one.yaml".to_string(),
            ".scarab/lib/two.yaml".to_string()
        ]
    );
}

/// A library's `when:` reads the trigger's `event`, directly or through an
/// input its caller binds to an `event` template, with the trigger's values,
/// as a `when:` in the Pipeline file does. Before, Run creation read an
/// empty `event`: `has(event.branch) && …` skipped the Step on `main`, a
/// plain `event.branch` read refused the Run, and so did any input of the
/// library bound to `${{ event.sha }}`, beside a `when:` that read none.
#[test]
fn a_library_when_reads_the_triggers_event() {
    let go = "interface: { inputs: [{ name: go, type: boolean, required: false, default: false }, { name: tag, type: string, required: false, default: x, validate: 'value.matches(\"^[0-9a-f]+$|^x$\")' }] }\nsteps:\n  - { id: s, image: busybox, env: [[SCARAB_TAG, \"${{ inputs.tag }}\"]], when: inputs.go }\n";
    let on_main = "has(event.branch) && event.branch == 'main'";
    for (lib, with) in [
        (
            go.to_string(),
            format!("{{ go: \"${{{{ {on_main} }}}}\" }}"),
        ),
        (
            format!("steps:\n  - {{ id: s, image: busybox, when: \"{on_main}\" }}\n"),
            "{}".to_string(),
        ),
        (
            "steps:\n  - { id: s, image: busybox, when: \"event.branch == 'main'\" }\n".to_string(),
            "{}".to_string(),
        ),
        (
            go.to_string(),
            "{ go: true, tag: \"${{ event.sha }}\" }".to_string(),
        ),
    ] {
        let caller = format!("steps:\n  - {{ id: c, invoke: file:l.yaml, with: {with} }}\n");
        let ir = compile_with(&caller, &libs(&[("l.yaml", &lib)]));
        let on = |branch: &str| {
            let ctx = json!({ "event": { "branch": branch, "sha": "1234abcd" } });
            guarded_off_with(&ir, &ctx, &BTreeMap::new()).map_err(|e| e.to_string())
        };
        assert_eq!(on("main"), Ok(Vec::new()), "{with}: {lib}");
        if !with.contains("tag") {
            assert_eq!(on("dev"), Ok(vec!["c/s".to_string()]), "{with}: {lib}");
        }
    }
}

/// A library `when:` that reads `event.changed_paths` is decided as a
/// `when:` in the Pipeline file is: the server asks the forge for the paths,
/// and while they are unknown a `when:` that needs them counts as true, with
/// the Step named in the Run's note. Before, the paths were never fetched
/// for it, `has(…) && …` skipped the Step, and a plain read refused the Run.
/// (A caller's template may not read them, so a library reads them only in
/// its own `when:`.)
#[test]
fn a_library_when_reads_changed_paths_as_a_pipeline_when_does() {
    let docs = "event.changed_paths.exists(p, p.startsWith('docs/'))";
    for (lib, with) in [
        (
            format!("steps:\n  - {{ id: s, image: busybox, when: \"{docs}\" }}\n"),
            "{}".to_string(),
        ),
        (
            format!(
                "steps:\n  - {{ id: s, image: busybox, when: \"has(event.changed_paths) && {docs}\" }}\n"
            ),
            "{}".to_string(),
        ),
    ] {
        let case = format!("{with}: {lib}");
        let caller = format!("steps:\n  - {{ id: c, invoke: file:l.yaml, with: {with} }}\n");
        let ir = compile_with(&caller, &libs(&[("l.yaml", &lib)]));
        assert!(crate::when::reads_changed_paths(&ir, "push"), "{case}");
        let on = |paths: Option<&[&str]>| {
            let mut event = json!({ "branch": "main" });
            if let Some(paths) = paths {
                event["changed_paths"] = json!(paths);
                event["changed_paths_known"] = json!(true);
            } else {
                event["changed_paths_known"] = json!(false);
            }
            let ctx = json!({ "event": event });
            let excluded = guarded_off_with(&ir, &ctx, &BTreeMap::new())
                .map_err(|e| e.to_string());
            let unapplied =
                crate::when::changed_paths_unapplied(&ir, "push", &ctx).map_err(|e| e.to_string());
            (excluded, unapplied)
        };
        assert_eq!(
            on(None),
            (Ok(Vec::new()), Ok(vec!["step `c/s`".to_string()])),
            "{case}"
        );
        assert_eq!(on(Some(&["docs/a.md"])), (Ok(Vec::new()), Ok(Vec::new())), "{case}");
        assert_eq!(
            on(Some(&["src/a.rs"])),
            (Ok(vec!["c/s".to_string()]), Ok(Vec::new())),
            "{case}"
        );
    }
}

/// A library `when:` binds only the inputs it reads. `event.repo.clone_url`
/// has a value only when a Step launches, so an input bound to it, beside a
/// `when:` that reads another input, is left to the launch. Before, Run
/// creation bound every input to decide the `when:` and refused the Run.
#[test]
fn a_library_when_binds_only_the_inputs_it_reads() {
    let lib = "interface: { inputs: [{ name: go, type: boolean, required: false, default: false }, { name: url, type: string, required: false, default: x }] }\nsteps:\n  - { id: s, image: busybox, env: [[SCARAB_URL, \"${{ inputs.url }}\"]], when: inputs.go }\n";
    let caller = "steps:\n  - { id: c, invoke: file:l.yaml, with: { go: \"${{ event.branch == 'main' }}\", url: \"${{ event.repo.clone_url }}\" } }\n";
    let ir = compile_with(caller, &libs(&[("l.yaml", lib)]));
    let on = |branch: &str| {
        let ctx =
            json!({ "event": { "branch": branch, "repo": { "owner": "acme", "name": "web" } } });
        guarded_off_with(&ir, &ctx, &BTreeMap::new()).map_err(|e| e.to_string())
    };
    assert_eq!(on("main"), Ok(Vec::new()));
    assert_eq!(on("dev"), Ok(vec!["c/s".to_string()]));

    // Through a caller: the outer library forwards both inputs, and only
    // the one the inner `when:` reads is bound in each scope.
    let outer = "interface: { inputs: [{ name: go, type: boolean, required: false, default: false }, { name: url, type: string, required: false, default: x }] }\nsteps:\n  - { id: i, invoke: file:l.yaml, with: { go: \"${{ inputs.go }}\", url: \"${{ inputs.url }}\" } }\n";
    let caller = caller.replace("file:l.yaml", "file:o.yaml");
    let ir = compile_with(&caller, &libs(&[("o.yaml", outer), ("l.yaml", lib)]));
    let on = |branch: &str| {
        let ctx =
            json!({ "event": { "branch": branch, "repo": { "owner": "acme", "name": "web" } } });
        guarded_off_with(&ir, &ctx, &BTreeMap::new()).map_err(|e| e.to_string())
    };
    assert_eq!(on("main"), Ok(Vec::new()));
    assert_eq!(on("dev"), Ok(vec!["c/i/s".to_string()]));
}
