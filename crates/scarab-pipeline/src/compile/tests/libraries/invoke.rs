//! Inlining `invoke:` steps, naming the libraries they call, and refusing a
//! library whose `requires:` leaves out this Scarab version.

use crate::compile::limits::MAX_INVOKE_DEPTH;
use crate::compile::tests::{
    as_library, compile, compile_with, errors, errors_with, installed, library_errors, libs,
    parse_error, raw_libs,
};
use crate::compile::{
    check_installed_library, compile_with_libraries, compile_yaml_with_libs, is_library, Libraries,
};
use crate::ir::{library_name_error, library_name_last_part, requires_refusal_on, PipelineIr};
use crate::step::{sha256_hex, OriginEntry, OriginKind};
use std::collections::BTreeMap;

#[test]
fn invoke_inlines_library_steps_namespaced_and_rewrites_the_seam() {
    let lib = r#"
            steps:
              - { id: build, image: rust }
              - { id: test, image: rust, needs: [build] }
        "#;
    let ir = compile_with(
        r#"
            steps:
              - { id: checkout, image: busybox }
              - { id: ci, invoke: file:.scarab/lib/ci.yaml, needs: [checkout] }
              - { id: publish, image: busybox, needs: [ci] }
            "#,
        &libs(&[(".scarab/lib/ci.yaml", lib)]),
    );

    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    // Library steps are inlined, id-namespaced by the invoke-step id; no
    // invoke step survives.
    assert!(ids.contains(&"ci/build"));
    assert!(ids.contains(&"ci/test"));
    assert!(!ids.contains(&"ci"), "the invoke step itself is gone");
    assert!(ir.steps.iter().all(|s| !s.is_invoke()));

    // Entry seam: the library root inherits the invoke step's upstream.
    let build = ir.steps.iter().find(|s| s.id == "ci/build").unwrap();
    assert_eq!(build.needs.0, vec!["checkout".to_string()]);
    // Internal edge is namespaced.
    let test = ir.steps.iter().find(|s| s.id == "ci/test").unwrap();
    assert_eq!(test.needs.0, vec!["ci/build".to_string()]);
    // Exit seam: `needs: [ci]` resolves to the library's leaf (`ci/test`).
    let publish = ir.steps.iter().find(|s| s.id == "publish").unwrap();
    assert_eq!(publish.needs.0, vec!["ci/test".to_string()]);

    // The result is a single valid flat DAG that round-trips.
    let back: PipelineIr = serde_json::from_str(&serde_json::to_string(&ir).unwrap()).unwrap();
    assert_eq!(ir, back);
}

#[test]
fn inlined_steps_and_gates_carry_their_origin_chain_outermost_first() {
    let outer = r#"
            steps:
              - { id: approve, gate: manual }
              - { id: db, invoke: file:.scarab/lib/db.yaml, needs: [approve] }
        "#;
    let inner = "steps: [{ id: migrate, image: busybox }]";
    let ir = compile_with(
        r#"
            steps:
              - { id: checkout, image: busybox }
              - { id: deploy, invoke: file:./.scarab/lib/deploy.yaml, needs: [checkout] }
            "#,
        &libs(&[
            (".scarab/lib/deploy.yaml", outer),
            (".scarab/lib/db.yaml", inner),
        ]),
    );
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    let file = |name: &str, src: &str| OriginEntry {
        kind: OriginKind::File,
        name: name.to_string(),
        source: None,
        content_hash: sha256_hex(as_library(src).as_bytes()),
    };

    assert!(
        step("checkout").origin.is_empty(),
        "written in the file itself"
    );
    // A gate inlined from a library carries the library too.
    assert_eq!(
        step("deploy/approve").origin,
        vec![file(".scarab/lib/deploy.yaml", outer)]
    );
    assert_eq!(
        step("deploy/db/migrate").origin,
        vec![
            file(".scarab/lib/deploy.yaml", outer),
            file(".scarab/lib/db.yaml", inner)
        ]
    );
    // SHA-256 of the source text, as `sha256sum` prints it.
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    // Stored IR keeps it.
    let back: PipelineIr = serde_json::from_str(&serde_json::to_string(&ir).unwrap()).unwrap();
    assert_eq!(ir, back);
}

#[test]
fn an_authored_origin_is_a_compile_error_in_the_file_or_a_library() {
    let spoof =
        "origin: [{ kind: library, name: x, source: github.com/acme/ok, content_hash: '00' }]";
    let top = format!("steps: [{{ id: a, image: busybox, {spoof} }}]");
    let errs = errors_with(&top, &BTreeMap::new());
    assert!(
        errs.iter()
            .any(|e| e.contains("step `a`") && e.contains("`origin` is written by the compiler")),
        "{errs:?}"
    );

    let lib = format!("steps: [{{ id: b, image: busybox, {spoof} }}]");
    let errs = errors_with(
        "steps: [{ id: ci, invoke: file:.scarab/lib/ci.yaml }]",
        &libs(&[(".scarab/lib/ci.yaml", &lib)]),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("step `b` in library `.scarab/lib/ci.yaml`")
                && e.contains("`origin` is written by the compiler")),
        "{errs:?}"
    );
}

#[test]
fn invoke_seam_fans_multiple_roots_and_leaves() {
    // A library with two roots and two leaves (a diamond with split ends).
    let lib = r#"
            steps:
              - { id: a, image: busybox }
              - { id: b, image: busybox }
              - { id: c, image: busybox, needs: [a, b] }
              - { id: d, image: busybox, needs: [a] }
        "#;
    let ir = compile_with(
        r#"
            steps:
              - { id: prep, image: busybox }
              - { id: mod, invoke: file:.scarab/lib/x.yaml, needs: [prep] }
              - { id: after, image: busybox, needs: [mod] }
            "#,
        &libs(&[(".scarab/lib/x.yaml", lib)]),
    );
    // Both roots (a, b) inherit `prep`.
    for root in ["mod/a", "mod/b"] {
        let s = ir.steps.iter().find(|s| s.id == root).unwrap();
        assert_eq!(s.needs.0, vec!["prep".to_string()], "{root} inherits prep");
    }
    // Both leaves (c, d — nothing inside needs them) anchor the exit seam.
    let after = ir.steps.iter().find(|s| s.id == "after").unwrap();
    assert_eq!(
        after.needs.0,
        vec!["mod/c".to_string(), "mod/d".to_string()]
    );
}

#[test]
fn invoke_composes_with_a_matrix_inside_the_library() {
    // matrix × invoke is a follow-up, but a matrix *inside* the library must
    // expand normally after inlining.
    let lib = r#"
            steps:
              - id: build
                image: rust
                matrix: { dimensions: { os: [linux, mac] } }
        "#;
    let ir = compile_with(
        "steps: [{ id: ci, invoke: file:.scarab/lib/m.yaml }]",
        &libs(&[(".scarab/lib/m.yaml", lib)]),
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert!(ids.contains(&"ci/build[os=linux]"));
    assert!(ids.contains(&"ci/build[os=mac]"));
    assert!(ir.steps.iter().all(|s| s.matrix.is_none()));
}

#[test]
fn invoke_chains_through_the_seam() {
    // An invoke step whose `needs` is another invoke step resolves across
    // both seams (second-pass rewrite).
    let a = "steps: [{ id: x, image: busybox }]";
    let b = "steps: [{ id: y, image: busybox }]";
    let ir = compile_with(
        r#"
            steps:
              - { id: first, invoke: file:.scarab/lib/a.yaml }
              - { id: second, invoke: file:.scarab/lib/b.yaml, needs: [first] }
            "#,
        &libs(&[(".scarab/lib/a.yaml", a), (".scarab/lib/b.yaml", b)]),
    );
    let y = ir.steps.iter().find(|s| s.id == "second/y").unwrap();
    assert_eq!(
        y.needs.0,
        vec!["first/x".to_string()],
        "second's root chains onto first's leaf"
    );
}

#[test]
fn invoke_rejects_absolute_traversal_and_cross_repo_paths() {
    let lib = "steps: [{ id: a, image: busybox }]";
    let l = libs(&[(".scarab/lib/a.yaml", lib)]);
    for (path, needle) in [
        ("/etc/passwd", "no leading `/`"),
        ("../secrets.yaml", "escape the repo"),
        (".scarab/../../x.yaml", "escape the repo"),
        ("github.com/org/repo//lib@sha", "cross-repo"),
        ("https://evil.example/x.yaml", "cross-repo"),
    ] {
        let yaml = format!("steps: [{{ id: s, invoke: \"file:{path}\" }}]");
        let errs = errors_with(&yaml, &l);
        assert!(
            errs.iter().any(|e| e.contains(needle)),
            "path {path} should be rejected with `{needle}`, got {errs:?}"
        );
    }
}

#[test]
fn invoke_of_a_missing_library_is_a_diagnostic_not_a_panic() {
    let errs = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/absent.yaml }]",
        &BTreeMap::new(),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("no library found at `.scarab/lib/absent.yaml`")),
        "got {errs:?}"
    );
}

#[test]
fn nested_invoke_inlines_recursively_with_deep_namespacing() {
    // deploy.yaml invokes db.yaml (as step `db`); db.yaml has a `migrate`
    // step. Top-level invokes deploy.yaml as step `deploy`.
    let db = r#"
            steps:
              - { id: migrate, image: postgres }
        "#;
    let deploy = r#"
            steps:
              - { id: db, invoke: file:.scarab/lib/db.yaml }
              - { id: app, image: busybox, needs: [db] }
        "#;
    let ir = compile_with(
        "steps: [{ id: deploy, invoke: file:.scarab/lib/deploy.yaml }]",
        &libs(&[
            (".scarab/lib/deploy.yaml", deploy),
            (".scarab/lib/db.yaml", db),
        ]),
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    // Two levels of namespacing compose: `deploy` / `db` / `migrate`.
    assert!(ids.contains(&"deploy/db/migrate"), "got {ids:?}");
    assert!(ids.contains(&"deploy/app"), "got {ids:?}");
    // The inner seam survives the outer inline: `app` depends on db's leaf.
    let app = ir.steps.iter().find(|s| s.id == "deploy/app").unwrap();
    assert_eq!(app.needs.0, vec!["deploy/db/migrate".to_string()]);
    assert!(ir.steps.iter().all(|s| !s.is_invoke()));
}

#[test]
fn a_direct_invoke_cycle_is_rejected() {
    // A library that invokes itself.
    let selfref = "steps: [{ id: loop, invoke: file:.scarab/lib/self.yaml }]";
    let errs = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/self.yaml }]",
        &libs(&[(".scarab/lib/self.yaml", selfref)]),
    );
    assert!(
        errs.iter().any(|e| e.contains("invoke cycle detected")
            && e.contains("file:.scarab/lib/self.yaml -> file:.scarab/lib/self.yaml")),
        "got {errs:?}"
    );
}

#[test]
fn an_indirect_invoke_cycle_is_rejected_with_its_path() {
    // a -> b -> a.
    let a = "steps: [{ id: x, invoke: file:.scarab/lib/b.yaml }]";
    let b = "steps: [{ id: y, invoke: file:.scarab/lib/a.yaml }]";
    let errs = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml }]",
        &libs(&[(".scarab/lib/a.yaml", a), (".scarab/lib/b.yaml", b)]),
    );
    assert!(
        errs.iter().any(|e| e.contains("invoke cycle detected")
            && e.contains(
                "file:.scarab/lib/a.yaml -> file:.scarab/lib/b.yaml -> file:.scarab/lib/a.yaml"
            )),
        "got {errs:?}"
    );
}

#[test]
fn a_diamond_of_invokes_is_not_a_cycle() {
    // top invokes A and B, both invoke C — C appears twice but on separate
    // DFS paths, so it must NOT be rejected as a cycle.
    let c = "steps: [{ id: leaf, image: busybox }]";
    let a = "steps: [{ id: x, invoke: file:.scarab/lib/c.yaml }]";
    let b = "steps: [{ id: y, invoke: file:.scarab/lib/c.yaml }]";
    let ir = compile_with(
        r#"
            steps:
              - { id: pa, invoke: file:.scarab/lib/a.yaml }
              - { id: pb, invoke: file:.scarab/lib/b.yaml }
            "#,
        &libs(&[
            (".scarab/lib/a.yaml", a),
            (".scarab/lib/b.yaml", b),
            (".scarab/lib/c.yaml", c),
        ]),
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert!(
        ids.contains(&"pa/x/leaf") && ids.contains(&"pb/y/leaf"),
        "got {ids:?}"
    );
}

#[test]
fn invoke_nesting_respects_the_depth_cap() {
    // Build a chain lib0 -> lib1 -> ... where libN invokes lib(N+1). The top
    // pipeline invokes lib0, so a chain of length L nests L levels deep.
    fn chain(len: usize) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        for i in 0..len {
            let src = if i + 1 < len {
                format!(
                    "kind: library\nsteps: [{{ id: s{i}, invoke: file:.scarab/lib/l{}.yaml }}]",
                    i + 1
                )
            } else {
                format!("kind: library\nsteps: [{{ id: s{i}, image: busybox }}]")
            };
            m.insert(format!(".scarab/lib/l{i}.yaml"), src);
        }
        m
    }
    let top = "steps: [{ id: t, invoke: file:.scarab/lib/l0.yaml }]";

    // At the cap (stack never reaches MAX_INVOKE_DEPTH before the leaf) it
    // compiles; one deeper is rejected.
    let ok = compile_yaml_with_libs(top, &chain(MAX_INVOKE_DEPTH));
    assert!(ok.is_ok(), "a chain at the cap compiles: {ok:?}");

    let too_deep = errors_with(top, &chain(MAX_INVOKE_DEPTH + 1));
    assert!(
        too_deep.iter().any(|e| e.contains("exceeds the depth cap")),
        "got {too_deep:?}"
    );
}

#[test]
fn library_names_follow_one_rule() {
    for good in [
        "thulasi-ram/clone",
        "acme::scarab-libs::deploy-helm",
        "deploy",
        "acme::platform/helm",
        "_x.y-z",
        &"x".repeat(255),
    ] {
        assert_eq!(library_name_error(good), None, "{good}");
    }
    for bad in [
        "",
        "acme:x",
        "::x",
        "x::",
        "x/",
        "/x",
        "a b",
        "-x",
        ".x",
        "a::.b",
        "a${x}",
        "a//b",
        "a::::b",
        ":",
        ":::",
        "a:::b",
        "a\tb",
        "a\"b",
        "a'b",
        "a@b",
        "a#b",
        "a%b",
        "a?b",
        "a\\b",
        "a~b",
        "a,b",
        "a{b",
        "caf\u{e9}",
        &"x".repeat(256),
    ] {
        assert!(library_name_error(bad).is_some(), "{bad:?}");
    }
    assert_eq!(library_name_last_part("scarab-ci::source::clone"), "clone");
    assert_eq!(library_name_last_part("acme::platform/clone"), "clone");
    assert_eq!(library_name_last_part("acme/x::clone"), "clone");
    assert_eq!(library_name_last_part("clone"), "clone");
}

#[test]
fn invoke_targets_are_refused_with_a_reason() {
    let libraries = Libraries {
        files: libs(&[(".scarab/lib/a.yaml", "steps: [{ id: a, image: busybox }]")]),
        installed: BTreeMap::new(),
        plugin_gates: Default::default(),
        unusable_plugins: Default::default(),
    };
    for (target, needle) in [
        (
            ".scarab/lib/a.yaml",
            "`invoke: .scarab/lib/a.yaml` needs a prefix: write `invoke: file:.scarab/lib/a.yaml`",
        ),
        ("../a.yaml", "needs a prefix: `file:<path>`, `lib:<name>`"),
        ("https://evil.example/x.yaml", "unknown prefix `https:`"),
        ("git:acme/x", "unknown prefix `git:`"),
        ("url:https://evil.example/x.yaml", "`url:` is reserved"),
        ("file:", "must not be empty"),
        ("lib:", "must be `lib:<name>`"),
        ("lib:acme:x", "must be `lib:<name>`"),
        ("lib:/x", "must be `lib:<name>`"),
        ("lib:x/", "must be `lib:<name>`"),
        ("lib:::x", "must be `lib:<name>`"),
        ("lib:a//b", "must be `lib:<name>`"),
        ("lib:-acme/x", "must be `lib:<name>`"),
        ("lib:acme/.x", "must be `lib:<name>`"),
        ("lib:a::.b", "must be `lib:<name>`"),
        ("lib:ac me/x", "must be `lib:<name>`"),
        ("lib:a${x}", "must be `lib:<name>`"),
        ("lib:acme", "`lib:acme` is not installed in this org"),
        (
            "lib:acme::x::y",
            "`lib:acme::x::y` is not installed in this org",
        ),
        (
            "lib:acme/missing",
            "`lib:acme/missing` is not installed in this org",
        ),
        ("plugin:argocd", "must be `plugin:<installation>/<gate>`"),
        (
            "plugin:argocd/wait-live",
            "is not a gate of a plugin installed in this org",
        ),
    ] {
        let errs = library_errors(
            &format!("steps: [{{ id: s, invoke: \"{target}\" }}]"),
            &libraries,
        );
        assert!(
            errs.iter()
                .any(|e| e.starts_with("step `s`: ") && e.contains(needle)),
            "`{target}` should be refused with `{needle}`, got {errs:?}"
        );
    }
    // `gate:` belongs to a plugin gate only.
    for gate in ["gate: { expires_after: 60 }", "gate: manual"] {
        let errs = library_errors(
            &format!("steps: [{{ id: s, invoke: file:.scarab/lib/a.yaml, {gate} }}]"),
            &libraries,
        );
        assert!(
            errs.iter()
                .any(|e| e
                    == "step `s`: `gate:` is allowed on an invoke step only for a `plugin:` gate"),
            "{gate}: {errs:?}"
        );
    }
}

#[test]
fn an_invoke_step_refuses_each_field_it_cannot_carry() {
    let l = libs(&[(".scarab/lib/a.yaml", "steps: [{ id: a, image: busybox }]")]);
    for (field, yaml) in [
        ("image", "image: busybox"),
        ("command", "command: [echo]"),
        ("env", "env: [[A, b]]"),
        ("secrets", "secrets: [TOKEN]"),
        ("security", "security: {}"),
        ("artifacts", "artifacts: ['*.tar']"),
        ("inputs", "inputs: []"),
        ("outputs", "outputs: [dist]"),
        ("cache", "cache: { key: [Cargo.lock], dirs: [target] }"),
        ("retry", "retry: { on: failure, max: 2 }"),
        ("allow_failure", "allow_failure: { exit_codes: [1] }"),
        ("check_lane", "check_lane: advisory"),
        ("k8s_overlay", "k8s_overlay: { spec: {} }"),
        ("services", "services: [{ image: postgres:16 }]"),
        ("uses", "uses: [db]"),
        ("results", "results: [v]"),
    ] {
        let errs = errors_with(
            &format!("steps: [{{ id: s, invoke: file:.scarab/lib/a.yaml, {yaml} }}]"),
            &l,
        );
        assert!(
            errs.iter()
                .any(|e| e.contains(&format!("step `s`: an invoke step cannot set `{field}`"))),
            "`{field}` should be refused, got {errs:?}"
        );
    }
    // The fields it carries compile.
    compile_with(
        r#"
            steps:
              - { id: pre, image: busybox }
              - id: s
                invoke: file:.scarab/lib/a.yaml
                needs: [pre]
                matrix: { dimensions: { r: [eu, us] } }
                when: "true"
                deploy: true
                timeout: 60
                resources: { cpu_millis: 100 }
                placement_profiles: [big]
            "#,
        &l,
    );
}

#[test]
fn a_library_file_is_not_a_pipeline() {
    // Compiled on its own, a library names the way to use it.
    let errs = errors("kind: library\nsteps: [{ id: a, image: busybox }]");
    assert!(
        errs.iter()
            .any(|e| e.contains("cannot run as a Pipeline")
                && e.contains("`invoke: file:<its path>`")),
        "{errs:?}"
    );
    assert!(is_library("kind: library\nsteps: []"));
    assert!(!is_library("steps: []"));
    // A file that does not parse is not a library here; the compile says why.
    assert!(!is_library("steps: ["));
    // `library` is the only kind.
    assert!(parse_error("kind: pipeline\nsteps: []").contains("unknown variant"));

    // Every invoke target is marked as a library.
    let errs = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml }]",
        &raw_libs(&[(".scarab/lib/a.yaml", "steps: [{ id: a, image: busybox }]")]),
    );
    assert!(
        errs.iter()
            .any(|e| e
                .contains("`file:.scarab/lib/a.yaml` is not a library; add `kind: library` to it")),
        "{errs:?}"
    );
    // A library has no triggers.
    let errs = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml }]",
        &libs(&[(
            ".scarab/lib/a.yaml",
            "on: { push: {} }\nsteps: [{ id: a, image: busybox }]",
        )]),
    );
    assert!(
        errs.iter().any(|e| e.contains("has `on:` triggers")),
        "{errs:?}"
    );
}

// --- `requires:`: the Scarab versions a library works with ---------------

const THIS: &str = env!("CARGO_PKG_VERSION");

/// A Pipeline that invokes the library `target` as Step `b`.
fn caller(target: &str) -> String {
    format!(
        "steps:\n  - {{ id: a, image: busybox, command: [echo] }}\n  - {{ id: b, invoke: \"{target}\", needs: [a] }}\n"
    )
}

/// A library that requires `range`, followed by syntax no Scarab knows: an
/// unknown top-level key and an unknown Step field.
fn newer_library(range: &str) -> String {
    format!(
        "kind: library\nrequires:\n  scarab: \"{range}\"\nfrom_the_future: true\nsteps:\n  - {{ id: s, image: busybox, command: [echo], registry_auth: {{ when: later }}, new_field: 1 }}\n"
    )
}

#[test]
fn a_file_library_out_of_range_is_refused_by_version_before_its_syntax() {
    let errs = errors_with(
        &caller("file:.scarab/lib/new.yaml"),
        &libs(&[(".scarab/lib/new.yaml", &newer_library(">=999.0.0"))]),
    );
    assert_eq!(
        errs,
        vec![format!(
            "step `b`: library `.scarab/lib/new.yaml` needs Scarab >=999.0.0; this Scarab is \
             {THIS}"
        )]
    );

    // A caller that reads the library's outputs gets the same one message:
    // nothing else is said about a library refused by version.
    let reader = format!(
        "{}  - {{ id: c, image: busybox, needs: [b], env: [[TAG, \"${{{{ outputs.b.tag }}}}\"]], command: [echo] }}\n",
        caller("file:.scarab/lib/new.yaml")
    );
    for interface in [
        "interface: { outputs: [tag] }",
        "interface: { outputs: [tag], future_key: 1 }",
    ] {
        let newer = newer_library(">=999.0.0").replace(
            "from_the_future: true\n",
            &format!("from_the_future: true\n{interface}\n"),
        );
        let errs = errors_with(&reader, &libs(&[(".scarab/lib/new.yaml", &newer)]));
        assert_eq!(
            errs,
            vec![format!(
                "step `b`: library `.scarab/lib/new.yaml` needs Scarab >=999.0.0; this Scarab \
                 is {THIS}"
            )],
            "{interface}"
        );
    }
}

#[test]
fn an_installed_library_out_of_range_is_refused_by_version_before_its_syntax() {
    let libraries = Libraries {
        files: BTreeMap::new(),
        installed: installed(&[(
            "acme::libs::new",
            "github.com/acme/libs//new.yaml@1111111111111111111111111111111111111111",
            &newer_library(">=0.0.1, <0.0.2"),
        )]),
        plugin_gates: Default::default(),
        unusable_plugins: Default::default(),
    };
    let errs = library_errors(&caller("lib:acme::libs::new"), &libraries);
    assert_eq!(
        errs,
        vec![format!(
            "step `b`: library `lib:acme::libs::new` needs Scarab >=0.0.1, <0.0.2; this Scarab \
             is {THIS}"
        )]
    );
}

#[test]
fn installing_a_library_out_of_range_names_it_and_both_versions() {
    let errs = check_installed_library(
        "acme::libs::new",
        &newer_library(">=999.0.0"),
        &BTreeMap::new(),
    )
    .unwrap_err();
    assert_eq!(
        errs,
        vec![format!(
            "library `acme::libs::new` needs Scarab >=999.0.0; this Scarab is {THIS}"
        )]
    );
}

#[test]
fn a_library_in_range_or_with_no_requires_compiles() {
    let in_range = "kind: library\nrequires:\n  scarab: \">=0.0.1, <999\"\nsteps:\n  - { id: s, image: busybox, command: [echo] }\n";
    let exact = format!(
        "kind: library\nrequires: {{ scarab: \"={THIS}\" }}\nsteps:\n  - {{ id: s, image: busybox, command: [echo] }}\n"
    );
    let none = "kind: library\nsteps:\n  - { id: s, image: busybox, command: [echo] }\n";
    for lib in [in_range, exact.as_str(), none] {
        let ir = compile_with(
            &caller("file:.scarab/lib/l.yaml"),
            &libs(&[(".scarab/lib/l.yaml", lib)]),
        );
        assert!(ir.steps.iter().any(|s| s.id == "b/s"), "{lib}");
        assert_eq!(
            serde_json::to_value(&ir).unwrap().get("requires"),
            None,
            "the compiled IR carries no `requires`"
        );
        check_installed_library("acme::libs::l", lib, &BTreeMap::new())
            .unwrap_or_else(|e| panic!("{lib}: {e:?}"));
    }
}

#[test]
fn a_bad_requires_is_a_compile_error() {
    let cases = [
        (
            "requires: { scarab: \"not a version\" }",
            "has `requires.scarab: not a version`, which is not a version requirement",
        ),
        (
            "requires: { scarab: 0.14 }",
            "has a `requires.scarab` that is not a string",
        ),
        (
            "requires: { scarab: \">=0.0.1\", plugins: { argocd: \">=1\" } }",
            "has `requires.plugins`, which Scarab does not know; the only key is `scarab`",
        ),
        (
            "requires: \">=0.0.1\"",
            "has a `requires` that is not a map",
        ),
    ];
    for (requires, want) in cases {
        let lib = format!(
            "kind: library\n{requires}\nsteps:\n  - {{ id: s, image: busybox, command: [echo] }}\n"
        );
        let errs = errors_with(
            &caller("file:.scarab/lib/l.yaml"),
            &libs(&[(".scarab/lib/l.yaml", &lib)]),
        );
        assert_eq!(errs.len(), 1, "{requires}: {errs:?}");
        assert!(
            errs[0].starts_with("step `b`: library `.scarab/lib/l.yaml` ")
                && errs[0].contains(want),
            "{requires}: {errs:?}"
        );
        let installs =
            check_installed_library("acme::libs::l", &lib, &BTreeMap::new()).unwrap_err();
        assert!(
            installs.len() == 1
                && installs[0].starts_with("library `acme::libs::l` ")
                && installs[0].contains(want),
            "{requires}: {installs:?}"
        );
    }
}

#[test]
fn the_version_refusal_comes_before_an_unknown_key_under_requires() {
    let lib = "kind: library\nrequires: { scarab: \">=999\", plugins: {} }\nsteps:\n  - { id: s, image: busybox, command: [echo] }\n";
    let errs = errors_with(
        &caller("file:.scarab/lib/l.yaml"),
        &libs(&[(".scarab/lib/l.yaml", lib)]),
    );
    assert_eq!(
        errs,
        vec![format!(
            "step `b`: library `.scarab/lib/l.yaml` needs Scarab >=999; this Scarab is {THIS}"
        )]
    );
}

#[test]
fn a_pipeline_cannot_set_requires() {
    let yaml = "requires: { scarab: \">=0.0.1\" }\nsteps:\n  - { id: a, image: busybox, command: [echo] }\n";
    match compile_with_libraries(yaml, &Libraries::default()) {
        Err(crate::diagnostic::PipelineError::Validation(d)) => assert!(
            d.len() == 1 && d[0].contains("only a library sets `requires`"),
            "{d:?}"
        ),
        other => panic!("expected a validation error, got {other:?}"),
    }
    // A Pipeline with none is unchanged.
    compile("steps:\n  - { id: a, image: busybox, command: [echo] }\n");
    // An unknown top-level key stays a parse error.
    assert!(parse_error("from_the_future: 1\nsteps: []\n").contains("from_the_future"));
}

#[test]
fn a_long_requires_key_or_range_is_quoted_cut_short() {
    // libyaml refuses a key longer than 1024 bytes; a value has no limit.
    let key = "k".repeat(1_000);
    let long = "x".repeat(2_000);
    let many = format!(">=999.0.0{}", ", >=0.0.1".repeat(200));
    for requires in [
        format!("requires: {{ scarab: \">=0.0.1\", {key}: 1 }}"),
        format!("requires: {{ scarab: \"{long}\" }}"),
        format!("requires: {{ scarab: \"{many}\" }}"),
    ] {
        let lib = format!(
            "kind: library\n{requires}\nsteps:\n  - {{ id: s, image: busybox, command: [echo] }}\n"
        );
        let errs = errors_with(
            &caller("file:.scarab/lib/l.yaml"),
            &libs(&[(".scarab/lib/l.yaml", &lib)]),
        );
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(
            errs[0].len() < 400 && errs[0].contains('…'),
            "{} bytes: {}",
            errs[0].len(),
            errs[0]
        );
        let installs =
            check_installed_library("acme::libs::l", &lib, &BTreeMap::new()).unwrap_err();
        assert!(
            installs[0].len() < 400 && installs[0].contains('…'),
            "{}",
            installs[0]
        );
    }
}

/// A pre-release build counts as its release: `0.14.0-rc.1` accepts a
/// library that requires `>=0.14.0`, and still refuses one that requires a
/// later release. The message names the build's own version.
#[test]
fn a_pre_release_build_counts_as_its_release() {
    let lib =
        |range: &str| format!("kind: library\nrequires: {{ scarab: \"{range}\" }}\nsteps: []\n");
    assert_eq!(requires_refusal_on(&lib(">=0.14.0"), "0.14.0-rc.1"), None);
    assert_eq!(requires_refusal_on(&lib(">=0.14, <2"), "0.14.0-rc.1"), None);
    assert_eq!(
        requires_refusal_on(&lib(">=0.14.1"), "0.14.0-rc.1").as_deref(),
        Some("needs Scarab >=0.14.1; this Scarab is 0.14.0-rc.1")
    );
    // A release is unchanged.
    assert_eq!(requires_refusal_on(&lib(">=0.14.0"), "0.14.0"), None);
    assert_eq!(
        requires_refusal_on(&lib(">=0.14.0"), "0.13.2").as_deref(),
        Some("needs Scarab >=0.14.0; this Scarab is 0.13.2")
    );
}
