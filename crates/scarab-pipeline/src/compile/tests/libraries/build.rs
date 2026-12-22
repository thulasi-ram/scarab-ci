//! The build library, the sandbox, placement profiles on invoked steps, and
//! `registry_auth` taken from a library input.

use crate::compile::tests::{
    compile_with, errors, errors_with, installed, library_errors, libs, parse_error, per_step_libs,
    step_by_id, with_build_library, BUILD_LIBRARY,
};
use crate::compile::{check_installed_library, compile_with_libraries, Libraries};
use crate::diagnostic::PipelineError;
use crate::ir::PipelineIr;
use crate::render;
use crate::render::{decide_registry_auth, Facts, Results, Templates};
use crate::step::{PlacementProfiles, RegistryAuth, Sandbox, StepSpec};
use serde_json::json;
use std::collections::BTreeMap;

/// A one-Step library whose Step runs in the sandbox.
const SANDBOXED_LIB: &str = r#"
        kind: library
        steps:
          - id: run
            image: "moby/buildkit:rootless@sha256:5987568f92dafbfb679879de59c1cd8d26597f5f6635c314e166164e2615870c"
            command: [buildctl-daemonless.sh, build]
            security: { sandbox: rootless-buildkit }
        "#;

/// The sandbox is a fixed Pod shape: an ADR-0039 grant beside it, or a
/// gate asking for it or for `registry_auth`, does not compile.
#[test]
fn the_sandbox_cannot_be_combined_with_a_grant_or_a_step_kind() {
    for security in [
        "{ sandbox: rootless-buildkit, run_as_root: true }",
        "{ sandbox: rootless-buildkit, privileged: true }",
        "{ sandbox: rootless-buildkit, add_capabilities: [NET_ADMIN] }",
        "{ sandbox: rootless-buildkit, run_as_user: 1000 }",
    ] {
        let lib = SANDBOXED_LIB.replace("{ sandbox: rootless-buildkit }", security);
        let libs = Libraries {
            installed: installed(&[("acme/b", "github.com/acme/libs//b.yaml@0", lib.as_str())]),
            ..Default::default()
        };
        let errs = library_errors("steps: [{ id: b, invoke: lib:acme/b }]", &libs);
        assert!(
            errs.iter().any(|e| e.starts_with("step `b/run`: ")
                && e.contains("cannot be combined with `run_as_root`")),
            "{security}: {errs:?}"
        );
    }
    let errs = errors("steps: [{ id: g, gate: manual, security: { sandbox: rootless-buildkit } }]");
    assert!(
        errs.iter()
            .any(|e| e.contains("`security.sandbox` is only valid on a step that runs")),
        "{errs:?}"
    );
    let errs = errors("steps: [{ id: g, gate: manual, registry_auth: true }]");
    assert!(
        errs.iter()
            .any(|e| e.contains("`registry_auth` is only valid on a step that runs")),
        "{errs:?}"
    );
    let err = parse_error(
        "steps: [{ id: b, image: x, command: [y], security: { sandbox: privileged } }]",
    );
    assert!(err.contains("rootless-buildkit"), "{err}");
}

/// A sandboxed library Step may read secrets as files. As environment
/// variables, or beside the registry credential, it does not compile.
#[test]
fn a_sandboxed_step_reads_its_secrets_only_as_files() {
    let compile = |extra: &str| {
        let lib = SANDBOXED_LIB.replace(
            "            security:",
            &format!("            {extra}\n            security:"),
        );
        compile_with_libraries(
            "{ environment: ci, steps: [{ id: b, invoke: lib:acme/b }] }",
            &Libraries {
                installed: installed(&[("acme/b", "github.com/acme/libs//b.yaml@0", lib.as_str())]),
                ..Default::default()
            },
        )
    };
    let ir = compile("secrets: [NPM_TOKEN]").unwrap();
    assert_eq!(ir.steps[0].secrets[0].name, "NPM_TOKEN");
    for (extra, want) in [
        (
            "secrets: [{ name: NPM_TOKEN, env: true }]",
            "reads its secrets only as files",
        ),
        (
            "secrets: [NPM_TOKEN]\n            registry_auth: true",
            "must not set both `secrets:` and `registry_auth`",
        ),
    ] {
        match compile(extra) {
            Err(PipelineError::Validation(d)) => {
                assert!(d.iter().any(|e| e.contains(want)), "{extra}: {d:?}")
            }
            other => panic!("{extra}: {other:?}"),
        }
    }
}

/// Only a Step from an installed library may run in the sandbox: the
/// same Step written in the Pipeline file, or reached through
/// `invoke: file:`, does not compile.
#[test]
fn the_sandbox_is_only_for_a_step_from_an_installed_library() {
    let own = errors(
        "steps: [{ id: b, image: x, command: [y], security: { sandbox: rootless-buildkit } }]",
    );
    assert!(
        own.iter().any(|e| e.starts_with("step `b`: ")
            && e.contains("only for a Step from an installed library")),
        "{own:?}"
    );
    let file = errors_with(
        "steps: [{ id: b, invoke: file:.scarab/lib/b.yaml }]",
        &libs(&[(".scarab/lib/b.yaml", SANDBOXED_LIB)]),
    );
    assert!(
        file.iter().any(|e| e.starts_with("step `b/run`: ")
            && e.contains("only for a Step from an installed library")),
        "{file:?}"
    );
    let libraries = Libraries {
        installed: installed(&[("acme/b", "github.com/acme/libs//b.yaml@0", SANDBOXED_LIB)]),
        ..Default::default()
    };
    let ir = compile_with_libraries("steps: [{ id: b, invoke: lib:acme/b }]", &libraries).unwrap();
    assert_eq!(ir.steps[0].sandbox(), Some(Sandbox::RootlessBuildkit));
    // A library that reads a free string input into a sandboxed Step's
    // env does not compile: the caller would write into it unchecked.
    let free = SANDBOXED_LIB
        .replace(
            "        steps:",
            "        interface: { inputs: [{ name: x, type: string }] }\n        steps:",
        )
        .replace(
            "            security:",
            "            env: [[SCARAB_X, \"${{ inputs.x }}\"]]\n            security:",
        );
    let libraries = Libraries {
        installed: installed(&[("acme/b", "github.com/acme/libs//b.yaml@0", free.as_str())]),
        ..Default::default()
    };
    let errs = library_errors(
        "steps: [{ id: b, invoke: lib:acme/b, with: { x: y } }]",
        &libraries,
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("input `x` reaches step `run`")
                && e.contains("`security.sandbox`")),
        "{errs:?}"
    );
}

/// The build library installs and, with the default `platforms`
/// (`native`), compiles to two Steps: `image/build[arch=native]` builds
/// in the sandbox and holds no registry credential, and `image/push`
/// needs it, holds the credential, has no sandbox and runs as uid 1000,
/// not root. Both take every input through env; the invoke exposes the
/// push Step's result alone; a list of placement profiles reaches both
/// Steps, and a map routes each list to its Step by the authored id
/// (`build`) or by the coordinate (`build[arch=native]`). The map key
/// `image`, the build Step's id before it became a matrix Step, is
/// refused, and so is a reader of the dropped `image` output.
#[test]
fn the_build_library_compiles_to_a_credential_free_build_and_a_push() {
    check_installed_library("scarab-ci::image::build", BUILD_LIBRARY, &BTreeMap::new())
        .expect("build.yaml installs");
    let compile = |placement: &str| {
        compile_with_libraries(
            &format!(
                r#"
            on: {{ push: {{}} }}
            steps:
              - {{ id: src, image: busybox, command: [echo] }}
              - id: image
                invoke: lib:scarab-ci::image::build
                needs: [src]
                placement_profiles: {placement}
                with:
                  image: "registry.example/app:${{{{ event.sha }}}}"
                  push: "true"
                  build_args: "A=1\nB_2=two words\n"
                  cache: s3
                  cache_bucket: acme-cache
                  cache_region: ap-south-1
              - id: deploy
                image: busybox
                needs: [image]
                env:
                  - [PUSHED, "${{{{ outputs.image.push }}}}"]
            "#
            ),
            &with_build_library(),
        )
    };
    let ir = compile("[arm64]").unwrap();
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap().clone();
    assert_eq!(
        ir.steps.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
        ["src", "image/build[arch=native]", "image/push", "deploy"]
    );
    let (build, push) = (step("image/build[arch=native]"), step("image/push"));
    assert_eq!(build.sandbox(), Some(Sandbox::RootlessBuildkit));
    assert!(
        !build.registry_auth.asks(),
        "the build Step holds no credential"
    );
    assert!(push.registry_auth.asks());
    assert_eq!(push.sandbox(), None);
    // git-bug 1a20384: the push Step runs as uid 1000, not as root, so it
    // asks for no `run-as-root` grant an org Policy might deny.
    let push_sec = push.security.as_ref().expect("the push Step names its uid");
    assert_eq!(push_sec.run_as_user, Some(1000));
    assert!(!push_sec.run_as_root && !push_sec.runs_as_root());
    assert!(push_sec.is_baseline());
    assert_eq!(push.needs.0, vec!["image/build[arch=native]".to_string()]);
    assert_eq!(build.needs.0, vec!["src".to_string()]);
    for s in [&build, &push] {
        assert!(s.from_installed_library());
        assert!(s.image.contains("@sha256:"), "{}", s.image);
        assert!(
            s.command.iter().all(|c| !c.contains("${{")),
            "no input in the command of {}",
            s.id
        );
        assert_eq!(
            s.placement_profiles,
            vec!["arm64"],
            "a per-architecture build runs on the profile its invoke names"
        );
    }
    assert!(push
        .image
        .starts_with("gcr.io/go-containerregistry/crane:debug@sha256:"));
    assert_eq!(
        step("deploy").needs.0,
        ["image/push"],
        "a reader of the output needs the push Step alone"
    );

    for map in [
        "{ build: [arm64-builders, build-cache], push: [ecr-push] }",
        r#"{ "build[arch=native]": [arm64-builders, build-cache], push: [ecr-push] }"#,
    ] {
        let ir = compile(map).unwrap();
        let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap().clone();
        assert_eq!(
            step("image/build[arch=native]").placement_profiles,
            vec!["arm64-builders", "build-cache"],
            "{map}"
        );
        assert_eq!(
            step("image/push").placement_profiles,
            vec!["ecr-push"],
            "{map}"
        );
    }
    match compile("{ image: [arm64-builders], push: [ecr-push] }") {
        Err(PipelineError::Validation(errs)) => assert!(
            errs.iter().any(|e| e
                == "step `image`: `placement_profiles` names step `image`, which library \
                    `lib:scarab-ci::image::build` does not have"),
            "{errs:?}"
        ),
        other => panic!("the old `image` key compiled: {other:?}"),
    }
    let errs = library_errors(
        "steps:\n  - id: image\n    invoke: lib:scarab-ci::image::build\n    \
         with: { image: registry.example/app:1 }\n  - id: deploy\n    image: busybox\n    \
         needs: [image]\n    env: [[BUILT, \"${{ outputs.image.image }}\"]]\n",
        &with_build_library(),
    );
    assert!(
        errs.iter().any(|e| e.contains("outputs.image.image")),
        "the dropped `image` output was read: {errs:?}"
    );
}

/// The build library never asks BuildKit for an insecure entitlement:
/// `security.insecure` (a RUN with every capability) needs
/// `--allow-insecure-entitlement` on buildkitd and `--allow` on
/// buildctl, and a Dockerfile RUN would then be root in the build Pod.
/// Only the push Step asks for the registry credential.
#[test]
fn the_build_library_asks_for_no_insecure_entitlement_and_one_credential() {
    for word in ["security.insecure", "--allow", "allow-insecure-entitlement"] {
        assert!(!BUILD_LIBRARY.contains(word), "build.yaml mentions {word}");
    }
    let lib: PipelineIr = scarab_yaml::from_str(BUILD_LIBRARY).unwrap();
    let by_id = |id: &str| lib.steps.iter().find(|s| s.id == id).unwrap();
    assert!(!by_id("build").registry_auth.asks());
    assert_eq!(by_id("build").sandbox(), Some(Sandbox::RootlessBuildkit));
    assert!(by_id("push").registry_auth.asks());
    assert_eq!(by_id("push").sandbox(), None);
    assert_eq!(
        lib.steps
            .iter()
            .filter(|s| s.registry_auth.asks() || s.sandbox().is_some())
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        ["build", "push"]
    );
}

/// An invoke's placement profiles carry onto a `registry_auth` Step, and
/// a library Step that names its own keeps them.
#[test]
fn placement_profiles_carry_onto_a_registry_auth_step_unless_it_names_its_own() {
    let lib = "steps:\n  - { id: push, image: alpine, command: [echo], registry_auth: true }\n  - { id: own, image: alpine, command: [echo], registry_auth: true, placement_profiles: [amd64] }\n";
    let ir = compile_with(
        "steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: [big] }]",
        &libs(&[(".scarab/lib/p.yaml", lib)]),
    );
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    assert!(step("p/push").registry_auth.asks());
    assert_eq!(step("p/push").placement_profiles, vec!["big".to_string()]);
    assert_eq!(step("p/own").placement_profiles, vec!["amd64".to_string()]);
}

/// The list form gives every inlined Step the same profiles, as before
/// the map form existed.
#[test]
fn a_placement_profile_list_on_an_invoke_reaches_every_inlined_step() {
    let ir = compile_with(
        "steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: [big, fast] }]",
        &per_step_libs(),
    );
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    for id in ["p/image", "p/push", "p/inner/leaf"] {
        assert_eq!(step(id).placement_profiles, vec!["big", "fast"], "{id}");
    }
    assert_eq!(step("p/own").placement_profiles, vec!["amd64"]);
}

/// The map form gives each library Step only its own entry: the push
/// profile reaches the pushing Step and not the build, a Step with no
/// entry gets none, a nested invoke's Steps take its entry, and a Step
/// that names its own (and so may not be a key) keeps them.
#[test]
fn a_placement_profile_map_on_an_invoke_routes_each_list_to_its_step() {
    let ir = compile_with(
        r#"
            steps:
              - id: p
                invoke: file:.scarab/lib/p.yaml
                placement_profiles:
                  image: [arm64-builders, build-cache]
                  push: [ecr-push]
                  inner: [small]
            "#,
        &per_step_libs(),
    );
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    assert_eq!(
        step("p/image").placement_profiles,
        vec!["arm64-builders", "build-cache"]
    );
    assert_eq!(step("p/push").placement_profiles, vec!["ecr-push"]);
    assert_eq!(step("p/own").placement_profiles, vec!["amd64"]);
    assert_eq!(step("p/inner/leaf").placement_profiles, vec!["small"]);
    // Every compiled Step holds a list, which is what a Policy reads.
    assert!(ir
        .steps
        .iter()
        .all(|s| matches!(s.placement_profiles, PlacementProfiles::List(_))));

    let ir = compile_with(
        "steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: { push: [ecr-push] } }]",
        &per_step_libs(),
    );
    let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
    assert!(step("p/image").placement_profiles.is_empty());
    assert!(step("p/inner/leaf").placement_profiles.is_empty());
    assert_eq!(step("p/push").placement_profiles, vec!["ecr-push"]);
}

/// A map entry for a nested invoke reaches every Step it inlines, also
/// when the nested invoke has a matrix whose values hold `/` (its copies
/// are `inner[arch=linux/amd64]/leaf`).
#[test]
fn a_placement_profile_map_reaches_a_matrixed_nested_invoke() {
    let libs = libs(&[
        (
            ".scarab/lib/p.yaml",
            "steps:\n  - id: inner\n    invoke: file:.scarab/lib/q.yaml\n    matrix: { dimensions: { arch: [linux/amd64, linux/arm64] } }\n",
        ),
        (
            ".scarab/lib/q.yaml",
            "steps:\n  - { id: leaf, image: alpine, command: [echo] }\n",
        ),
    ]);
    let ir = compile_with(
        "steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: { inner: [small] } }]",
        &libs,
    );
    let leaves: Vec<&StepSpec> = ir
        .steps
        .iter()
        .filter(|s| s.id.starts_with("p/inner"))
        .collect();
    assert_eq!(
        leaves.len(),
        2,
        "{:?}",
        ir.steps.iter().map(|s| &s.id).collect::<Vec<_>>()
    );
    for leaf in leaves {
        assert!(leaf.id.contains("linux/"), "{}", leaf.id);
        assert_eq!(leaf.placement_profiles, vec!["small"], "{}", leaf.id);
    }
}

/// A key that names no Step of the library is an error naming the key;
/// so is an empty profile name in an entry, and the map form on a Step
/// that invokes nothing.
#[test]
fn a_placement_profile_map_refuses_unknown_steps_and_empty_names() {
    let errs = errors_with(
        "steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: { pushh: [ecr-push] } }]",
        &per_step_libs(),
    );
    assert!(
        errs.iter().any(|e| e.contains("step `p`")
            && e.contains("names step `pushh`")
            && e.contains("does not have")),
        "{errs:?}"
    );
    // A nested invoke's inlined id is not a key; its invoke step id is.
    let errs = errors_with(
        "steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: { inner/leaf: [x] } }]",
        &per_step_libs(),
    );
    assert!(
        errs.iter().any(|e| e.contains("names step `inner/leaf`")),
        "{errs:?}"
    );
    let errs = errors_with(
        r#"steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: { push: ["", x] } }]"#,
        &per_step_libs(),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("`placement_profiles.push` contains an empty profile name")),
        "{errs:?}"
    );
    // A key naming a Step that sets its own profiles would never apply.
    let errs = errors_with(
        "steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: { own: [x] } }]",
        &per_step_libs(),
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("names step `own`") && e.contains("sets its own")),
        "{errs:?}"
    );
    let errs = errors("steps: [{ id: a, image: busybox, placement_profiles: { a: [x] } }]");
    assert!(
        errs.iter()
            .any(|e| e.contains("step `a`") && e.contains("only on an invoke step")),
        "{errs:?}"
    );
}

/// A `forge_token` Step receives no placement profile from its invoke,
/// in either form, and a map that names it is refused.
#[test]
fn a_forge_token_step_gets_no_placement_profile_in_either_form() {
    let lib = "steps:\n  - { id: git, image: alpine, command: [echo], forge_token: read }\n  - { id: other, image: alpine, command: [echo] }\n";
    let libraries = Libraries {
        installed: installed(&[(
            "acme/git",
            "github.com/acme/libs//git.yaml@1111111111111111111111111111111111111111",
            lib,
        )]),
        ..Default::default()
    };
    for form in ["[big]", "{ other: [big] }"] {
        let ir = compile_with_libraries(
            &format!("steps: [{{ id: c, invoke: lib:acme/git, placement_profiles: {form} }}]"),
            &libraries,
        )
        .unwrap();
        let step = |id: &str| ir.steps.iter().find(|s| s.id == id).unwrap();
        assert!(step("c/git").placement_profiles.is_empty(), "{form}");
        assert_eq!(step("c/other").placement_profiles, vec!["big"], "{form}");
    }
    // A map key naming the `forge_token` Step is an error, not a drop.
    let errs = library_errors(
        "steps: [{ id: c, invoke: lib:acme/git, placement_profiles: { git: [big] } }]",
        &libraries,
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("names step `git`") && e.contains("`forge_token`")),
        "{errs:?}"
    );
}

/// The map form reads back as written, and a compiled IR holding only
/// lists round-trips through JSON unchanged.
#[test]
fn placement_profiles_round_trip_in_both_forms() {
    let step: StepSpec = scarab_yaml::from_str(
        "{ id: p, invoke: file:x.yaml, placement_profiles: { push: [ecr-push], image: [a, b] } }",
    )
    .unwrap();
    assert_eq!(
        step.placement_profiles,
        PlacementProfiles::PerStep(BTreeMap::from([
            ("image".to_string(), vec!["a".to_string(), "b".to_string()]),
            ("push".to_string(), vec!["ecr-push".to_string()]),
        ]))
    );
    let json = serde_json::to_string(&step).unwrap();
    assert!(
        json.contains(r#""placement_profiles":{"image":["a","b"],"push":["ecr-push"]}"#),
        "{json}"
    );
    assert_eq!(serde_json::from_str::<StepSpec>(&json).unwrap(), step);

    let ir = compile_with(
        "steps: [{ id: p, invoke: file:.scarab/lib/p.yaml, placement_profiles: { push: [ecr-push] } }]",
        &per_step_libs(),
    );
    let json = serde_json::to_string(&ir).unwrap();
    assert_eq!(serde_json::from_str::<PipelineIr>(&json).unwrap(), ir);
    assert!(
        scarab_yaml::from_str::<StepSpec>("{ id: a, image: b, placement_profiles: oops }").is_err()
    );
}

/// The build library's `validate:` rules, applied to literal `with:`
/// values at compile time (and to rendered templates at launch): a path
/// out of the workspace, a `..`, a `,` that would start a buildctl
/// option, and a build argument that is not `KEY=VALUE` are refused.
#[test]
fn the_build_library_refuses_inputs_that_leave_the_workspace_or_add_options() {
    let refused = |input: &str, value: &str| {
        // `image` is required; the input under test replaces it rather than
        // repeating the key (a duplicate key is a parse error).
        let base = if input == "image" {
            String::new()
        } else {
            "image: registry.example/app:1\n      ".to_string()
        };
        let yaml = format!(
            "steps:\n  - id: image\n    invoke: lib:scarab-ci::image::build\n    with:\n      \
             {base}{input}: {}\n",
            serde_json::to_string(value).unwrap()
        );
        let errs = library_errors(&yaml, &with_build_library());
        assert!(
            errs.iter()
                .any(|e| e.contains(&format!("input `{input}` for library"))),
            "{input}={value:?} passed: {errs:?}"
        );
    };
    // Ported from the `build` kind's checks (git-bug df660b6): `.`- and
    // `..`-spelled escapes, absolute paths and a `,` that could start a
    // second buildctl source.
    for path in [
        "/scarab/registry",
        "//scarab/registry",
        "../scarab/registry",
        "..",
        "./..",
        "ctx/..",
        "x//..//",
        "./x/../..",
        "ctx,dockerfile=/scarab/registry",
        "Dockerfile,context=/scarab/registry",
        "a\tb",
        "",
    ] {
        refused("context", path);
        refused("dockerfile", path);
    }
    // An `image` that adds buildctl output options, a second flag or a
    // shell word.
    for image in [
        "registry.example/app:1,push=true",
        "registry.example/app:1,registry.insecure=true",
        "registry.example/app:1 --output type=local",
        "registry.example/app:1\n--opt",
        "--help",
        "-o",
        "a/b:tag=1",
        "a/b;id",
        "$(id)",
        "type=local",
        "a/b:1\u{ff0c}push=true",
        "ghcr.io/acme/app@sha256:abc,push=true",
        "Registry.example/App:1",
    ] {
        refused("image", image);
    }
    for args in [
        "1BAD=x",
        "A=1,push=true",
        "A",
        "A=1\n\nB=2",
        "A B=1",
        "A=1\tx",
        "A=1\n--opt=x",
    ] {
        refused("build_args", args);
    }
    refused("cache", "gha");
    // A registry cache needs the push credential in the build Step.
    refused("cache", "registry");
    refused("cache_bucket", "b,ucket");
    refused("cache_region", "us-east-1,x");
    refused("cache_name", "n,ame");

    // What the rules let through.
    let ok = compile_with_libraries(
        r#"
            steps:
              - id: image
                invoke: lib:scarab-ci::image::build
                with:
                  image: 123456789012.dkr.ecr.ap-south-1.amazonaws.com/app:v1.2.3
                  context: services/app
                  dockerfile: build/Dockerfile
                  build_args: "VERSION=1.2.3\nNOTE=a b=c"
                  cache: s3
                  cache_bucket: acme-cache
                  cache_region: ap-south-1
                  cache_name: app/main
            "#,
        &with_build_library(),
    );
    assert!(ok.is_ok(), "{ok:?}");
    // A `.` in a path is not a `..` component.
    for path in [".", "./", "./x", "x/./y", "x..y", "..x", "x.."] {
        let yaml = format!(
            "steps:\n  - id: image\n    invoke: lib:scarab-ci::image::build\n    with:\n      \
             image: registry.example/app:1\n      context: {}\n",
            serde_json::to_string(path).unwrap()
        );
        let ok = compile_with_libraries(&yaml, &with_build_library());
        assert!(ok.is_ok(), "{path:?}: {ok:?}");
    }
}

// Attack: `build_args` built from free text (a prior step's result holding a commit message, say) carries a line `BUILDKIT_SYNTAX=<image>`, in any case, so BuildKit pulls and runs a frontend image the text chose. Safe outcome: the input's `validate:` refuses it, as a literal when the Pipeline compiles and as a template when the build Step launches; plain arguments still render.
#[test]
fn the_build_library_refuses_buildkit_build_args() {
    for args in [
        "BUILDKIT_SYNTAX=docker.io/evil/frontend:1",
        "A=1\\nbuildkit_syntax=docker.io/evil/frontend:1\\n",
    ] {
        let errs = library_errors(
            &format!(
                "steps:\n  - id: image\n    invoke: lib:scarab-ci::image::build\n    \
                 with: {{ image: registry.example/app:1, build_args: \"{args}\" }}\n"
            ),
            &with_build_library(),
        );
        assert!(
            errs.iter().any(|e| e.contains("build_args")),
            "{args:?}: {errs:?}"
        );
    }
    let ir = compile_with_libraries(
        r#"
            on: { push: {} }
            steps:
              - { id: meta, image: busybox, command: [echo] }
              - id: image
                invoke: lib:scarab-ci::image::build
                needs: [meta]
                with:
                  image: registry.example/app:1
                  build_args: "${{ outputs.meta.args }}"
            "#,
        &with_build_library(),
    )
    .unwrap();
    let step = ir
        .steps
        .iter()
        .find(|s| s.id == "image/build[arch=native]")
        .unwrap();
    let launch = |args: &str| {
        let results = Results::from([(
            "meta".to_string(),
            BTreeMap::from([("args".to_string(), json!(args))]),
        )]);
        render(
            Templates {
                image: &step.image,
                command: &step.command,
                env: &step.env,
            },
            step.scope.as_ref(),
            &step.matrix_values,
            Facts::Launch {
                params: &BTreeMap::new(),
                declared: &[],
                results: &results,
                statuses: &Default::default(),
                event: &serde_json::Map::new(),
            },
        )
        .map(|r| r.env.into_iter().collect::<BTreeMap<_, _>>())
    };
    for args in [
        "BUILDKIT_SYNTAX=docker.io/evil/frontend:1",
        "fix: typo\nBUILDKIT_SYNTAX=docker.io/evil/frontend:1",
        "NOTES=fix typo\nBuildKit_Syntax=docker.io/evil/frontend:1\n",
        "NOTES=fix typo\nBUILDKIT_SANDBOX_HOSTNAME=x",
    ] {
        assert!(launch(args).is_err(), "{args:?} rendered");
    }
    let env = launch("NOTES=fix typo\nMY_BUILDKIT_SYNTAX=1\n").unwrap();
    assert_eq!(
        env["SCARAB_BUILD_ARGS"],
        "NOTES=fix typo\nMY_BUILDKIT_SYNTAX=1\n"
    );
}

/// The push Step receives the layout and the digest the build Step
/// reported (the `layout` and `digest` keys of its `image` result) as
/// one `SCARAB_PUSH_LAYOUTS` line, and a line naming the build's
/// platform when the result lacks either, so that the Step's script, not
/// the template, decides what a missing layout means. The count of
/// build Steps is one.
#[test]
fn the_push_step_receives_the_layout_and_digest_the_build_step_reported() {
    let ir = compile_with_libraries(
        "steps:\n  - id: image\n    invoke: lib:scarab-ci::image::build\n    \
         with: { image: registry.example/app:1, push: \"true\" }\n",
        &with_build_library(),
    )
    .unwrap();
    let build = "image/build[arch=native]";
    let push = ir.steps.iter().find(|s| s.id == "image/push").unwrap();
    assert_eq!(push.needs.0, vec![build.to_string()]);
    let launch = |results: &Results| {
        render(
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
                results,
                statuses: &Default::default(),
                event: &serde_json::Map::new(),
            },
        )
        .unwrap()
        .env
        .into_iter()
        .collect::<BTreeMap<_, _>>()
    };
    let digest = format!("sha256:{}", "ab".repeat(32));
    let layout = format!("/workspace/.scarab-build/{}/oci", "0".repeat(32));
    let built = |image: serde_json::Value| {
        Results::from([(
            build.to_string(),
            BTreeMap::from([("image".to_string(), image)]),
        )])
    };
    let env = launch(&built(json!({
        "containerimage.digest": digest,
        "digest": digest,
        "layout": layout,
    })));
    assert_eq!(env["SCARAB_PUSH_LAYOUTS"], format!("{layout} {digest}"));
    assert_eq!(env["SCARAB_PUSH_LAYOUT_COUNT"], "1");
    assert_eq!(env["SCARAB_PUSH"], "true");
    let none = "(native wrote no layout)";
    for results in [
        built(json!({ "containerimage.digest": digest, "digest": digest })),
        built(json!({ "image.name": "x" })),
        Results::new(),
        Results::from([(build.to_string(), BTreeMap::new())]),
    ] {
        let env = launch(&results);
        assert_eq!(env["SCARAB_PUSH_LAYOUTS"], none, "{results:?}");
        assert_eq!(env["SCARAB_PUSH_LAYOUT_COUNT"], "1");
    }
}

// Attack: a branch name (git allows `,` and `=`) templated into the build library's `image` and `cache_name` adds buildctl output options to the build Step, or crane arguments to the push Step, when it launches. Safe outcome: the rendered value fails the input's `validate:` rule and the launch of either Step is refused; a plain branch renders.
#[test]
fn the_build_library_refuses_a_branch_name_that_adds_buildctl_options_at_launch() {
    let ir = compile_with_libraries(
        r#"
            on: { push: {} }
            steps:
              - id: image
                invoke: lib:scarab-ci::image::build
                with:
                  image: "registry.example/app:${{ event.branch }}"
                  push: "true"
                  cache: s3
                  cache_bucket: acme-cache
                  cache_region: ap-south-1
                  cache_name: "app/${{ event.branch }}"
            "#,
        &with_build_library(),
    )
    .unwrap();
    let launch = |id: &str, branch: &str| {
        let step = ir.steps.iter().find(|s| s.id == id).unwrap();
        let event = json!({ "branch": branch });
        render(
            Templates {
                image: &step.image,
                command: &step.command,
                env: &step.env,
            },
            step.scope.as_ref(),
            &step.matrix_values,
            Facts::Launch {
                params: &BTreeMap::new(),
                declared: &[],
                results: &Results::new(),
                statuses: &Default::default(),
                event: event.as_object().unwrap(),
            },
        )
        .map(|r| r.env.into_iter().collect::<BTreeMap<_, _>>())
    };
    for id in ["image/build[arch=native]", "image/push"] {
        for branch in [
            "main,push=true",
            "main,registry.insecure=true",
            "main,mode=max",
            "a b",
            "main\n--opt",
            "x=y",
        ] {
            assert!(launch(id, branch).is_err(), "{id}: {branch:?} rendered");
        }
    }
    let env = launch("image/build[arch=native]", "main").unwrap();
    assert_eq!(env["SCARAB_BUILD_IMAGE"], "registry.example/app:main");
    assert_eq!(env["SCARAB_BUILD_CACHE_NAME"], "app/main");
    assert_eq!(env["SCARAB_BUILD_PLATFORM"], "native");
    let env = launch("image/push", "main").unwrap();
    assert_eq!(env["SCARAB_PUSH_IMAGE"], "registry.example/app:main");
    assert_eq!(env["SCARAB_PUSH"], "true");
}

/// No Pipeline or library Step may set the env Scarab uses to tell a
/// sandboxed Step it runs for a fork pull request.
#[test]
fn no_step_may_set_the_fork_pull_request_env() {
    let errs = errors(
        "steps: [{ id: s, image: busybox, command: [echo], env: [[SCARAB_FORK_PR, \"false\"]] }]",
    );
    assert!(
        errs.iter()
            .any(|e| e.starts_with("step `s`: env `SCARAB_FORK_PR`")),
        "{errs:?}"
    );
    let lib = SANDBOXED_LIB.replace(
        "            security:",
        "            env: [[SCARAB_FORK_PR, \"false\"]]\n            security:",
    );
    let libraries = Libraries {
        installed: installed(&[("acme/b", "github.com/acme/libs//b.yaml@0", lib.as_str())]),
        ..Default::default()
    };
    let errs = library_errors("steps: [{ id: b, invoke: lib:acme/b }]", &libraries);
    assert!(
        errs.iter().any(|e| e.contains("env `SCARAB_FORK_PR`")),
        "{errs:?}"
    );
}

/// No Pipeline or library Step may set the env the executor uses to tell a
/// sandboxed Step whether its Pod lets BuildKit use its process sandbox
/// (git-bug dfa1b5f).
#[test]
fn no_step_may_set_the_buildkit_process_sandbox_env() {
    let errs = errors(
        "steps: [{ id: s, image: busybox, command: [echo], env: [[SCARAB_BUILDKIT_PROCESS_SANDBOX, \"true\"]] }]",
    );
    assert!(
        errs.iter()
            .any(|e| e.starts_with("step `s`: env `SCARAB_BUILDKIT_PROCESS_SANDBOX`")),
        "{errs:?}"
    );
    let lib = SANDBOXED_LIB.replace(
        "            security:",
        "            env: [[SCARAB_BUILDKIT_PROCESS_SANDBOX, \"true\"]]\n            security:",
    );
    let libraries = Libraries {
        installed: installed(&[("acme/b", "github.com/acme/libs//b.yaml@0", lib.as_str())]),
        ..Default::default()
    };
    let errs = library_errors("steps: [{ id: b, invoke: lib:acme/b }]", &libraries);
    assert!(
        errs.iter()
            .any(|e| e.contains("env `SCARAB_BUILDKIT_PROCESS_SANDBOX`")),
        "{errs:?}"
    );
    assert!(crate::scarab_sets_env(crate::BUILDKIT_PROCESS_SANDBOX_ENV));
}

// Attack: a library's push Step (registry_auth, no sandbox) passes a caller's input into its command or into an env name a program runs as code (`LD_PRELOAD`), so the caller picks what runs beside the registry credential. Safe outcome: the same rule as a sandboxed or forge_token Step; the image and command are written in full and a templated value reaches only a `SCARAB_<NAME>` env.
#[test]
fn a_registry_auth_step_takes_outside_values_only_through_scarab_env() {
    let lib = "kind: library\ninterface: { inputs: [{ name: x, type: string, validate: 'value.matches(\"^[a-z]+$\")' }] }\nsteps:\n  - id: push\n    image: alpine\n    registry_auth: true\n    command: [sh, -c, \"${{ inputs.x }}\"]\n    env: [[LD_PRELOAD, \"${{ inputs.x }}\"], [SCARAB_X, \"${{ inputs.x }}\"]]\n";
    let libraries = Libraries {
        installed: installed(&[("acme/p", "github.com/acme/libs//p.yaml@0", lib)]),
        ..Default::default()
    };
    let errs = library_errors(
        "steps: [{ id: p, invoke: lib:acme/p, with: { x: y } }]",
        &libraries,
    );
    for want in ["`command[2]` holds", "env `LD_PRELOAD` holds"] {
        assert!(
            errs.iter()
                .any(|e| e.contains(want) && e.contains("`registry_auth`")),
            "{want}: {errs:?}"
        );
    }
    assert!(
        !errs.iter().any(|e| e.contains("env `SCARAB_X`")),
        "{errs:?}"
    );
}

// --- `registry_auth` from a library input (owner decision 2026-12-06) ---

/// A library with a push-like Step whose `registry_auth` is its `push`
/// input, and an `image` input a caller may bind to an `event` template.
const REGISTRY_AUTH_LIB: &str = r#"
interface:
  inputs:
    - { name: push, type: boolean, required: false, default: false }
    - { name: image, type: string, required: false, default: "registry.example/app:1", validate: 'value.matches("^[a-z0-9./:-]+$")' }
steps:
  - id: push
    image: alpine
    command: [echo]
    registry_auth: ${{ inputs.push }}
    env: [[SCARAB_IMAGE, "${{ inputs.image }}"]]
"#;

/// A Pipeline that invokes [`REGISTRY_AUTH_LIB`] with `with`, after a Step
/// `x` that declares the result `ok`.
fn registry_auth_pipeline(with: &str) -> String {
    format!(
        "interface: {{ inputs: [{{ name: go, type: boolean, required: false, default: false }}] }}\n\
         steps:\n  \
         - {{ id: x, image: alpine, command: [echo], results: [ok] }}\n  \
         - {{ id: app, invoke: file:.scarab/lib/p.yaml, needs: [x], with: {with} }}\n"
    )
}

/// The push Step of [`registry_auth_pipeline`]`(with)` as Run creation
/// decides it with the launch parameters `params`, and the ids it decided
/// `false`.
fn decided(with: &str, params: serde_json::Value) -> (StepSpec, Vec<String>) {
    let mut ir = compile_with(
        &registry_auth_pipeline(with),
        &libs(&[(".scarab/lib/p.yaml", REGISTRY_AUTH_LIB)]),
    );
    assert_eq!(
        step_by_id(&ir, "app/push").registry_auth,
        RegistryAuth::Input("${{ inputs.push }}".into()),
        "the compiled IR keeps the input form until Run creation"
    );
    let params: BTreeMap<String, serde_json::Value> = serde_json::from_value(params).unwrap();
    let off = decide_registry_auth(&mut ir, &params);
    (step_by_id(&ir, "app/push").clone(), off)
}

/// The input's value decides: a literal, the default, or a run parameter
/// through the caller's template. A sibling input bound to an `event`
/// template, which has no value at Run creation, does not stop it.
#[test]
fn run_creation_decides_registry_auth_from_the_librarys_boolean_input() {
    let image = r#"image: "registry.example/app:${{ event.sha }}""#;
    for (with, params, asks) in [
        (format!("{{ push: true, {image} }}"), json!({}), true),
        (format!("{{ push: false, {image} }}"), json!({}), false),
        (format!("{{ {image} }}"), json!({}), false),
        (
            format!(r#"{{ push: "${{{{ inputs.go }}}}", {image} }}"#),
            json!({ "go": true }),
            true,
        ),
        (
            format!(r#"{{ push: "${{{{ inputs.go }}}}", {image} }}"#),
            json!({ "go": false }),
            false,
        ),
    ] {
        let (step, off) = decided(&with, params.clone());
        assert_eq!(
            step.registry_auth,
            RegistryAuth::Fixed(asks),
            "{with} {params}"
        );
        assert_eq!(step.registry_auth.asks(), asks, "{with} {params}");
        assert_eq!(off.is_empty(), asks, "{with} {params}: {off:?}");
    }
}

/// A `push` with no value when the Run is created asks for the credential:
/// a run parameter that is missing, a caller's template that reads a
/// Step's result or a trigger `event` field.
#[test]
fn a_registry_auth_input_not_known_at_run_creation_asks() {
    for with in [
        r#"{ push: "${{ inputs.go }}" }"#,
        r#"{ push: "${{ outputs.x.ok }}" }"#,
        r#"{ push: "${{ event.branch == 'main' }}" }"#,
        // This one evaluates on an empty event without an error (to
        // `false`), and to `true` at launch with the trigger's values.
        r#"{ push: "${{ has(event.branch) && event.branch == 'main' }}" }"#,
    ] {
        let (step, off) = decided(with, json!({}));
        assert_eq!(step.registry_auth, RegistryAuth::Fixed(true), "{with}");
        assert!(off.is_empty(), "{with}: {off:?}");
    }

    // A library that forwards its own `push` to the one that asks: the
    // outer caller's `event` template is not known, so neither is `push`.
    let outer = "interface:\n  inputs:\n    - { name: push, type: boolean, required: false, default: false }\nsteps:\n  - { id: inner, invoke: file:.scarab/lib/p.yaml, with: { push: \"${{ inputs.push }}\" } }\n";
    let mut ir = compile_with(
        "steps:\n  - { id: app, invoke: file:.scarab/lib/outer.yaml, with: { push: \"${{ has(event.branch) && event.branch == 'main' }}\" } }\n",
        &libs(&[
            (".scarab/lib/outer.yaml", outer),
            (".scarab/lib/p.yaml", REGISTRY_AUTH_LIB),
        ]),
    );
    let off = decide_registry_auth(&mut ir, &BTreeMap::new());
    assert_eq!(
        step_by_id(&ir, "app/inner/push").registry_auth,
        RegistryAuth::Fixed(true)
    );
    assert!(off.is_empty(), "{off:?}");
}

/// A stored IR's bool reads unchanged, `false` is left out of it, and the
/// input form round-trips as the text written.
#[test]
fn a_stored_registry_auth_reads_back_unchanged() {
    let read = |v: serde_json::Value| -> RegistryAuth { serde_json::from_value(v).unwrap() };
    assert_eq!(read(json!(true)), RegistryAuth::Fixed(true));
    assert_eq!(read(json!(false)), RegistryAuth::Fixed(false));
    let text = "${{ inputs.push }}";
    assert_eq!(read(json!(text)), RegistryAuth::Input(text.into()));
    assert_eq!(
        serde_json::to_value(RegistryAuth::Input(text.into())).unwrap(),
        json!(text)
    );
    assert!(serde_json::from_value::<RegistryAuth>(json!(1)).is_err());
    let step: StepSpec =
        serde_json::from_value(json!({ "id": "p", "image": "alpine", "registry_auth": true }))
            .unwrap();
    assert_eq!(step.registry_auth, RegistryAuth::Fixed(true));
    let off = StepSpec {
        registry_auth: RegistryAuth::Fixed(false),
        ..step
    };
    assert!(serde_json::to_value(&off)
        .unwrap()
        .get("registry_auth")
        .is_none());
}

/// Only exactly one read of a declared `boolean` input, in a library: any
/// other text, a string input, an input the library does not declare, and
/// the input form in a Step written in the Pipeline file are refused, each
/// naming the Step.
#[test]
fn registry_auth_takes_only_a_librarys_boolean_input() {
    let refused = |value: &str| {
        errors_with(
            &registry_auth_pipeline("{}"),
            &libs(&[(
                ".scarab/lib/p.yaml",
                &REGISTRY_AUTH_LIB.replace("${{ inputs.push }}", value),
            )]),
        )
    };
    for value in [
        r#""${{ !inputs.push }}""#,
        r#""${{ inputs.push }} ""#,
        r#""yes""#,
        r#""true""#,
    ] {
        let errs = refused(value);
        assert!(
            errs.iter()
                .any(|e| e.starts_with("step `app/push`: `registry_auth` is `")
                    && e.contains(
                        "exactly `${{ inputs.<name> }}` for one of its `boolean` inputs"
                    )),
            "{value}: {errs:?}"
        );
    }
    let errs = refused("${{ inputs.image }}");
    assert!(
        errs.iter().any(
            |e| e.contains("step `push`: `registry_auth` reads `inputs.image`")
                && e.contains("not a `boolean`")
        ),
        "{errs:?}"
    );
    let errs = refused("${{ inputs.nope }}");
    assert!(
        errs.iter().any(
            |e| e.contains("step `push`: `registry_auth` reads `inputs.nope`")
                && e.contains("does not declare")
        ),
        "{errs:?}"
    );
    let errs = errors(
        "interface: { inputs: [{ name: go, type: boolean, required: false, default: false }] }\n\
         steps:\n  - { id: p, image: alpine, command: [echo], registry_auth: \"${{ inputs.go }}\" }\n",
    );
    assert!(
        errs.iter().any(
            |e| e.starts_with("step `p`: `registry_auth` reads `inputs.go`")
                && e.contains("only a Step from a library")
        ),
        "{errs:?}"
    );
}
