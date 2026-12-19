//! Matrix inputs, instance lists and coordinate placement.

use super::{
    compile, compile_with, errors, errors_with, installed, launch_with_statuses, library_errors,
    libs, parse_error, per_step_libs, step_by_id,
};
use crate::compile::limits::{MAX_COMPILED_STEPS, MAX_INLINE_DIAGNOSTICS};
use crate::compile::{check_installed_library, compile_with_libraries, lists_instances, Libraries};
use crate::ir::{
    PipelineIr, IR_VERSION, IR_VERSION_INSTANCES, IR_VERSION_MATRIX_LISTS, IR_VERSION_SCOPED,
};
use crate::render;
use crate::render::{Facts, Results, StepStatuses, Templates};
use crate::scope::{OutputSource, Scope};
use crate::validate::checks::split_invoke_prefix;
use serde_json::json;
use std::collections::BTreeMap;

// --- a library matrix from an input, coordinate placement, fan-in lists --

/// A file library `.scarab/lib/m.yaml` whose Step `build` takes its
/// matrix dimension `arch` from `dim` (YAML text), with string inputs
/// `p` (default `a,b`) and `t`, a number `n`, a boolean `f`, and the
/// extra `inputs` and `steps` YAML lines given.
fn matrix_input_lib(dim: &str, inputs: &str, steps: &str) -> BTreeMap<String, String> {
    libs(&[(
        ".scarab/lib/m.yaml",
        &format!(
            "interface:\n  inputs:\n    - {{ name: p, type: string, required: false, default: \"a,b\" }}\n    - {{ name: t, type: string, required: false, default: \"x\" }}\n    - {{ name: n, type: number, required: false, default: 3 }}\n    - {{ name: f, type: boolean, required: false, default: true }}\n{inputs}steps:\n  - id: build\n    image: alpine\n    command: [echo]\n    env: [[ARCH, \"${{{{ matrix.arch }}}}\"]]\n    matrix: {{ dimensions: {{ arch: {dim} }} }}\n{steps}"
        ),
    )])
}

/// The Pipeline that invokes `.scarab/lib/m.yaml` as `app` with `with`.
fn invoke_m(with: &str) -> String {
    format!("steps: [{{ id: app, invoke: file:.scarab/lib/m.yaml, with: {with} }}]")
}

const AT_M: &str = "library `.scarab/lib/m.yaml`, step `build`";

/// Every refusal of a matrix dimension written as `${{ inputs.<name> }}`,
/// one compile per row, with its exact message; a dimension reports its
/// first problem only.
#[test]
fn matrix_input_refusals() {
    let reads = |name: &str| format!("{AT_M}: matrix dimension `arch` reads `inputs.{name}`");
    let not_one = |text: &str| {
        format!(
            "{AT_M}: matrix dimension `arch` is `{text}`; a dimension is a list of values, or \
             exactly `${{{{ inputs.<name> }}}}` to take its values from an input"
        )
    };
    let holds = |v: &str, c: &str| {
        format!(
            "{}, whose value `{v}` holds `{c}`; a value from an input may not hold `[`, `]`, \
             `,`, `=`, `::service-` or a control character, which would break the Step's id \
             or a `placement_profiles` key",
            reads("p")
        )
    };
    let rows: Vec<(&str, &str, &str, String)> = vec![
        (
            r#""pre-${{ inputs.p }}""#,
            "",
            "{}",
            not_one("pre-${{ inputs.p }}"),
        ),
        (
            r#""${{ inputs.p }}${{ inputs.t }}""#,
            "",
            "{}",
            not_one("${{ inputs.p }}${{ inputs.t }}"),
        ),
        (
            r#""${{ outputs.a.b }}""#,
            "",
            "{}",
            not_one("${{ outputs.a.b }}"),
        ),
        (
            r#""${{ inputs.zz }}""#,
            "",
            "{}",
            format!(
                "{}, which library `.scarab/lib/m.yaml` does not declare in `interface.inputs`",
                reads("zz")
            ),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: "${{ event.sha }}" }"#,
            format!(
                "{}, which the caller's `with:` binds to the template `${{{{ event.sha }}}}`; \
                 a matrix expands when the Pipeline compiles and a template has a value only \
                 when a Step launches, so write the values in `with.p` as text",
                reads("p")
            ),
        ),
        (
            r#""${{ inputs.r }}""#,
            "    - { name: r, type: string }\n",
            r#"{ r: "a" }"#,
            format!(
                "{}, which has no default; an input that a matrix reads needs a default, so \
                 the library is checked with real values when it is installed",
                reads("r")
            ),
        ),
        (
            r#""${{ inputs.n }}""#,
            "",
            r#"{ n: "abc" }"#,
            format!(
                "{}, which has no value: the caller's `with:` does not set it (or sets a value \
                 that does not convert) and it has no default",
                reads("n")
            ),
        ),
        (
            r#""${{ inputs.d }}""#,
            "    - { name: d, type: string, required: false, default: \"${{ event.sha }}\" }\n",
            "{}",
            format!(
                "{}, whose value holds `${{{{`; a matrix expands when the Pipeline compiles, so \
                 write the values as text",
                reads("d")
            ),
        ),
        (
            r#""${{ inputs.n }}""#,
            "",
            "{}",
            format!(
                "{}, which is `3`, not text; declare it as a `string` and list the values \
                 separated by commas or spaces",
                reads("n")
            ),
        ),
        (
            r#""${{ inputs.f }}""#,
            "",
            "{}",
            format!(
                "{}, which is `true`, not text; declare it as a `string` and list the values \
                 separated by commas or spaces",
                reads("f")
            ),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: "a[b" }"#,
            holds("a[b", "["),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: "a]b" }"#,
            holds("a]b", "]"),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: "a=b" }"#,
            holds("a=b", "="),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: "a\x01b" }"#,
            holds(r"a\u{1}b", r"\u{1}"),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: "a::service-b" }"#,
            format!(
                "{}, whose value `a::service-b` holds `::service-`, which Scarab uses to name \
                 a Step's sidecar logs; a Step id may not contain it",
                reads("p")
            ),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: "a,b,a" }"#,
            format!("{}, which names `a` twice", reads("p")),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: "" }"#,
            format!(
                "{}, which names no value; list at least one, separated by commas or spaces",
                reads("p")
            ),
        ),
        (
            r#""${{ inputs.p }}""#,
            "",
            r#"{ p: " , " }"#,
            format!(
                "{}, which names no value; list at least one, separated by commas or spaces",
                reads("p")
            ),
        ),
    ];
    for (dim, inputs, with, want) in &rows {
        let errs = errors_with(&invoke_m(with), &matrix_input_lib(dim, inputs, ""));
        assert!(
            errs.iter().any(|e| e == want),
            "{dim} {with}:\nwant {want}\ngot {errs:?}"
        );
    }
    // Two problems in one dimension: the first only.
    let errs = errors_with(
        &invoke_m(r#"{ p: "x[y,x=y" }"#),
        &matrix_input_lib(r#""${{ inputs.p }}""#, "", ""),
    );
    let about: Vec<&String> = errs
        .iter()
        .filter(|e| e.contains("matrix dimension `arch`"))
        .collect();
    assert_eq!(about, [&holds("x[y", "[")], "{errs:?}");
}

/// Only a library's matrix takes values from an input; written in a
/// Pipeline file a dimension is a list, and text there is refused.
#[test]
fn matrix_input_outside_a_library_is_refused() {
    let errs = errors(
        "steps: [{ id: s, image: alpine, command: [echo], matrix: { dimensions: { arch: \"${{ inputs.x }}\" } } }]",
    );
    let want = "step `s`: matrix dimension `arch` is `${{ inputs.x }}`; only a library Step's \
                matrix may take its values from an input (the invoke's `with:` value or the \
                input's default), so list the values here";
    assert!(errs.iter().any(|e| e == want), "{errs:?}");
    let errs = errors(
        "steps: [{ id: s, image: alpine, command: [echo], matrix: { dimensions: { arch: amd64 } } }]",
    );
    let want = "step `s`: matrix dimension `arch` is `amd64`; a dimension is a list of values";
    assert!(errs.iter().any(|e| e == want), "{errs:?}");
}

/// An input's text splits on commas and white space, empty pieces
/// dropped and order kept; `inputs["p"]` and spaces inside the braces
/// read the same input; a `/` stays in the value.
#[test]
fn matrix_input_splits_and_keeps_order() {
    let ids = |ir: &PipelineIr| {
        ir.steps
            .iter()
            .map(|s| s.id.clone())
            .collect::<Vec<String>>()
    };
    for dim in [
        r#""${{ inputs.p }}""#,
        r#""${{  inputs.p  }}""#,
        r#"'${{ inputs["p"] }}'"#,
    ] {
        let ir = compile_with(
            &invoke_m(r#"{ p: "b, a\tc" }"#),
            &matrix_input_lib(dim, "", ""),
        );
        assert_eq!(
            ids(&ir),
            [
                "app/build[arch=b]",
                "app/build[arch=a]",
                "app/build[arch=c]"
            ],
            "{dim}"
        );
    }
    let ir = compile_with(
        &invoke_m(r#"{ p: "linux/amd64,linux/arm/v7" }"#),
        &matrix_input_lib(r#""${{ inputs.p }}""#, "", ""),
    );
    assert_eq!(
        ids(&ir),
        [
            "app/build[arch=linux/amd64]",
            "app/build[arch=linux/arm/v7]"
        ]
    );
    assert_eq!(ir.steps[1].matrix_values["arch"], "linux/arm/v7");
    // The default, when the caller does not set it.
    let ir = compile_with(
        &invoke_m("{}"),
        &matrix_input_lib(r#""${{ inputs.p }}""#, "", ""),
    );
    assert_eq!(ids(&ir), ["app/build[arch=a]", "app/build[arch=b]"]);
}

/// A library that invokes another cannot forward its own input to the
/// inner matrix: the binding is a template, which has no value when the
/// Pipeline compiles.
#[test]
fn a_nested_library_cannot_forward_a_matrix_input() {
    let mut all = matrix_input_lib(r#""${{ inputs.p }}""#, "", "");
    all.extend(libs(&[(
        ".scarab/lib/o.yaml",
        "interface:\n  inputs:\n    - { name: platforms, type: string, required: false, default: \"a\" }\nsteps:\n  - { id: inner, invoke: file:.scarab/lib/m.yaml, with: { p: \"${{ inputs.platforms }}\" } }\n",
    )]));
    let errs = errors_with(
        "steps: [{ id: o, invoke: file:.scarab/lib/o.yaml, with: { platforms: \"a,b\" } }]",
        &all,
    );
    assert!(
        errs.iter().any(|e| {
            e.contains(
            "matrix dimension `arch` reads `inputs.p`, which the caller's `with:` binds to the \
             template `${{ inputs.platforms }}`"
        )
        }),
        "{errs:?}"
    );
}

/// An input that feeds the matrix of a sandboxed Step is read by that
/// Step (its templates read `matrix`): a free string is refused, as for
/// any guarded read, until it has a `validate:` rule.
#[test]
fn a_matrix_input_on_a_guarded_step_needs_validate() {
    let lib = |validate: &str| {
        format!(
            "interface:\n  inputs:\n    - {{ name: p, type: string, required: false, default: \"a,b\"{validate} }}\nsteps:\n  - id: build\n    image: \"moby/buildkit:rootless@sha256:5987568f92dafbfb679879de59c1cd8d26597f5f6635c314e166164e2615870c\"\n    command: [/bin/sh, -c, id]\n    security: {{ sandbox: rootless-buildkit }}\n    matrix: {{ dimensions: {{ arch: \"${{{{ inputs.p }}}}\" }} }}\n"
        )
    };
    let libraries = |content: &str| Libraries {
        installed: installed(&[("acme/m", "github.com/acme/libs//m.yaml@0", content)]),
        ..Default::default()
    };
    let errs = library_errors(
        "steps: [{ id: app, invoke: lib:acme/m }]",
        &libraries(&lib("")),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("input `p` reaches step `build`")
                && e.contains("`security.sandbox`")),
        "{errs:?}"
    );
    let ir = compile_with_libraries(
        "steps: [{ id: app, invoke: lib:acme/m }]",
        &libraries(&lib(r#", validate: 'value.matches("^[a-z,]+$")'"#)),
    )
    .unwrap();
    assert_eq!(ir.steps.len(), 2);
}

/// A dimension from an input compiles to what the same values written
/// as a list compile to.
#[test]
fn list_vs_input_compile_the_same() {
    let post = "  - { id: post, image: alpine, command: [echo], needs: [build] }\n";
    let from_input = compile_with(
        &invoke_m(r#"{ p: "a,b" }"#),
        &matrix_input_lib(r#""${{ inputs.p }}""#, "", post),
    );
    let from_list = compile_with(&invoke_m("{}"), &matrix_input_lib("[a, b]", "", post));
    let shape = |ir: &PipelineIr| {
        ir.steps
            .iter()
            .map(|s| {
                (
                    s.id.clone(),
                    s.needs.0.clone(),
                    s.env.clone(),
                    s.placement_profiles.clone(),
                    s.matrix_values.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(shape(&from_input), shape(&from_list));
    assert_eq!(from_input.ir_version, from_list.ir_version);
}

/// An installed library with a two-dimension matrix Step `build`, a
/// plain Step, an invoke step, a `forge_token` Step and a Step with
/// its own profiles, for the placement key refusals.
fn placement_libraries() -> Libraries {
    Libraries {
        installed: installed(&[
            (
                "acme/m",
                "github.com/acme/libs//m.yaml@0",
                "steps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix: { dimensions: { arch: [a, b], os: [l, w] } }\n  - { id: plain, image: alpine, command: [echo] }\n  - { id: inv, invoke: lib:acme/leaf }\n  - { id: ft, image: alpine, command: [echo], forge_token: read }\n  - { id: own, image: alpine, command: [echo], placement_profiles: [z] }\n",
            ),
            (
                "acme/leaf",
                "github.com/acme/libs//leaf.yaml@0",
                "steps:\n  - { id: leaf, image: alpine, command: [echo] }\n",
            ),
        ]),
        ..Default::default()
    }
}

/// Every refusal of a `placement_profiles` key, one compile per row,
/// with its exact message.
#[test]
fn placement_key_refusals() {
    let at = "step `c`: `placement_profiles`";
    let label = "lib:acme/m";
    let neither = |k: &str| {
        format!(
            "{at} key `{k}` is neither a step id nor a coordinate \
             `<step>[<dimension>=<value>]`"
        )
    };
    let rows: Vec<(&str, String)> = vec![
        (r#"{ "build[arch]": [p] }"#, neither("build[arch]")),
        (r#"{ "build[]": [p] }"#, neither("build[]")),
        (r#"{ "build[arch=x": [p] }"#, neither("build[arch=x")),
        (r#"{ "[arch=x]": [p] }"#, neither("[arch=x]")),
        (
            r#"{ "nope[arch=x]": [p] }"#,
            format!("{at} names step `nope`, which library `{label}` does not have"),
        ),
        (
            r#"{ "inv[arch=a]": [p] }"#,
            format!(
                "{at} key `inv[arch=a]` names step `inv` of library `{label}`, which is an \
                 invoke step; a coordinate key places the instances of a matrix Step the \
                 library writes itself, so write the key `inv`"
            ),
        ),
        (
            r#"{ "plain[arch=a]": [p] }"#,
            format!(
                "{at} key `plain[arch=a]` names a matrix coordinate, but step `plain` of \
                 library `{label}` has no matrix; write the key `plain`"
            ),
        ),
        (
            r#"{ "build[cpu=a]": [p] }"#,
            format!(
                "{at} key `build[cpu=a]` names dimension `cpu`, which the matrix of step \
                 `build` of library `{label}` does not have (it has: arch, os)"
            ),
        ),
        (
            r#"{ "build[arch=c]": [p] }"#,
            format!(
                "{at} key `build[arch=c]` names `arch=c`, which is not a value of dimension \
                 `arch` of step `build` of library `{label}` (its values: a, b)"
            ),
        ),
        (
            r#"{ "build[arch=a,arch=a]": [p] }"#,
            format!("{at} key `build[arch=a,arch=a]` names dimension `arch` twice"),
        ),
        (
            r#"{ "build[arch=a,os=l]": [p], "build[os=l,arch=a]": [q] }"#,
            format!(
                "{at} keys `build[arch=a,os=l]` and `build[os=l,arch=a]` can both name one \
                 instance of step `build` of library `{label}`; give each instance at most \
                 one key"
            ),
        ),
        (
            r#"{ "build[arch=a]": [p], "build[os=l]": [q] }"#,
            format!(
                "{at} keys `build[arch=a]` and `build[os=l]` can both name one instance of \
                 step `build` of library `{label}`; give each instance at most one key"
            ),
        ),
        (
            "{ ft: [p] }",
            format!(
                "{at} names step `ft` of library `{label}`, which has `forge_token`; an \
                 invoke gives such a step no placement profile"
            ),
        ),
        (
            "{ own: [p] }",
            format!(
                "{at} names step `own` of library `{label}`, which sets its own placement \
                 profiles; the library's own value wins, so these would never apply"
            ),
        ),
        (
            r#"{ "build[arch=a]": [""] }"#,
            "step `c`: `placement_profiles.build[arch=a]` contains an empty profile name"
                .to_string(),
        ),
    ];
    for (map, want) in &rows {
        let errs = library_errors(
            &format!("steps: [{{ id: c, invoke: lib:acme/m, placement_profiles: {map} }}]"),
            &placement_libraries(),
        );
        assert!(
            errs.iter().any(|e| e == want),
            "{map}:\nwant {want}\ngot {errs:?}"
        );
    }
}

/// An installed library `acme/one` whose Step `build` has one dimension
/// `arch: [a, b]` and `exclude` as given.
fn one_dimension(exclude: &str) -> Libraries {
    Libraries {
        installed: installed(&[(
            "acme/one",
            "github.com/acme/libs//one.yaml@0",
            &format!(
                "steps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix: {{ dimensions: {{ arch: [a, b] }}{exclude} }}\n"
            ),
        )]),
        ..Default::default()
    }
}

/// A coordinate key whose instances `exclude` removes places nothing,
/// and is refused.
#[test]
fn a_key_emptied_by_exclude_is_refused() {
    let errs = library_errors(
        r#"steps: [{ id: c, invoke: lib:acme/one, placement_profiles: { "build[arch=b]": [p] } }]"#,
        &one_dimension(r#", exclude: ["arch == 'b'"]"#),
    );
    assert!(
        errs.iter().any(|e| e.contains(
            "`placement_profiles` key `build[arch=b]` places no instance: `exclude` removes \
             every instance it names"
        )),
        "{errs:?}"
    );
}

/// A plain key places the instances no coordinate key names; with no
/// plain key they get no profile (the operator's default).
#[test]
fn plain_key_places_the_rest() {
    let place = |map: &str| {
        let ir = compile_with_libraries(
            &format!("steps: [{{ id: c, invoke: lib:acme/one, placement_profiles: {map} }}]"),
            &one_dimension(""),
        )
        .unwrap();
        ["c/build[arch=a]", "c/build[arch=b]"].map(|id| {
            ir.steps
                .iter()
                .find(|s| s.id == id)
                .unwrap()
                .placement_profiles
                .compiled()
                .unwrap()
                .to_vec()
        })
    };
    assert_eq!(
        place(r#"{ build: [p], "build[arch=a]": [q] }"#),
        [vec!["q".to_string()], vec!["p".to_string()]]
    );
    assert_eq!(
        place(r#"{ "build[arch=a]": [q] }"#),
        [vec!["q".to_string()], vec![]]
    );
}

/// A matrix Step placed by an inner invoke's coordinate keys keeps that
/// placement under an outer invoke's list.
#[test]
fn inner_coordinate_placement_survives_an_outer_list() {
    let mut libraries = one_dimension("");
    libraries.installed.extend(installed(&[(
        "acme/outer",
        "github.com/acme/libs//outer.yaml@0",
        "steps:\n  - { id: inner, invoke: lib:acme/one, placement_profiles: { \"build[arch=a]\": [q] } }\n",
    )]));
    let ir = compile_with_libraries(
        "steps: [{ id: c, invoke: lib:acme/outer, placement_profiles: [z] }]",
        &libraries,
    )
    .unwrap();
    let placed = |ir: &PipelineIr, id: &str| {
        ir.steps
            .iter()
            .find(|s| s.id == id)
            .unwrap_or_else(|| panic!("no step {id}"))
            .placement_profiles
            .clone()
    };
    assert_eq!(placed(&ir, "c/inner/build[arch=a]"), vec!["q"]);
    // An instance no inner key names takes the outer invoke's list.
    assert_eq!(placed(&ir, "c/inner/build[arch=b]"), vec!["z"]);

    // An inner plain key wins over the outer list for the rest.
    let mut libraries = one_dimension("");
    libraries.installed.extend(installed(&[(
        "acme/outer",
        "github.com/acme/libs//outer.yaml@0",
        "steps:\n  - { id: inner, invoke: lib:acme/one, placement_profiles: { \"build[arch=a]\": [q], build: [p] } }\n",
    )]));
    let ir = compile_with_libraries(
        "steps: [{ id: c, invoke: lib:acme/outer, placement_profiles: [z] }]",
        &libraries,
    )
    .unwrap();
    assert_eq!(placed(&ir, "c/inner/build[arch=a]"), vec!["q"]);
    assert_eq!(placed(&ir, "c/inner/build[arch=b]"), vec!["p"]);
}

/// The IR version is 4 when a Step reads a matrix sibling as a list or
/// any CEL calls `join`, and as before otherwise; text that only names
/// `join` outside CEL does not raise it.
#[test]
fn ir_version_table() {
    let plain = |env: &str, command: &str| {
        compile(&format!(
            "steps: [{{ id: a, image: alpine, command: {command}, env: {env} }}]"
        ))
        .ir_version
    };
    assert_eq!(plain("[]", "[echo]"), IR_VERSION);
    assert_eq!(plain("[]", "[echo, join]"), IR_VERSION);
    // Text that parses as CEL by accident is not read as CEL: only a
    // `${{ }}` span is, outside the fields that are expressions whole.
    assert_eq!(
        plain("[]", r#"[python, -c, "print(','.join(['a','b']))"]"#),
        IR_VERSION
    );
    assert_eq!(plain(r#"[[SEP, '", ".join(x)']]"#, "[echo]"), IR_VERSION);
    // Fields read whole as expressions: a Step's `when:`, a trigger's
    // `when:`, an input's `validate:`; and a `${{ }}` in
    // `concurrency.group`.
    for (what, yaml) in [
        (
            "step when",
            "steps: [{ id: a, image: alpine, command: [echo], when: \"['a'].join() == 'a'\" }]",
        ),
        (
            "trigger when",
            "on: { push: { when: \"['a'].join() == 'a'\" } }\nsteps: [{ id: a, image: alpine, command: [echo] }]",
        ),
        (
            "input validate",
            "interface: { inputs: [{ name: x, type: string, required: false, default: a, validate: \"[value].join() == 'a'\" }] }\nsteps: [{ id: a, image: alpine, command: [echo] }]",
        ),
        (
            "concurrency group",
            "concurrency: { group: \"g-${{ ['a'].join() }}\" }\nsteps: [{ id: a, image: alpine, command: [echo] }]",
        ),
    ] {
        assert_eq!(compile(yaml).ir_version, IR_VERSION_INSTANCES, "{what}");
    }
    // A trigger's `when:` is evaluated from the file before there is
    // an IR (on every replica, whatever its version): the version only
    // stops an older replica from launching the Run's Steps. The gap is
    // documented, not closed; the compiled version is still 4.
    assert_eq!(
        plain(r#"[[J, '${{ ["a"].join() }}']]"#, "[echo]"),
        IR_VERSION_INSTANCES
    );

    let lib = |steps: &str| matrix_input_lib("[a, b]", "", steps);
    assert_eq!(
        compile_with(&invoke_m("{}"), &lib("")).ir_version,
        IR_VERSION_SCOPED
    );
    assert_eq!(
        compile_with(
            &invoke_m("{}"),
            &lib("  - { id: post, image: alpine, command: [echo], needs: [build], env: [[N, \"${{ size(outputs.build) }}\"]] }\n"),
        )
        .ir_version,
        IR_VERSION_INSTANCES
    );
    // An invoke's `when:` becomes a guard of each Step it inlines.
    assert_eq!(
        compile_with(
            "steps: [{ id: app, invoke: file:.scarab/lib/m.yaml, when: \"['a'].join() == 'a'\" }]",
            &lib(""),
        )
        .ir_version,
        IR_VERSION_INSTANCES
    );
    // A caller's `with:` template that calls `join`.
    assert_eq!(
        compile_with(
            &invoke_m(r#"{ t: "${{ ['a', 'b'].join() }}" }"#),
            &lib("  - { id: post, image: alpine, command: [echo], env: [[T, \"${{ inputs.t }}\"]] }\n"),
        )
        .ir_version,
        IR_VERSION_INSTANCES
    );

    // A Pipeline file's Step that reads its matrix need as a list is 7
    // (ADR-0095 §1); one that reads a leg by its id keeps its version.
    let pipeline = |read: &str| {
        compile(&format!(
            "steps:\n  - {{ id: build, image: alpine, command: [echo], matrix: {{ dimensions: {{ arch: [a, b] }} }} }}\n  - {{ id: post, image: alpine, command: [echo], needs: [build], env: [[N, \"${{{{ {read} }}}}\"]] }}\n"
        ))
        .ir_version
    };
    assert_eq!(pipeline("size(outputs.build)"), IR_VERSION_MATRIX_LISTS);
    assert_eq!(pipeline("size(run.steps.build)"), IR_VERSION_MATRIX_LISTS);
    assert_eq!(pipeline("run.steps['build[arch=a]'].status"), IR_VERSION);
}

/// A field read on a matrix sibling's list is refused, naming the form
/// that reads every instance's result.
#[test]
fn a_field_of_an_instance_list_is_refused() {
    let errs = errors_with(
        &invoke_m("{}"),
        &matrix_input_lib(
            "[a, b]",
            "",
            "  - { id: post, image: alpine, command: [echo], needs: [build], env: [[I, \"${{ outputs.build.image }}\"]] }\n",
        ),
    );
    assert!(
        errs.iter().any(|e| e.contains(
            "reads `outputs.build.image`, but `build` is a matrix Step, so `outputs.build` is \
             a list of its legs, each `{matrix, results, status}`; read \
             `outputs.build.map(i, i.results.image)`"
        )),
        "{errs:?}"
    );
}

/// A Pipeline file's Step that reads its matrix need's legs only by id
/// keeps no list, and the IR version is unchanged (ADR-0095 §1).
#[test]
fn a_pipeline_matrix_step_keeps_per_instance_outputs() {
    let ir = compile(
        r#"
            steps:
              - id: build
                image: alpine
                command: [echo]
                results: [x]
                matrix: { dimensions: { arch: [a, b] } }
              - id: post
                image: alpine
                command: [echo]
                needs: [build]
                env: [[X, '${{ outputs["build[arch=a]"].x }}']]
            "#,
    );
    assert_eq!(ir.ir_version, IR_VERSION);
    assert!(!ir.steps.iter().any(lists_instances));
}

/// A Pipeline file's Step renders its matrix need as the list of its legs
/// in expansion order (ADR-0095 §1): whole, as JSON text; through a macro;
/// one leg by its id, as before; and `run.steps` of the matrix Step.
#[test]
fn a_pipeline_matrix_need_renders_as_a_list() {
    let ir = compile(
        r#"
            steps:
              - id: plan
                image: alpine
                command: [echo]
                results: [changes]
                matrix: { dimensions: { phase: [base, app] } }
              - id: post
                image: alpine
                command: [echo]
                needs: [plan]
                env:
                  - [ALL, "${{ outputs.plan }}"]
                  - [CHANGES, "${{ outputs.plan.map(i, i.results.changes) }}"]
                  - [APP, "${{ outputs['plan[phase=app]'].changes }}"]
                  - [STATUSES, "${{ run.steps.plan.map(i, i.matrix.phase + '=' + i.status).join(',') }}"]
            "#,
    );
    assert_eq!(ir.ir_version, IR_VERSION_MATRIX_LISTS);
    let env: Vec<String> = launch_with_statuses(
        step_by_id(&ir, "post"),
        json!({}),
        json!({
            "plan[phase=app]": { "changes": 2 },
            "plan[phase=base]": { "changes": 0 },
        }),
        json!({ "plan[phase=base]": "succeeded", "plan[phase=app]": "succeeded" }),
    )
    .unwrap()
    .env
    .into_iter()
    .map(|(_, v)| v)
    .collect();
    let all: serde_json::Value = serde_json::from_str(&env[0]).unwrap();
    assert_eq!(
        all,
        json!([
            { "matrix": { "phase": "base" }, "results": { "changes": 0 }, "status": "succeeded" },
            { "matrix": { "phase": "app" }, "results": { "changes": 2 }, "status": "succeeded" },
        ])
    );
    assert_eq!(env[1..], ["[0,2]", "2", "base=succeeded,app=succeeded"]);
}

/// A library invoked by another lists its own matrix Step's instances
/// under its full ids, and renders their results.
#[test]
fn nested_instance_lists_are_namespaced() {
    let libraries = Libraries {
        installed: installed(&[
            (
                "acme/a",
                "github.com/acme/libs//a.yaml@0",
                "steps:\n  - { id: b, invoke: lib:acme/b }\n",
            ),
            (
                "acme/b",
                "github.com/acme/libs//b.yaml@0",
                "steps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix: { dimensions: { arch: [x, y] } }\n  - id: push\n    image: alpine\n    command: [echo]\n    needs: [build]\n    env: [[L, '${{ outputs.build.map(i, i.matrix.arch + \"=\" + i.results.r).join(\",\") }}']]\n",
            ),
        ]),
        ..Default::default()
    };
    let ir = compile_with_libraries("steps: [{ id: a, invoke: lib:acme/a }]", &libraries).unwrap();
    assert_eq!(ir.ir_version, IR_VERSION_INSTANCES);
    let push = ir.steps.iter().find(|s| s.id == "a/b/push").unwrap();
    let results: Results = serde_json::from_value(json!({
        "a/b/build[arch=x]": { "r": "1" },
        "a/b/build[arch=y]": { "r": "2" },
    }))
    .unwrap();
    let rendered = render(
        Templates {
            image: &push.image,
            command: &push.command,
            env: &push.env,
        },
        push.scope.as_ref(),
        &push.matrix_values,
        Facts::Launch {
            params: &BTreeMap::new(),
            declared: &[],
            results: &results,
            statuses: &Default::default(),
            event: &serde_json::Map::new(),
        },
    )
    .unwrap();
    assert_eq!(rendered.env, vec![("L".to_string(), "x=1,y=2".to_string())]);
}

/// Each instance in `outputs.<matrix>` carries its status, so a reader can
/// tell an allowed failure, which publishes no results, from an instance
/// that published none.
#[test]
fn an_instance_list_carries_each_instance_status() {
    let libraries = Libraries {
        installed: installed(&[(
            "acme/b",
            "github.com/acme/libs//b.yaml@0",
            "steps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix: { dimensions: { arch: [x, y] } }\n  - id: push\n    image: alpine\n    command: [echo]\n    needs: [build]\n    env: [[L, '${{ outputs.build.map(i, i.matrix.arch + \"=\" + i.status).join(\",\") }}']]\n",
        )]),
        ..Default::default()
    };
    let ir = compile_with_libraries("steps: [{ id: b, invoke: lib:acme/b }]", &libraries).unwrap();
    let push = ir.steps.iter().find(|s| s.id == "b/push").unwrap();
    let results: Results =
        serde_json::from_value(json!({ "b/build[arch=x]": { "r": "1" } })).unwrap();
    let statuses: StepStatuses = serde_json::from_value(json!({
        "b/build[arch=x]": "succeeded",
        "b/build[arch=y]": "failed",
    }))
    .unwrap();
    let rendered = render(
        Templates {
            image: &push.image,
            command: &push.command,
            env: &push.env,
        },
        push.scope.as_ref(),
        &push.matrix_values,
        Facts::Launch {
            params: &BTreeMap::new(),
            declared: &[],
            results: &results,
            statuses: &statuses,
            event: &serde_json::Map::new(),
        },
    )
    .unwrap();
    assert_eq!(
        rendered.env,
        vec![("L".to_string(), "x=succeeded,y=failed".to_string())]
    );
}

/// An inlined Step's id splits at its last `/` outside a matrix leg's
/// brackets, where a value may hold `/`.
#[test]
fn split_invoke_prefix_ignores_slashes_in_brackets() {
    assert_eq!(
        split_invoke_prefix("app/build[arch=linux/amd64]"),
        Some(("app", "build[arch=linux/amd64]"))
    );
    assert_eq!(
        split_invoke_prefix("a/b/c[x=y/z]"),
        Some(("a/b", "c[x=y/z]"))
    );
    assert_eq!(split_invoke_prefix("x[a=b]/y"), Some(("x[a=b]", "y")));
    assert_eq!(split_invoke_prefix("plain"), None);
}

/// A diagnostic about an instance whose value holds `/` names its invoke
/// (`app`) and its own id (`build[arch=linux/amd64]`), not a piece of
/// the value.
#[test]
fn diagnostics_name_the_invoke_of_a_slash_valued_instance() {
    // A caller's free text reaches the command of an instance.
    let errs = errors_with(
        r#"steps: [{ id: app, invoke: file:.scarab/lib/m.yaml, with: { p: "linux/amd64", t: "${{ event.branch }}" } }]"#,
        &libs(&[(
            ".scarab/lib/m.yaml",
            "interface:\n  inputs:\n    - { name: p, type: string, required: false, default: \"linux/amd64\" }\n    - { name: t, type: string }\nsteps:\n  - id: build\n    image: alpine\n    command: [echo, \"${{ inputs.t }}\"]\n    matrix: { dimensions: { arch: \"${{ inputs.p }}\" } }\n",
        )]),
    );
    let found: Vec<&String> = errs
        .iter()
        .filter(|e| e.contains("`command[1]` reads"))
        .collect();
    assert!(
        found
            .iter()
            .any(|e| e.contains("step `build[arch=linux/amd64]`")
                && e.contains("which step `app` binds with `with.t: ${{ event.branch }}`")),
        "{errs:?}"
    );
    assert!(
        found.iter().all(|e| !e.contains("app/build[arch=linux")),
        "{found:?}"
    );
    // A caller's `with:` template reads an output its need does not
    // declare: the message names the invoke Step.
    let errs = errors_with(
        r#"
            steps:
              - { id: meta, image: alpine, command: [echo], results: [tag] }
              - id: app
                invoke: file:.scarab/lib/m.yaml
                needs: [meta]
                with: { p: "linux/amd64", t: "${{ outputs.meta.nope }}" }
            "#,
        &libs(&[(
            ".scarab/lib/m.yaml",
            "interface:\n  inputs:\n    - { name: p, type: string, required: false, default: \"linux/amd64\" }\n    - { name: t, type: string }\nsteps:\n  - id: build\n    image: alpine\n    command: [echo]\n    env: [[T, \"${{ inputs.t }}\"]]\n    matrix: { dimensions: { arch: \"${{ inputs.p }}\" } }\n",
        )]),
    );
    let found: Vec<&String> = errs
        .iter()
        .filter(|e| e.contains("reads `outputs.meta.nope`"))
        .collect();
    assert!(
        found.iter().any(|e| e.starts_with("step `app`: ")),
        "{errs:?}"
    );
    assert!(found.iter().all(|e| !e.contains("linux")), "{found:?}");
}

/// A list element written as an input read is still not interpolated.
#[test]
fn list_element_input_still_refused() {
    let errs = errors_with(
        &invoke_m("{}"),
        &matrix_input_lib(r#"["${{ inputs.p }}"]"#, "", ""),
    );
    assert!(
        errs.iter().any(|e| e.contains("is not interpolated")),
        "{errs:?}"
    );
}

/// An instance list names each instance by its full id and its own
/// coordinate only: the coordinate of a matrix on the invoke is in the
/// id, not in `matrix`.
#[test]
fn an_instance_list_names_only_its_own_coordinate() {
    let libraries = Libraries {
        installed: installed(&[(
            "acme/l",
            "github.com/acme/libs//l.yaml@0",
            "steps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix: { dimensions: { arch: [a, b] } }\n  - { id: post, image: alpine, command: [echo], needs: [build], env: [[N, \"${{ size(outputs.build) }}\"]] }\n",
        )]),
        ..Default::default()
    };
    let ir = compile_with_libraries(
        "steps: [{ id: c, invoke: lib:acme/l, matrix: { dimensions: { os: [l] } } }]",
        &libraries,
    )
    .unwrap();
    let post = ir.steps.iter().find(|s| s.id.ends_with("/post")).unwrap();
    let listed = post
        .scope
        .iter()
        .flat_map(Scope::chain)
        .find_map(|s| match s.outputs.get("build") {
            Some(OutputSource::Instances(list)) => Some(list.clone()),
            _ => None,
        })
        .expect("the post Step lists the build instances");
    assert_eq!(
        listed
            .iter()
            .map(|i| (i.step.clone(), i.matrix.clone()))
            .collect::<Vec<_>>(),
        ["a", "b"].map(|arch| (
            format!("c[os=l]/build[arch={arch}]"),
            BTreeMap::from([("arch".to_string(), arch.to_string())])
        ))
    );
}

// --- review ruling: ids under an invoke, bounds, brackets, defaults ------

/// A file library `.scarab/lib/b.yaml` with a matrix Step `build` and a
/// `push` that needs it, and a wrapper `.scarab/lib/w.yaml` around it.
fn build_and_push_libs(wrapper: &str) -> BTreeMap<String, String> {
    libs(&[
        (
            ".scarab/lib/b.yaml",
            "steps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix: { dimensions: { arch: [a, b] } }\n  - { id: push, image: alpine, command: [echo], needs: [build] }\n",
        ),
        (".scarab/lib/w.yaml", wrapper),
    ])
}

/// A Step written beside an invoke under that invoke's `<id>/` prefix
/// would take the name of the Steps it inlines (and with it their
/// `needs`, `inputs` and `outputs` reads): refused, written before the
/// invoke or after it, at the Pipeline's level and in a library. An
/// invoke id may equal no other Step's id. Two Pipeline Steps of one id
/// with disjoint matrices, and a `test/unit` id beside no invoke `test`,
/// still compile.
#[test]
fn an_id_under_an_invokes_prefix_is_refused() {
    let taken = |id: &str, prefix: &str, invoke: &str, place: &str| {
        format!(
            "step `{id}`{place}: its id starts with `{prefix}`, the name of the Steps that \
             invoke `{invoke}` inlines; give it another id"
        )
    };
    let authored =
        "{ id: app/build, image: alpine, command: [echo], matrix: { dimensions: { arch: [a] } } }";
    let invoke = "{ id: app, invoke: file:.scarab/lib/b.yaml }";
    let none = "steps: []\n";
    for (yaml, want) in [
        (
            format!("steps: [{invoke}, {authored}]"),
            taken("app/build", "app/", "app", ""),
        ),
        (
            format!("steps: [{authored}, {invoke}]"),
            taken("app/build", "app/", "app", ""),
        ),
        (
            format!("steps: [{invoke}, {{ id: app/x, invoke: file:.scarab/lib/b.yaml }}]"),
            taken("app/x", "app/", "app", ""),
        ),
        (
            format!("steps: [{invoke}, {{ id: app, image: alpine, command: [echo] }}]"),
            "duplicate step id `app`".to_string(),
        ),
        (
            format!("steps: [{{ id: app, image: alpine, command: [echo] }}, {invoke}]"),
            "duplicate step id `app`".to_string(),
        ),
    ] {
        let errs = errors_with(&yaml, &build_and_push_libs(none));
        assert!(
            errs.iter().any(|e| e == &want),
            "{yaml}\nwant {want}\ngot {errs:?}"
        );
    }
    let errs = errors_with(
        "steps: [{ id: w, invoke: file:.scarab/lib/w.yaml }]",
        &build_and_push_libs(
            "steps:\n  - { id: inner, invoke: file:.scarab/lib/b.yaml }\n  - { id: inner/build, image: alpine, command: [echo] }\n",
        ),
    );
    let want = taken(
        "inner/build",
        "inner/",
        "inner",
        " in library `.scarab/lib/w.yaml`",
    );
    assert!(errs.iter().any(|e| e == &want), "{want}\n{errs:?}");

    let ir = compile(
        r#"
            steps:
              - { id: a, image: alpine, command: [echo], matrix: { dimensions: { os: [l] } } }
              - { id: a, image: alpine, command: [echo], matrix: { dimensions: { os: [w] } } }
              - { id: test/unit, image: alpine, command: [echo] }
            "#,
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["a[os=l]", "a[os=w]", "test/unit"]);
    compile_with(
        "steps: [{ id: test2, invoke: file:.scarab/lib/b.yaml }, { id: test/unit, image: alpine, command: [echo] }]",
        &build_and_push_libs(none),
    );
}

/// An input a matrix reads needs a default, so an installed library is
/// checked with real values; without one the library does not install,
/// whether the input is required or not.
#[test]
fn a_matrix_input_without_a_default_is_refused_at_install() {
    for input in [
        "{ name: r, type: string }",
        "{ name: r, type: string, required: false }",
    ] {
        let content = format!(
            "kind: library\ninterface:\n  inputs:\n    - {input}\nsteps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix: {{ dimensions: {{ arch: \"${{{{ inputs.r }}}}\" }} }}\n"
        );
        let errs = check_installed_library("acme/m", &content, &BTreeMap::new()).expect_err(input);
        assert!(
            errs.iter().any(|e| e.contains("default")),
            "{input}: {errs:?}"
        );
        if input.contains("required: false") {
            continue;
        }
        assert!(
            errs.iter().any(|e| e.ends_with(
                "matrix dimension `arch` reads `inputs.r`, which has no default; an input \
                 that a matrix reads needs a default, so the library is checked with real \
                 values when it is installed"
            )),
            "{input}: {errs:?}"
        );
    }
}

/// `join` works in a matrix `exclude` as in any other expression.
#[test]
fn join_in_exclude_removes_an_instance() {
    let ir = compile(
        r#"
            steps:
              - id: build
                image: alpine
                command: [echo]
                matrix:
                  dimensions: { os: [linux], arch: [amd64, arm64] }
                  exclude: ['[os, arch].join("/") == "linux/arm64"']
            "#,
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["build[arch=amd64,os=linux]"]);
}

/// The placement diagnostics are bounded: a map over twice the most
/// Steps a Pipeline compiles to is refused whole; many unknown keys
/// stop at the diagnostic budget; a long list of values is cut.
#[test]
fn placement_diagnostics_are_bounded() {
    let keys = |n: usize| {
        (0..n)
            .map(|i| format!("k{i}: [p]"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let at = |map: String| {
        errors_with(
            &format!("steps: [{{ id: c, invoke: file:.scarab/lib/p.yaml, placement_profiles: {{ {map} }} }}]"),
            &per_step_libs(),
        )
    };
    let limit = 2 * MAX_COMPILED_STEPS;
    let errs = at(keys(limit + 1));
    let want = format!(
        "step `c`: `placement_profiles` has {} keys; the limit is {limit}, twice the most \
         Steps a Pipeline compiles to",
        limit + 1
    );
    assert!(
        errs.iter().any(|e| e == &want),
        "{:?}",
        &errs[..errs.len().min(3)]
    );
    assert!(!errs.iter().any(|e| e.contains("names step `k")));

    let errs = at(keys(1500));
    let unknown = errs.iter().filter(|e| e.contains("names step `k")).count();
    assert!(
        (1..=MAX_INLINE_DIAGNOSTICS).contains(&unknown),
        "{unknown} unknown-key messages"
    );
    assert!(
        errs.iter()
            .any(|e| e.contains(&format!("stopped after {MAX_INLINE_DIAGNOSTICS} problems"))),
        "{:?}",
        errs.last()
    );

    let values: Vec<String> = (0..500).map(|i| format!("v{i}")).collect();
    let errs = errors_with(
        r#"steps: [{ id: c, invoke: file:.scarab/lib/m.yaml, placement_profiles: { "build[arch=nope]": [p] } }]"#,
        &libs(&[(
            ".scarab/lib/m.yaml",
            &format!(
                "steps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix: {{ dimensions: {{ arch: [{}] }} }}\n",
                values.join(", ")
            ),
        )]),
    );
    let msg = errs
        .iter()
        .find(|e| e.contains("names `arch=nope`"))
        .unwrap_or_else(|| panic!("{errs:?}"));
    assert!(msg.len() < 2048, "{} bytes", msg.len());
    assert!(
        msg.ends_with("(its values: v0, v1, v2, v3, v4, v5, v6, v7, v8, v9, and 490 more)"),
        "{msg}"
    );
}

/// `[` and `]` in a step id must pair: an inlined Step's name is split
/// at a `/` outside `[…]`. A paired bracket compiles.
#[test]
fn unpaired_brackets_in_an_id_are_refused() {
    let pair = "`[` and `]` in a step id must pair; Scarab reads `[…]` as a matrix coordinate \
                when it splits an inlined Step's name";
    for (yaml, id) in [
        (
            r#"steps: [{ id: "x[", invoke: file:.scarab/lib/p.yaml }]"#,
            "x[",
        ),
        (
            r#"steps: [{ id: "a]b", image: alpine, command: [echo] }]"#,
            "a]b",
        ),
        (
            r#"steps: [{ id: x, invoke: file:.scarab/lib/p.yaml, matrix: { dimensions: { v: ["a["] } } }]"#,
            "x[v=a[]",
        ),
    ] {
        let errs = errors_with(yaml, &per_step_libs());
        let want = format!("step `{id}`: {pair}");
        assert!(
            errs.iter().any(|e| e == &want),
            "{yaml}\nwant {want}\ngot {errs:?}"
        );
    }
    let ir = compile(r#"steps: [{ id: "build[fast]", image: alpine, command: [echo] }]"#);
    assert_eq!(ir.steps[0].id, "build[fast]");
}

/// A library Step whose own id holds brackets is placed by a plain key
/// spelt as its id.
#[test]
fn a_plain_key_for_a_bracketed_step_id_places_it() {
    let ir = compile_with(
        r#"steps: [{ id: c, invoke: file:.scarab/lib/q.yaml, placement_profiles: { "a[b]": [p] } }]"#,
        &libs(&[(
            ".scarab/lib/q.yaml",
            "steps:\n  - { id: \"a[b]\", image: alpine, command: [echo] }\n  - { id: other, image: alpine, command: [echo] }\n",
        )]),
    );
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    assert_eq!(step("c/a[b]").placement_profiles, vec!["p"]);
    assert!(step("c/other").placement_profiles.is_empty());
}

/// `exclude` reads the values an input gave the dimension.
#[test]
fn exclude_over_input_values() {
    let ir = compile_with(
        &invoke_m(r#"{ p: "a,b,c" }"#),
        &libs(&[(
            ".scarab/lib/m.yaml",
            "interface:\n  inputs:\n    - { name: p, type: string, required: false, default: \"a\" }\nsteps:\n  - id: build\n    image: alpine\n    command: [echo]\n    matrix:\n      dimensions: { arch: \"${{ inputs.p }}\" }\n      exclude: [\"arch == 'b'\"]\n",
        )]),
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["app/build[arch=a]", "app/build[arch=c]"]);
}

/// A need on a matrix Step whose `exclude` removes every combination is
/// refused, naming both Steps: it would fan in to nothing, and a condition
/// over the list would read `[]` (ADR-0095 §2). With no Step needing it,
/// such a matrix Step runs nothing and compiles.
#[test]
fn a_need_on_a_matrix_with_no_instances_is_refused() {
    let tail = "(its `exclude` removes every one); change the `exclude` or remove the need, \
                and to run nothing for some callers of a library, put a `when:` on their invoke";
    let gate = "{ id: approve, needs: [plan], gate: { kind: manual, approve_when: \"outputs['plan[phase=base]'].n == 0\" } }";
    let plan = "{ id: plan, image: alpine, results: [n], matrix: { dimensions: { phase: [base, app] }, exclude: [\"phase != ''\"] } }";
    let e = errors(&format!("steps:\n  - {plan}\n  - {gate}\n"));
    assert_eq!(
        e,
        [format!(
            "step `approve` needs `plan`, whose matrix keeps no combination {tail}"
        )]
    );
    // A library matrix from the caller's `with:`.
    let lib = |exclude: &str| {
        libs(&[(
            ".scarab/lib/m.yaml",
            &format!(
                "interface:\n  inputs:\n    - {{ name: p, type: string, required: false, default: \"dev,prod\" }}\nsteps:\n  - id: plan\n    image: alpine\n    results: [n]\n    matrix:\n      dimensions: {{ env: \"${{{{ inputs.p }}}}\" }}\n      exclude: [\"{exclude}\"]\n  - {{ id: approve, needs: [plan], gate: {{ kind: manual, approve_when: \"outputs.plan.all(i, i.results.n == 0)\" }} }}\n"
            ),
        )])
    };
    let e = errors_with(&invoke_m(r#"{ p: "prod" }"#), &lib("env == 'prod'"));
    assert_eq!(
        e,
        [format!(
            "step `app/approve` needs `app/plan`, whose matrix keeps no combination {tail}"
        )]
    );
    compile_with(&invoke_m(r#"{ p: "dev,prod" }"#), &lib("env == 'prod'"));
    // A matrix on an invoke whose `exclude` removes every copy.
    let e = errors_with(
        "steps:\n  - { id: app, invoke: file:.scarab/lib/m.yaml, matrix: { dimensions: { r: [a] }, exclude: [\"r == 'a'\"] } }\n  - { id: after, image: alpine, needs: [app] }\n",
        &lib("env == 'x'"),
    );
    assert!(
        e.iter().any(|d| d.starts_with(
            "step `after` needs `app`, which runs no Step: its matrix keeps no combination"
        )),
        "{e:?}"
    );
    // A library whose only Step is such an invoke inlines no Step at all.
    let mut nested = lib("env == 'x'");
    nested.extend(libs(&[(
        ".scarab/lib/mid.yaml",
        "steps:\n  - { id: x, invoke: file:.scarab/lib/m.yaml, matrix: { dimensions: { r: [a] }, exclude: [\"r == 'a'\"] } }\n",
    )]));
    let e = errors_with(
        "steps:\n  - { id: deploy, invoke: file:.scarab/lib/mid.yaml }\n  - { id: after, image: alpine, needs: [deploy] }\n",
        &nested,
    );
    assert_eq!(
        e,
        [format!(
            "step `after` needs `deploy`, which runs no Step: a matrix in its library keeps no \
             combination, so it inlines no Step; {}",
            &tail[tail.find("change").unwrap()..]
        )]
    );
    // A Pipeline Step that needs the invoke is told the need it wrote.
    let e = errors_with(
        &format!(
            "{}\n  - {{ id: after, image: alpine, needs: [app] }}\n",
            invoke_m(r#"{ p: "prod" }"#)
                .replace("steps: [", "steps:\n  - ")
                .trim_end_matches(']')
        ),
        &libs(&[(
            ".scarab/lib/m.yaml",
            "interface:\n  inputs:\n    - { name: p, type: string, required: false, default: \"dev\" }\nsteps:\n  - id: plan\n    image: alpine\n    matrix:\n      dimensions: { env: \"${{ inputs.p }}\" }\n      exclude: [\"env == 'prod'\"]\n",
        )]),
    );
    assert!(
        e.iter().any(|d| d.starts_with(
            "step `after` needs `app`, whose step `app/plan` has a matrix that keeps no \
             combination (its `exclude` removes every one), so `app` runs no Step"
        )),
        "{e:?}"
    );
    // No Step needs it: nothing runs for it.
    let ir = compile(&format!(
        "steps:\n  - {plan}\n  - {{ id: other, image: alpine }}\n"
    ));
    assert_eq!(ir.steps.len(), 1);
}

/// A coordinate key may name a subset of the dimensions: it places
/// every instance with those values.
#[test]
fn multi_dimension_subset_key() {
    let ir = compile_with_libraries(
        r#"steps: [{ id: c, invoke: lib:acme/m, placement_profiles: { "build[os=l]": [p] } }]"#,
        &placement_libraries(),
    )
    .unwrap();
    for (id, want) in [
        ("c/build[arch=a,os=l]", vec!["p"]),
        ("c/build[arch=b,os=l]", vec!["p"]),
        ("c/build[arch=a,os=w]", vec![]),
        ("c/build[arch=b,os=w]", vec![]),
    ] {
        let s = ir.steps.iter().find(|s| s.id == id).unwrap();
        assert_eq!(s.placement_profiles, want, "{id}");
    }
}

/// The hint for a plain key that is a matrix value names every
/// coordinate that holds it, joined by ` or `.
#[test]
fn hint_lists_every_matching_coordinate() {
    let errs = errors_with(
        "steps: [{ id: c, invoke: file:.scarab/lib/h.yaml, placement_profiles: { x: [p] } }]",
        &libs(&[(
            ".scarab/lib/h.yaml",
            "steps:\n  - { id: b1, image: alpine, command: [echo], matrix: { dimensions: { arch: [x, y] } } }\n  - { id: b2, image: alpine, command: [echo], matrix: { dimensions: { arch: [x] } } }\n",
        )]),
    );
    let want = "step `c`: `placement_profiles` names step `x`, which library \
                `.scarab/lib/h.yaml` does not have; to place one instance of a matrix Step, \
                write its coordinate: `b1[arch=x]` or `b2[arch=x]`";
    assert!(errs.iter().any(|e| e == want), "{errs:?}");
}

/// A dimension is a list or text: a number or a map does not parse,
/// and the message says what it may be.
#[test]
fn matrix_dimension_rejects_a_map_or_number() {
    for dim in ["3", "{ a: b }"] {
        let msg = parse_error(&format!(
            "steps: [{{ id: s, image: alpine, command: [echo], matrix: {{ dimensions: {{ arch: {dim} }} }} }}]"
        ));
        assert!(
            msg.contains(
                "a list of matrix values, or (in a library) `${{ inputs.<name> }}` to take \
                 them from an input"
            ),
            "{dim}: {msg}"
        );
    }
}
