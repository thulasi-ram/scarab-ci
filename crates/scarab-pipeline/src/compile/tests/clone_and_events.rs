//! The clone library, forge tokens, and event values in templates.

use super::{compile, errors, installed, library_errors, with_clone};
use crate::compile::{compile_with_libraries, Libraries};
use crate::ir::is_clone_library;
use crate::render::{Facts, Results, Templates};
use crate::step::ForgeToken;
use crate::validate::lint::lint;
use crate::{event_reads, render};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn a_clone_step_is_refused_naming_the_library() {
    for yaml in [
        "steps: [{ id: checkout, clone: {} }]",
        "steps: [{ id: checkout, clone: { depth: full } }]",
    ] {
        let errs = errors(yaml);
        assert!(
            errs.iter().any(|e| e.contains("step `checkout`")
                && e.contains("invoke: lib:scarab-ci::source::clone")),
            "{errs:?}"
        );
    }
}

#[test]
fn the_clone_library_checks_out_and_needs_cross_the_seam() {
    let ir = compile_with_libraries(
        r#"
            on: { push: {} }
            steps:
              - id: checkout
                invoke: lib:scarab-ci::source::clone
                with: { depth: full, lfs: "true" }
                timeout: 1800
                placement_profiles: [big]
              - { id: build, image: busybox, needs: [checkout] }
            "#,
        &with_clone(),
    )
    .unwrap();
    let git = ir.steps.iter().find(|s| s.id == "checkout/git").unwrap();
    assert_eq!(git.forge_token, Some(ForgeToken::Read));
    assert_eq!(git.timeout, Some(1800), "timeout carries");
    assert!(
        git.placement_profiles.is_empty(),
        "placement_profiles never carries onto a forge_token Step"
    );
    assert!(git.origin.last().is_some_and(is_clone_library));
    assert!(git.image.contains("@sha256:"), "{}", git.image);
    let build = ir.steps.iter().find(|s| s.id == "build").unwrap();
    assert_eq!(build.needs.0, vec!["checkout/git".to_string()]);
    // It reads the Run's commit and clone URL, and nothing else.
    assert_eq!(
        event_reads::reads(&ir),
        BTreeSet::from(["sha".to_string(), "repo.clone_url".to_string()])
    );
    assert!(lint(&ir).is_empty(), "{:?}", lint(&ir));
}

#[test]
fn forge_token_is_for_a_step_that_runs_an_image() {
    let errs = errors("steps: [{ id: g, gate: manual, forge_token: read }]");
    assert!(
        errs.iter()
            .any(|e| e.contains("`forge_token` is only valid")),
        "{errs:?}"
    );
    let ir = compile("steps: [{ id: push, image: alpine/git, forge_token: write }]");
    assert_eq!(ir.steps[0].forge_token, Some(ForgeToken::Write));
    let errs = library_errors(
        "steps: [{ id: c, invoke: lib:scarab-ci::source::clone, forge_token: write }]",
        &with_clone(),
    );
    assert!(
        errs.iter().any(|e| e.contains("cannot set `forge_token`")),
        "{errs:?}"
    );
}

#[test]
fn a_forge_token_step_has_a_literal_image_and_command_and_no_cache() {
    let errs = errors(
        r#"steps: [{ id: g, image: "a/${{ matrix.x }}", matrix: { dimensions: { x: [b] } }, forge_token: read }]"#,
    );
    assert!(errs.iter().any(|e| e.contains("`image` holds")), "{errs:?}");
    let errs = errors(
        r#"steps: [{ id: g, image: alpine/git, command: [git, "${{ event.sha }}"], forge_token: read }]"#,
    );
    assert!(
        errs.iter().any(|e| e.contains("`command[1]` holds")),
        "{errs:?}"
    );
    let errs = errors(
        r#"steps: [{ id: g, image: alpine/git, cache: { dirs: [d], key: [k] }, forge_token: read }]"#,
    );
    assert!(
        errs.iter().any(|e| e.contains("`cache` is not allowed")),
        "{errs:?}"
    );
    // The same values through `env:` compile.
    compile(
        r#"steps: [{ id: g, image: alpine/git, env: [[SCARAB_S, "${{ event.sha }}"]], forge_token: read }]"#,
    );
}

#[test]
fn a_templated_env_value_of_a_forge_token_step_reaches_only_a_scarab_name() {
    for name in [
        "S",
        "PATH",
        "GIT_SSH_COMMAND",
        "scarab_x",
        "SCARAB_",
        "SCARAB_a",
    ] {
        let errs = errors(&format!(
            r#"steps: [{{ id: g, image: alpine/git, env: [["{name}", "${{{{ event.sha }}}}"]], forge_token: read }}]"#
        ));
        assert!(
            errs.iter()
                .any(|e| e.contains(&format!("env `{name}` holds"))),
            "{name}: {errs:?}"
        );
    }
    for name in ["SCARAB_RUN", "SCARAB_PARAM_X", "SCARAB_WORKSPACE_URL"] {
        let errs = errors(&format!(
            r#"steps: [{{ id: g, image: alpine/git, env: [["{name}", "${{{{ event.sha }}}}"]], forge_token: read }}]"#
        ));
        assert!(
            errs.iter()
                .any(|e| e.contains(&format!("Scarab sets `{name}`"))),
            "{name}: {errs:?}"
        );
    }
    // A literal value on any name is the author's, and compiles.
    compile(
        r#"steps: [{ id: g, image: alpine/git, env: [[GIT_TERMINAL_PROMPT, "0"]], forge_token: read }]"#,
    );
    // Without `forge_token` the rule does not apply.
    compile(r#"steps: [{ id: g, image: alpine/git, env: [[S, "${{ event.sha }}"]] }]"#);
}

#[test]
fn a_free_string_input_may_not_reach_a_forge_token_step() {
    let lib = r#"
            interface:
              inputs:
                - { name: url, type: string }
                - { name: depth, type: string, validate: 'value.matches("^[0-9]+$")' }
                - { name: lfs, type: boolean, required: false, default: false }
            steps:
              - id: git
                image: "alpine/git@sha256:0000000000000000000000000000000000000000000000000000000000000000"
                forge_token: read
                env:
                  - [SCARAB_U, "${{ inputs.url }}"]
                  - [SCARAB_D, "${{ inputs.depth }}"]
                  - [SCARAB_L, "${{ inputs.lfs }}"]
            "#;
    let libraries = Libraries {
        files: BTreeMap::new(),
        installed: installed(&[("acme/git", "github.com/acme/l//git.yaml@1", lib)]),
        plugin_gates: Default::default(),
    };
    let errs = library_errors(
        "steps: [{ id: c, invoke: lib:acme/git, with: { url: x, depth: '1' } }]",
        &libraries,
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("input `url` reaches step `git`")),
        "{errs:?}"
    );
    assert!(
        !errs.iter().any(|e| e.contains("input `depth`")),
        "{errs:?}"
    );
    assert!(!errs.iter().any(|e| e.contains("input `lfs`")), "{errs:?}");
}

#[test]
fn a_template_reads_only_the_allowlisted_event_fields() {
    for (field, want) in [
        ("event.actor", "may not read"),
        ("event.body", "may not read"),
        // Free text from a push (git-bug 418f55e): a `when:` only.
        ("event.changed_paths", "may not read"),
        // Decided while the trigger is matched, not stored with the Run.
        ("event.changed_paths_known", "may not read"),
        ("event", "whole"),
        ("event.repo", "whole"),
    ] {
        let yaml =
            format!("steps: [{{ id: a, image: busybox, env: [[X, \"${{{{ {field} }}}}\"]] }}]");
        let errs = errors(&yaml);
        assert!(
            errs.iter()
                .any(|e| e.contains("step `a`") && e.contains(want)),
            "{field}: {errs:?}"
        );
    }
    let ir = compile(r#"steps: [{ id: a, image: busybox, env: [[B, "${{ event.branch }}"]] }]"#);
    assert_eq!(
        event_reads::reads(&ir),
        BTreeSet::from(["branch".to_string()])
    );
}

#[test]
fn a_library_step_renders_the_runs_event_values() {
    let ir = compile_with_libraries(
        "steps: [{ id: checkout, invoke: lib:scarab-ci::source::clone }]",
        &with_clone(),
    )
    .unwrap();
    let git = &ir.steps[0];
    let sha = "a".repeat(40);
    let event = json!({ "sha": sha, "repo": { "clone_url": "https://github.com/acme/web.git" } });
    let r = render(
        Templates {
            image: &git.image,
            command: &git.command,
            env: &git.env,
        },
        git.scope.as_ref(),
        &git.matrix_values,
        Facts::Launch {
            params: &BTreeMap::new(),
            declared: &[],
            results: &Results::new(),
            statuses: &Default::default(),
            event: event.as_object().unwrap(),
        },
    )
    .unwrap();
    let env: BTreeMap<_, _> = r.env.into_iter().collect();
    assert_eq!(env["SCARAB_CLONE_SHA"], sha);
    assert_eq!(env["SCARAB_CLONE_URL"], "https://github.com/acme/web.git");
    assert_eq!(env["SCARAB_CLONE_DEPTH"], "1");
    assert_eq!(env["SCARAB_CLONE_LFS"], "false");
}

/// Render `command` of a Pipeline-file Step at launch, against stored
/// `event` values.
fn launch_with_event(command: &[&str], event: serde_json::Value) -> Result<Vec<String>, String> {
    let command: Vec<String> = command.iter().map(|c| c.to_string()).collect();
    render(
        Templates {
            image: "alpine/git",
            command: &command,
            env: &[],
        },
        None,
        &BTreeMap::new(),
        Facts::Launch {
            params: &BTreeMap::new(),
            declared: &[],
            results: &Results::new(),
            statuses: &Default::default(),
            event: event.as_object().unwrap(),
        },
    )
    .map(|r| r.command)
}

/// Free-text event fields (ADR-0076, 2026-10-30) reach a Step only
/// through `env:`: a compile error in a command, and a launch refusal
/// for a command patched into a compiled IR, however plain the value.
#[test]
fn a_free_text_event_value_reaches_a_command_only_through_env() {
    for field in [
        "ref",
        "branch",
        "tag",
        "run",
        "repo.owner",
        "repo.name",
        "repo.clone_url",
    ] {
        let errs = errors(&format!(
            r#"steps: [{{ id: a, image: busybox, command: [git, fetch, origin, "${{{{ event.{field} }}}}"] }}]"#
        ));
        let want = format!("`command[3]` reads `${{{{ event.{field} }}}}`");
        assert!(
            errs.iter()
                .any(|e| e.contains("step `a`") && e.contains(&want)),
            "{field}: {errs:?}"
        );
    }
    // Built into a larger argument, or read beside a fixed field.
    for arg in [
        "--branch=${{ event.branch }}",
        "${{ event.sha + event.branch }}",
        "${{ event.repo['name'] }}",
    ] {
        let errs = errors(&format!(
            r#"steps: [{{ id: a, image: busybox, command: [git, "{arg}"] }}]"#
        ));
        assert!(
            errs.iter().any(|e| e.contains("`command[1]` reads")),
            "{arg}: {errs:?}"
        );
    }
    // Through `env:` it compiles.
    compile(r#"steps: [{ id: a, image: busybox, env: [[B, "${{ event.branch }}"]] }]"#);
    // At launch: refused before the value is read.
    for (template, event) in [
        ("${{ event.branch }}", json!({ "branch": "main" })),
        ("${{ event.ref }}", json!({ "ref": "refs/heads/main" })),
        (
            "x-${{ event.repo.clone_url }}",
            json!({ "repo": { "clone_url": "https://h/a.git" } }),
        ),
    ] {
        let err = launch_with_event(&["git", "fetch", template], event).unwrap_err();
        assert!(err.starts_with("`command[2]`"), "{template}: {err}");
    }
}

/// `event.sha`, `event.number`, `event.issue`, `event.fork` and
/// `event.kind` are fixed shapes (ADR-0076, 2026-10-30): they reach a
/// command, each checked against its shape when the Step launches.
#[test]
fn a_fixed_event_value_reaches_a_command_checked_at_launch() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let ir = compile(
        r#"steps: [{ id: a, image: alpine/git, command: [git, checkout, "${{ event.sha }}"] }]"#,
    );
    let s = &ir.steps[0];
    let cmd: Vec<&str> = s.command.iter().map(String::as_str).collect();
    assert_eq!(
        launch_with_event(&cmd, json!({ "sha": sha })).unwrap(),
        ["git", "checkout", sha]
    );
    let sha256 = "a".repeat(64);
    assert_eq!(
        launch_with_event(&cmd, json!({ "sha": sha256 })).unwrap(),
        ["git", "checkout", sha256.as_str()]
    );
    compile(
        r#"steps: [{ id: a, image: busybox, command: [x, "pr-${{ event.number }}", "${{ event.issue }}", "${{ event.fork }}", "${{ event.kind }}", "${{ event.number + 1 }}"] }]"#,
    );
    let all = [
        "x",
        "pr-${{ event.number }}",
        "${{ event.issue }}",
        "${{ event.fork }}",
        "${{ event.kind }}",
        "${{ event.number + 1 }}",
    ];
    assert_eq!(
        launch_with_event(
            &all,
            json!({ "number": 7, "issue": 12, "fork": false, "kind": "pull_request" })
        )
        .unwrap(),
        ["x", "pr-7", "12", "false", "pull_request", "8"]
    );
    // A stored value that is not of its shape (a store written around
    // Run creation's check) fails the Step at launch, naming it.
    let bad_sha = "the text `0123456789ABCDEF0123456789ABCDEF01234567`";
    for (command, event, what) in [
        (&cmd[..], json!({ "sha": sha.to_uppercase() }), bad_sha),
        (
            &cmd[..],
            json!({ "sha": "--upload-pack=touch /tmp/x" }),
            "which is not a commit SHA",
        ),
        (
            &cmd[..],
            json!({ "sha": "main" }),
            "which is not a commit SHA",
        ),
        (
            &cmd[..],
            json!({ "sha": &sha[..39] }),
            "which is not a commit SHA",
        ),
        (
            &cmd[..],
            json!({ "sha": format!("{sha}0") }),
            "which is not a commit SHA",
        ),
        (
            &cmd[..],
            json!({ "sha": 12345 }),
            "the number `12345`, which is not a commit SHA",
        ),
        (
            &cmd[..],
            json!({ "sha": null }),
            "null, which is not a commit SHA",
        ),
        (
            &["x", "y", "${{ event.number }}"],
            json!({ "number": "7" }),
            "not a whole number",
        ),
        (
            &["x", "y", "${{ event.number }}"],
            json!({ "number": 1.5 }),
            "not a whole number",
        ),
        (
            &["x", "y", "${{ event.issue }}"],
            json!({ "issue": -1 }),
            "not a whole number",
        ),
        (
            &["x", "y", "${{ event.fork }}"],
            json!({ "fork": "true" }),
            "not true or false",
        ),
        (
            &["x", "y", "${{ event.kind }}"],
            json!({ "kind": "-x" }),
            "not a trigger kind",
        ),
        (
            &["x", "y", "${{ event.kind }}"],
            json!({ "kind": "nightly" }),
            "not a trigger kind",
        ),
        // Text built from a fixed field is not of a fixed shape.
        (
            &["x", "y", "${{ event.sha + 'x' }}"],
            json!({ "sha": sha }),
            "text that is not",
        ),
        (
            &["x", "y", "${{ event.kind + '' }}"],
            json!({ "kind": "push" }),
            "text that is not",
        ),
    ] {
        let err = launch_with_event(command, event).unwrap_err();
        assert!(
            err.starts_with("`command[2]`") && err.contains("renders to") && err.contains(what),
            "{command:?}: {err}"
        );
    }
    // The script check is unchanged: a fixed value is still from outside.
    let errs = errors(
        r#"steps: [{ id: a, image: alpine/git, command: [sh, -c, "git checkout ${{ event.sha }}"] }]"#,
    );
    assert!(errs.iter().any(|e| e.contains("step `a`")), "{errs:?}");
}

/// Run creation's preview applies the same check to the stored values.
#[test]
fn a_preview_checks_the_event_values_it_knows() {
    let command = vec![
        "git".to_string(),
        "checkout".to_string(),
        "${{ event.sha }}".to_string(),
    ];
    let preview = |event: serde_json::Value| {
        render(
            Templates {
                image: "",
                command: &command,
                env: &[],
            },
            None,
            &BTreeMap::new(),
            Facts::Preview {
                params: &BTreeMap::new(),
                declared: &[],
                event: event.as_object().unwrap(),
            },
        )
    };
    let sha = "f".repeat(40);
    assert_eq!(preview(json!({ "sha": sha })).unwrap().command[2], sha);
    let e = preview(json!({ "sha": "nothex" })).unwrap_err();
    assert!(e.contains("not a commit SHA"), "{e}");
    let branch = vec!["git".to_string(), "${{ event.branch }}".to_string()];
    let e = render(
        Templates {
            image: "",
            command: &branch,
            env: &[],
        },
        None,
        &BTreeMap::new(),
        Facts::Preview {
            params: &BTreeMap::new(),
            declared: &[],
            event: json!({ "branch": "main" }).as_object().unwrap(),
        },
    )
    .unwrap_err();
    assert!(e.starts_with("`command[1]`"), "{e}");
}

// --- the build kind is gone (ADR-0018, amendment of 2026-11-12) -------

/// A `build:` Step fails the Pipeline check naming the library that
/// replaces it, whatever its fields.
#[test]
fn a_build_step_is_refused_naming_the_library() {
    for yaml in [
        "steps: [{ id: image, build: {} }]",
        r#"steps: [{ id: image, build: { image: "ghcr.io/a/b:1", push: true } }]"#,
    ] {
        let errs = errors(yaml);
        assert!(
            errs.iter().any(|e| e.starts_with("step `image`: ")
                && e.contains("invoke: lib:scarab-ci::image::build")),
            "{errs:?}"
        );
        assert!(
            errs.iter().all(|e| !e.contains("missing image")),
            "{errs:?}"
        );
    }
}
