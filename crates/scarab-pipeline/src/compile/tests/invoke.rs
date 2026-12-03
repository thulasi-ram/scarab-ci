//! Inlining `invoke:` steps and naming the libraries they call.

use super::{
    as_library, compile_with, errors, errors_with, library_errors, libs, parse_error, raw_libs,
};
use crate::compile::limits::MAX_INVOKE_DEPTH;
use crate::compile::{compile_yaml_with_libs, is_library, Libraries};
use crate::ir::{library_name_error, library_name_last_part, PipelineIr};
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
    // `gate_expires_after` belongs to a plugin gate only.
    let errs = library_errors(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml, gate_expires_after: 60 }]",
        &libraries,
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("`gate_expires_after` is allowed on an invoke step only")),
        "{errs:?}"
    );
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
        ("gate", "gate: manual"),
        ("gate_after", "gate_after: 5"),
        ("artifacts", "artifacts: ['*.tar']"),
        ("inputs", "inputs: []"),
        ("outputs", "outputs: [dist]"),
        ("cache", "cache: { key: [Cargo.lock], dirs: [target] }"),
        ("retry", "retry: { on: failure, max: 2 }"),
        ("allow_failure", "allow_failure: { exit_codes: [1] }"),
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
