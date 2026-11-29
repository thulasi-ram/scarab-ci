//! `libs/build.yaml`, the build library, as Run creation reads it through
//! the compiler: one build Step per value of `platforms` (issue #218 made the
//! builds a matrix), one credentialed push Step, which Step holds the
//! credential, which workspaces reach it, and what its env renders to at
//! launch. The scripts' behaviour is run in `scarab-executor-k8s`'s tests.

use std::collections::BTreeMap;

use scarab_pipeline::{
    check_installed_library, compile_with_libraries, render, Facts, InstalledLibrary, Libraries,
    PipelineError, PipelineIr, Results, Sandbox, StepSpec, Templates,
};
use sha2::{Digest, Sha256};

const BUILD: &str = include_str!("../../../libs/build.yaml");

const AMD64: &str = "sha256:1111111111111111111111111111111111111111111111111111111111111111";
const ARM64: &str = "sha256:2222222222222222222222222222222222222222222222222222222222222222";

fn libraries() -> Libraries {
    Libraries {
        installed: BTreeMap::from([(
            "thulasi-ram::scarab-ci::build".to_string(),
            InstalledLibrary {
                content: BUILD.to_string(),
                source: "github.com/thulasi-ram/scarab-ci//libs/build.yaml@1111111111111111111111111111111111111111".to_string(),
            },
        )]),
        ..Default::default()
    }
}

/// The first 32 hex characters of the SHA-256 of a build Step's id.
fn key(step: &str) -> String {
    let hex: String = Sha256::digest(step.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    hex[..32].to_string()
}

/// The layout path the build Step `step` reports in a Pod.
fn layout(step: &str) -> String {
    format!("/workspace/.scarab-build/{}/oci", key(step))
}

/// The invoke `x` of the build library, with `with` (a YAML flow map).
fn invoke(with: &str) -> PipelineIr {
    compile_with_libraries(&invoke_yaml("", with), &libraries())
        .unwrap_or_else(|e| panic!("{with}: {e:?}"))
}

/// A Pipeline of the one invoke `x`, with `more` (indented lines) before
/// its `with:`.
fn invoke_yaml(more: &str, with: &str) -> String {
    format!(
        "steps:\n  - id: x\n    invoke: lib:thulasi-ram::scarab-ci::build\n{more}    with: {with}\n"
    )
}

/// Two platforms, pushed.
const TWO: &str =
    r#"{ image: "registry.example/app:1", platforms: "linux/amd64,linux/arm64", push: "true" }"#;
/// The default platform, pushed.
const ONE: &str = r#"{ image: "registry.example/app:1", push: "true" }"#;

fn step<'a>(ir: &'a PipelineIr, id: &str) -> &'a StepSpec {
    ir.steps.iter().find(|s| s.id == id).unwrap_or_else(|| {
        panic!(
            "no step {id} in {:?}",
            ir.steps.iter().map(|s| &s.id).collect::<Vec<_>>()
        )
    })
}

/// Renders `step` as a launch does, with the results of its needs.
fn launch(step: &StepSpec, results: serde_json::Value) -> Result<Vec<(String, String)>, String> {
    let results: Results = serde_json::from_value(results).unwrap();
    let event = serde_json::json!({ "sha": "0123456789abcdef0123456789abcdef01234567" });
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
            event: event.as_object().unwrap(),
        },
    )
    .map(|r| r.env)
}

fn get<'a>(env: &'a [(String, String)], name: &str) -> &'a str {
    env.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .unwrap_or_else(|| panic!("no {name} in {env:?}"))
}

/// The build instances for `TWO`, and for the default `platforms`.
const AMD: &str = "x/build[arch=linux/amd64]";
const ARM: &str = "x/build[arch=linux/arm64]";
const NATIVE: &str = "x/build[arch=native]";

/// The ids of the build instances of `ir`, in the order they compiled.
fn build_ids(ir: &PipelineIr) -> Vec<&str> {
    ir.steps
        .iter()
        .map(|s| s.id.as_str())
        .filter(|id| id.starts_with("x/build["))
        .collect()
}

/// An `image` result as the BuildKit script publishes it for the build
/// Step `id`: BuildKit's digest, `digest`, and the layout keyed by `id`.
fn image_result(id: &str, digest: &str) -> serde_json::Value {
    serde_json::json!({ "image": {
        "containerimage.digest": digest, "digest": digest, "layout": layout(id),
    } })
}

/// The library writes one build Step; its instances differ only by the
/// platform each builds: same image, command and sandbox, and at launch the
/// same env but SCARAB_BUILD_PLATFORM. A `native` build runs the same
/// script and image too.
#[test]
fn build_instances_differ_only_by_platform() {
    let ir = invoke(TWO);
    assert_eq!(build_ids(&ir), [AMD, ARM]);
    let (amd64, arm64) = (step(&ir, AMD), step(&ir, ARM));
    assert_eq!(arm64.command, amd64.command);
    assert_eq!(arm64.security, amd64.security);
    assert_eq!(arm64.image, amd64.image);
    let a = launch(amd64, serde_json::json!({})).unwrap();
    let b = launch(arm64, serde_json::json!({})).unwrap();
    let names = |env: &[(String, String)]| env.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
    assert_eq!(names(&a), names(&b));
    let differ: Vec<&str> = a
        .iter()
        .zip(&b)
        .filter(|(x, y)| x.1 != y.1)
        .map(|(x, _)| x.0.as_str())
        .collect();
    assert_eq!(differ, ["SCARAB_BUILD_PLATFORM"]);
    let native = invoke(ONE);
    let native = step(&native, NATIVE);
    assert_eq!(native.command, amd64.command);
    assert_eq!(native.image, amd64.image);
    let n = launch(native, serde_json::json!({})).unwrap();
    assert_eq!(names(&n), names(&a));
    assert_eq!(get(&n, "SCARAB_BUILD_PLATFORM"), "native");
    assert!(!BUILD.contains("<<:"), "a merge key in the file");
}

/// The file installs; exactly the push Step holds `registry_auth`, for
/// one platform or two, pushed or not; every BuildKit Step (each build
/// instance) runs in the `rootless-buildkit` sandbox with no credential,
/// from the pinned rootless BuildKit image; the push Step runs crane, from
/// a pinned image, as uid 1000 with no sandbox, no secret and no forge
/// token, and no input reaches any command.
#[test]
fn only_the_push_step_holds_registry_auth() {
    check_installed_library("thulasi-ram::scarab-ci::build", BUILD, &BTreeMap::new())
        .expect("libs/build.yaml installs");
    for (with, builds) in [
        (ONE, vec![NATIVE]),
        (r#"{ image: "registry.example/app:1" }"#, vec![NATIVE]),
        (TWO, vec![AMD, ARM]),
        (
            r#"{ image: "registry.example/app:1", platforms: "linux/arm64" }"#,
            vec![ARM],
        ),
    ] {
        let ir = invoke(with);
        let holding: Vec<&str> = ir
            .steps
            .iter()
            .filter(|s| s.registry_auth)
            .map(|s| s.id.as_str())
            .collect();
        assert_eq!(holding, ["x/push"], "{with}");
        for id in &builds {
            let s = step(&ir, id);
            assert_eq!(s.sandbox(), Some(Sandbox::RootlessBuildkit), "{with} {id}");
            assert!(!s.registry_auth, "{with} {id}");
            assert!(s.from_installed_library(), "{with} {id}");
            assert!(
                s.image.starts_with("moby/buildkit:rootless@sha256:"),
                "{}",
                s.image
            );
        }
        let s = step(&ir, "x/push");
        assert_eq!(s.sandbox(), None, "{with}");
        let security = s.security.as_ref().expect("a security block");
        assert_eq!(security.run_as_user, Some(1000), "{with}");
        assert!(!security.runs_as_root(), "{with}");
        assert!(
            s.secrets.is_empty() && s.forge_token.is_none() && s.services.is_empty(),
            "{with}"
        );
        assert!(
            s.image
                .starts_with("gcr.io/go-containerregistry/crane:debug@sha256:"),
            "{}",
            s.image
        );
        for s in &ir.steps {
            assert!(
                s.command.iter().all(|c| !c.contains("${{")),
                "an input in the command of {}",
                s.id
            );
        }
        assert_eq!(ir.steps.len(), builds.len() + 1, "{with}: no other Step");
    }
}

/// The credentialed push Step receives only the builds' workspaces
/// (`inputs:`, every build instance), not those of the Steps the invoke
/// needs, while it still waits for those (a `with:` that reads
/// `outputs.meta` adds `meta` to every library Step's needs). A Step that
/// needs the invoke waits for the push Step alone. One platform or two.
#[test]
fn the_push_step_receives_only_the_builds() {
    for (platforms, push, builds) in [
        ("linux/amd64,linux/arm64", "x/push", vec![AMD, ARM]),
        ("native", "x/push", vec![NATIVE]),
    ] {
        let yaml = format!(
            r#"
steps:
  - id: checkout
    image: alpine
    command: ["true"]
  - id: meta
    image: alpine
    command: ["true"]
    needs: [checkout]
    results: [tag]
  - id: x
    invoke: lib:thulasi-ram::scarab-ci::build
    needs: [checkout, meta]
    with:
      image: "registry.example/app:${{{{ outputs.meta.tag.value }}}}"
      platforms: "{platforms}"
      push: "true"
  - id: deploy
    image: alpine
    command: ["true"]
    needs: [x]
"#
        );
        let ir = compile_with_libraries(&yaml, &libraries())
            .unwrap_or_else(|e| panic!("{platforms}: {e:?}"));
        let p = step(&ir, push);
        let mut inputs = p.inputs.clone().expect("the push Step names its inputs");
        inputs.sort();
        assert_eq!(inputs, builds, "{platforms}");
        for need in builds.iter().copied().chain(["meta"]) {
            assert!(
                p.needs.0.iter().any(|n| n == need),
                "{platforms}: {push} needs {:?}",
                p.needs.0
            );
        }
        for b in &builds {
            let mut needs = step(&ir, b).needs.0.clone();
            needs.sort();
            assert_eq!(needs, ["checkout", "meta"], "{platforms} {b}");
        }
        assert_eq!(
            step(&ir, "deploy").needs.0,
            [push.to_string()],
            "{platforms}"
        );
    }
}

/// The push Step's `SCARAB_PUSH_LAYOUTS` template (a `map` over the list
/// of build instances, `has()` on each, and Scarab's `join`) renders one
/// `<layout> <digest>` line per build instance, in the order the instances
/// compiled, and `SCARAB_PUSH_LAYOUT_COUNT` is how many there are, for
/// `native` and for one, two and three platforms; the script decides from
/// that count whether to push one image or an index. A build that
/// published no `image`, or one without `layout` or `digest`, renders a
/// placeholder line naming its platform, which the script refuses; the
/// count does not change. An `image` result that is not an object fails
/// the render.
#[test]
fn the_push_template_renders_one_line_per_instance() {
    let digests = [AMD64, ARM64, &format!("sha256:{}", "3".repeat(64))];
    for (platforms, want) in [
        ("native", vec!["native"]),
        ("linux/amd64", vec!["linux/amd64"]),
        (
            "linux/amd64,linux/arm64",
            vec!["linux/amd64", "linux/arm64"],
        ),
        (
            "linux/amd64 linux/arm64,linux/riscv64",
            vec!["linux/amd64", "linux/arm64", "linux/riscv64"],
        ),
        (
            "linux/arm64,linux/amd64",
            vec!["linux/arm64", "linux/amd64"],
        ),
    ] {
        let ir = invoke(&format!(
            r#"{{ image: "registry.example/app:1", platforms: "{platforms}", push: "true" }}"#
        ));
        let ids = build_ids(&ir);
        let expected: Vec<String> = want.iter().map(|p| format!("x/build[arch={p}]")).collect();
        assert_eq!(ids, expected, "{platforms}");
        let mut results = serde_json::json!({});
        for (id, digest) in ids.iter().zip(digests) {
            results[*id] = image_result(id, digest);
        }
        let env =
            launch(step(&ir, "x/push"), results).unwrap_or_else(|e| panic!("{platforms}: {e}"));
        let lines: Vec<String> = ids
            .iter()
            .zip(digests)
            .map(|(id, d)| format!("{} {d}", layout(id)))
            .collect();
        assert_eq!(
            get(&env, "SCARAB_PUSH_LAYOUTS"),
            lines.join("\n"),
            "{platforms}"
        );
        assert_eq!(
            get(&env, "SCARAB_PUSH_LAYOUT_COUNT"),
            ids.len().to_string(),
            "{platforms}"
        );
        assert_eq!(get(&env, "SCARAB_PUSH"), "true", "{platforms}");
    }

    let ir = invoke(TWO);
    let push = step(&ir, "x/push");
    let first = format!("{} {AMD64}", layout(AMD));
    let placeholder = format!("{first}\n(linux/arm64 wrote no layout)");
    for (what, arm64) in [
        ("no arm64 result", None),
        ("an empty result", Some(serde_json::json!({}))),
        (
            "no layout",
            Some(
                serde_json::json!({ "image": { "containerimage.digest": ARM64, "digest": ARM64 } }),
            ),
        ),
        (
            "no digest",
            Some(
                serde_json::json!({ "image": { "containerimage.digest": ARM64, "layout": layout(ARM) } }),
            ),
        ),
    ] {
        let mut results = serde_json::json!({ AMD: image_result(AMD, AMD64) });
        if let Some(r) = arm64 {
            results[ARM] = r;
        }
        let env = launch(push, results).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(get(&env, "SCARAB_PUSH_LAYOUTS"), placeholder, "{what}");
        assert_eq!(get(&env, "SCARAB_PUSH_LAYOUT_COUNT"), "2", "{what}");
    }
    // Neither build published (a fork, or push: false): two placeholders,
    // which the script never reads, as it exits 0 first for either.
    let env = launch(push, serde_json::json!({})).unwrap();
    assert_eq!(
        get(&env, "SCARAB_PUSH_LAYOUTS"),
        "(linux/amd64 wrote no layout)\n(linux/arm64 wrote no layout)"
    );
    // A `native` build that published only its digest (push: false keeps
    // the image in BuildKit) renders the placeholder too.
    let ir = invoke(r#"{ image: "registry.example/app:1" }"#);
    let results = serde_json::json!({
        NATIVE: { "image": { "containerimage.digest": AMD64, "digest": AMD64 } },
    });
    let env = launch(step(&ir, "x/push"), results).unwrap();
    assert_eq!(get(&env, "SCARAB_PUSH_LAYOUTS"), "(native wrote no layout)");
    assert_eq!(get(&env, "SCARAB_PUSH_LAYOUT_COUNT"), "1");
    assert_eq!(get(&env, "SCARAB_PUSH"), "false");
    // An `image` result that is text, not an object: the render fails
    // rather than guess.
    let results = serde_json::json!({
        AMD: image_result(AMD, AMD64),
        ARM: { "image": "/workspace/.scarab-build/x/oci sha256:2" },
    });
    assert!(launch(push, results).is_err());
}

/// Each build instance is told its platform (`native` for the default,
/// which the script builds unchecked and caches under the name given; a
/// listed platform is checked and cached per architecture), is told
/// whether to write a layout (`push`), and has its own Step id, which is
/// the layout key's input (SCARAB_STEP is the Step id). No instance is
/// told anything else about the cache.
#[test]
fn each_build_instance_gets_its_platform() {
    for (with, push) in [
        (TWO, "true"),
        (
            r#"{ image: "registry.example/app:1", platforms: "linux/amd64 linux/arm64" }"#,
            "false",
        ),
    ] {
        let ir = invoke(with);
        for (id, platform) in [(AMD, "linux/amd64"), (ARM, "linux/arm64")] {
            let s = step(&ir, id);
            assert_eq!(
                s.matrix_values.get("arch").map(String::as_str),
                Some(platform)
            );
            let env = launch(s, serde_json::json!({})).unwrap();
            assert_eq!(get(&env, "SCARAB_BUILD_PLATFORM"), platform, "{id}");
            assert_eq!(get(&env, "SCARAB_BUILD_PUSH"), push, "{id}");
            assert!(
                !env.iter().any(|(k, _)| k == "SCARAB_BUILD_CACHE_PER_ARCH"),
                "{id}"
            );
        }
    }
    for (with, push) in [
        (ONE, "true"),
        (r#"{ image: "registry.example/app:1" }"#, "false"),
    ] {
        let ir = invoke(with);
        let s = step(&ir, NATIVE);
        assert_eq!(
            s.matrix_values.get("arch").map(String::as_str),
            Some("native")
        );
        let env = launch(s, serde_json::json!({})).unwrap();
        assert_eq!(get(&env, "SCARAB_BUILD_PLATFORM"), "native");
        assert_eq!(get(&env, "SCARAB_BUILD_PUSH"), push);
    }
    assert_ne!(layout(AMD), layout(ARM));
    assert_ne!(layout(AMD), layout(NATIVE));
}

/// With no `platforms` the default builds `native`, one instance; a list
/// gives one build instance per platform, which is all the push Step needs
/// and reads. The library's output is `push` alone, for any `platforms`
/// and with `push: false` too: the push Step is always there, and its
/// script does nothing when `push` is false.
#[test]
fn platforms_default_and_with_choose_the_instances() {
    let ir = invoke(r#"{ image: "registry.example/app:1" }"#);
    assert_eq!(build_ids(&ir), [NATIVE]);
    let push = step(&ir, "x/push");
    assert_eq!(push.needs.0, [NATIVE]);
    assert_eq!(push.inputs.as_deref(), Some(&[NATIVE.to_string()][..]));
    assert_eq!(ir.steps.len(), 2);
    let ir = invoke(TWO);
    assert_eq!(build_ids(&ir), [AMD, ARM]);
    let ir = invoke(r#"{ image: "registry.example/app:1", platforms: "linux/arm64" }"#);
    assert_eq!(build_ids(&ir), [ARM]);
    let push = step(&ir, "x/push");
    assert_eq!(push.needs.0, [ARM]);
    assert_eq!(push.inputs.as_deref(), Some(&[ARM.to_string()][..]));
    assert_eq!(ir.steps.len(), 2);
    let lib: PipelineIr = serde_yaml::from_str(BUILD).unwrap();
    assert_eq!(lib.interface.output_names(), ["push"]);
}

/// `platforms` takes `native` alone, or `linux/<architecture>[/<variant>]`
/// of the architectures the build script knows, separated by commas or
/// white space; anything else, `native` beside a listed platform included,
/// is refused when the Pipeline compiles, naming the input. A doubled comma
/// is an empty piece the engine drops. An empty value is refused too: the
/// compiler makes no matrix Step with no instance, which is why the node's
/// own platform has a name.
#[test]
fn platforms_validate_accepts_and_refuses() {
    let with = |platforms: &str| {
        compile_with_libraries(
            &invoke_yaml(
                "",
                &format!(r#"{{ image: "registry.example/app:1", platforms: "{platforms}" }}"#),
            ),
            &libraries(),
        )
    };
    for (platforms, instances) in [
        ("native", 1),
        (" native,", 1),
        ("linux/amd64", 1),
        ("linux/amd64, linux/arm64", 2),
        ("linux/amd64/v3", 1),
        ("linux/arm/v7", 1),
        ("linux/amd64\\tlinux/arm64", 2),
        ("linux/amd64\\nlinux/arm64\\n", 2),
        ("linux/amd64,,linux/arm64", 2),
    ] {
        let ir = with(platforms).unwrap_or_else(|e| panic!("{platforms}: {e:?}"));
        assert_eq!(build_ids(&ir).len(), instances, "{platforms}");
    }
    for platforms in [
        "linux/arm64/v8",
        "linux/amd64/v1",
        "windows/amd64",
        "amd64",
        "",
        "linux/amd64;id",
        // Platforms the build script's node check cannot decide.
        "linux/386",
        "linux/arm",
        "linux/mipsle",
        "linux/arm,linux/arm/v7",
        // `native` is the node's own platform, alone.
        "native,linux/amd64",
        "linux/amd64 native",
        "native native",
        "Native",
        "linux/native",
    ] {
        match with(platforms) {
            Err(PipelineError::Validation(errs)) => assert!(
                errs.iter().any(|e| e.contains("input `platforms`")
                    && e.contains("failed validation `value.matches(")),
                "{platforms:?}: {errs:?}"
            ),
            other => panic!("{platforms:?}: expected a refusal, got {other:?}"),
        }
    }
}

/// A caller places each build instance by its coordinate; every compiled
/// Step holds a plain list.
#[test]
fn coordinate_keys_place_each_build_instance() {
    let ir = compile_with_libraries(
        r#"
steps:
  - id: x
    invoke: lib:thulasi-ram::scarab-ci::build
    placement_profiles:
      "build[arch=linux/amd64]": [amd64]
      "build[arch=linux/arm64]": [arm64]
      push: [amd64, ecr-push]
    with: { image: "registry.example/app:1", platforms: "linux/amd64,linux/arm64", push: "true" }
"#,
        &libraries(),
    )
    .unwrap();
    for (id, want) in [
        (AMD, vec!["amd64"]),
        (ARM, vec!["arm64"]),
        ("x/push", vec!["amd64", "ecr-push"]),
    ] {
        assert_eq!(
            step(&ir, id).placement_profiles.compiled().unwrap(),
            want.as_slice(),
            "{id}"
        );
    }
}

/// The map keys a caller wrote before builds were a matrix (`amd64:`,
/// `arm64:`) are refused, naming the coordinate to write instead.
#[test]
fn old_arch_keys_are_refused_naming_the_coordinate() {
    let errs = match compile_with_libraries(
        r#"
steps:
  - id: x
    invoke: lib:thulasi-ram::scarab-ci::build
    placement_profiles: { amd64: [amd64], arm64: [arm64], push: [ecr-push] }
    with: { image: "registry.example/app:1", platforms: "linux/amd64,linux/arm64", push: "true" }
"#,
        &libraries(),
    ) {
        Err(PipelineError::Validation(errs)) => errs,
        other => panic!("expected a refusal, got {other:?}"),
    };
    for arch in ["amd64", "arm64"] {
        let want = format!(
            "step `x`: `placement_profiles` names step `{arch}`, which library \
             `lib:thulasi-ram::scarab-ci::build` does not have; to place one \
             instance of a matrix Step, write its coordinate: `build[arch=linux/{arch}]`"
        );
        assert!(errs.iter().any(|e| e == &want), "{want}\n{errs:?}");
    }
}

/// What Run creation stores and a Policy reads is unchanged in shape: no
/// Step holds a matrix or a placement map, every `placement_profiles` is a
/// list, and no `placement` key appears anywhere in the IR.
#[test]
fn compiled_ir_has_plain_lists_only() {
    let ir = compile_with_libraries(
        r#"
steps:
  - id: x
    invoke: lib:thulasi-ram::scarab-ci::build
    placement_profiles:
      "build[arch=linux/amd64]": [amd64]
      build: [other]
      push: [ecr-push]
    with: { image: "registry.example/app:1", platforms: "linux/amd64,linux/arm64", push: "true" }
"#,
        &libraries(),
    )
    .unwrap();
    let json = serde_json::to_value(&ir).unwrap();
    for s in json["steps"].as_array().unwrap() {
        assert!(s.get("matrix").is_none_or(|m| m.is_null()), "{s}");
        assert!(
            s.get("placement_profiles").is_none_or(|p| p.is_array()),
            "{s}"
        );
    }
    fn no_placement_key(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::Object(m) => {
                !m.contains_key("placement") && m.values().all(no_placement_key)
            }
            serde_json::Value::Array(a) => a.iter().all(no_placement_key),
            _ => true,
        }
    }
    assert!(no_placement_key(&json));
    assert_eq!(
        step(&ir, ARM).placement_profiles.compiled().unwrap(),
        ["other"]
    );
}

/// The `with:` callers wrote for the old build.yaml (the dogfood Pipeline's
/// invoke among them) still compile, with the same input names, types and
/// defaults, and new inputs only after them or with defaults that keep the
/// old behaviour (`platforms: native`, `push: false`). A build-multiarch
/// caller's `with:` compiles once it names its platforms and `push`.
#[test]
fn the_with_shapes_callers_use_still_compile() {
    let lib: PipelineIr = serde_yaml::from_str(BUILD).unwrap();
    let inputs: Vec<serde_json::Value> = lib
        .interface
        .inputs
        .iter()
        .map(|p| {
            serde_json::json!([
                p.name,
                serde_json::to_value(p.r#type).unwrap(),
                p.required,
                p.default,
            ])
        })
        .collect();
    assert_eq!(
        serde_json::Value::Array(inputs),
        serde_json::json!([
            ["image", "string", true, null],
            ["context", "string", false, "."],
            ["dockerfile", "string", false, "Dockerfile"],
            ["platforms", "string", false, "native"],
            ["push", "boolean", false, false],
            ["insecure_push", "boolean", false, false],
            ["build_args", "string", false, ""],
            ["cache", "choice", false, "none"],
            ["cache_bucket", "string", false, ""],
            ["cache_region", "string", false, ""],
            ["cache_name", "string", false, ""],
            ["extra_tags", "string", false, ""],
            ["arch_tags", "boolean", false, true],
        ])
    );
    assert_eq!(lib.interface.output_names(), ["push"]);

    // The dogfood Pipeline's build invoke: an image with no tag, not pushed.
    let ir = invoke(
        r#"{ context: docker/clone, dockerfile: Dockerfile, image: ghcr.io/thulasi-ram/scarab-clone, push: "false" }"#,
    );
    assert_eq!(build_ids(&ir), [NATIVE]);
    // build.yaml as a pushing caller wrote it, with the cache, and an image
    // by digest, which compiles (the push Step's script refuses to push it).
    invoke(
        r#"{ image: "registry.example/app:1", push: "true", insecure_push: "false", build_args: "A=1", cache: s3, cache_bucket: acme-cache, cache_region: ap-south-1, cache_name: app }"#,
    );
    invoke(&format!(r#"{{ image: "registry.example/app@{AMD64}" }}"#));
    // build-multiarch as its callers wrote it, plus its default platforms
    // and `push`, which it always did.
    invoke(
        r#"{ image: "registry.example/app:1", extra_tags: "latest 1", arch_tags: "false", platforms: "linux/amd64,linux/arm64", push: "true" }"#,
    );
    // The inputs of the removed libraries are refused by name.
    for with in [
        r#"{ image: "registry.example/app:1", images: "x" }"#,
        r#"{ image: "registry.example/app:1", layouts: "x" }"#,
        r#"{ image: "registry.example/app:1", insecure: "true" }"#,
    ] {
        match compile_with_libraries(&invoke_yaml("", with), &libraries()) {
            Err(PipelineError::Validation(errs)) => {
                let name = with.split(", ").nth(1).unwrap().split(':').next().unwrap();
                assert!(
                    errs.iter()
                        .any(|e| e.contains(&format!("unknown input `{name}`"))),
                    "{with}: {errs:?}"
                );
            }
            other => panic!("{with}: expected a refusal, got {other:?}"),
        }
    }
}

/// A literal `with:` is checked when the Pipeline compiles: `image` by
/// the build's rule (a tag and a digest are optional, a `,` is refused; the
/// push Step's script needs no digest when it pushes), each extra tag by
/// the tag rule, and the booleans as booleans.
#[test]
fn literal_inputs_are_checked_at_compile() {
    let refused = |with: &str, input: &str| match compile_with_libraries(
        &invoke_yaml("", with),
        &libraries(),
    ) {
        Err(PipelineError::Validation(errs)) => assert!(
            errs.iter().any(|e| e.contains(&format!("input `{input}`"))),
            "{with}: {errs:?}"
        ),
        other => panic!("{with}: expected a refusal, got {other:?}"),
    };
    for image in [
        "registry.example/app:1,x",
        "-t/app:1",
        "registry.example/app@sha256:abc",
        "Registry.example/app:1",
    ] {
        refused(&format!(r#"{{ image: "{image}", push: "true" }}"#), "image");
    }
    for tags in ["-x", "a,b", "a:b", "a/b", &"t".repeat(129), "latest\n\nx\t"] {
        refused(
            &format!(r#"{{ image: "registry.example/app:1", extra_tags: "{tags}" }}"#),
            "extra_tags",
        );
    }
    for (input, value) in [
        ("push", "maybe"),
        ("insecure_push", "maybe"),
        ("arch_tags", "maybe"),
    ] {
        refused(
            &format!(r#"{{ image: "registry.example/app:1", {input}: "{value}" }}"#),
            input,
        );
    }
    for tags in ["", "latest", "latest 1.2.0\nmain", " v1 \n"] {
        invoke(&format!(
            r#"{{ image: "registry.example:5000/app:1.2.0", push: "true", extra_tags: "{tags}" }}"#
        ));
    }
}

/// The placement forms a caller writes for the default `native` build:
/// the list reaches both Steps; the map places the build instance by the
/// authored id `build` or by its coordinate `build[arch=native]`, and the
/// push Step by `push`. The build Step's id before it was a matrix Step,
/// `image`, is refused.
#[test]
fn every_placement_form_places_a_native_build() {
    let placed = |more: &str| {
        let ir = compile_with_libraries(&invoke_yaml(more, ONE), &libraries())
            .unwrap_or_else(|e| panic!("{more}: {e:?}"));
        [NATIVE, "x/push"].map(|id| {
            step(&ir, id)
                .placement_profiles
                .compiled()
                .unwrap()
                .to_vec()
        })
    };
    assert_eq!(
        placed("    placement_profiles: [arm64]\n"),
        [vec!["arm64"], vec!["arm64"]]
    );
    for key in ["build", "\"build[arch=native]\""] {
        assert_eq!(
            placed(&format!(
                "    placement_profiles: {{ {key}: [arm64], push: [ecr-push] }}\n"
            )),
            [vec!["arm64"], vec!["ecr-push"]],
            "{key}"
        );
    }
    match compile_with_libraries(
        &invoke_yaml(
            "    placement_profiles: { image: [arm64], push: [ecr-push] }\n",
            ONE,
        ),
        &libraries(),
    ) {
        Err(PipelineError::Validation(errs)) => assert!(
            errs.iter().any(|e| e
                == "step `x`: `placement_profiles` names step `image`, which library \
                    `lib:thulasi-ram::scarab-ci::build` does not have"),
            "{errs:?}"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// Attack (red team): a Pipeline writes its own matrix Step `app/build`
// after the build invoke `app`, so its instances would take the
// names of the library's build instances, and the credentialed push Step
// would read their results and workspaces. Safe outcome: the Pipeline
// does not compile, naming the id; a `test/unit` id beside no invoke `test`
// still compiles.
#[test]
fn an_authored_step_under_the_invoke_prefix_is_refused() {
    let errs = match compile_with_libraries(
        r#"
steps:
  - id: app
    invoke: lib:thulasi-ram::scarab-ci::build
    with: { image: "registry.example/app:1" }
  - id: app/build
    image: alpine
    command: [echo]
    matrix: { dimensions: { arch: [linux/amd64] } }
"#,
        &libraries(),
    ) {
        Err(PipelineError::Validation(errs)) => errs,
        other => panic!("expected a refusal, got {other:?}"),
    };
    let want = "step `app/build`: its id starts with `app/`, the name of the Steps that invoke \
                `app` inlines; give it another id";
    assert!(errs.iter().any(|e| e == want), "{errs:?}");

    compile_with_libraries(
        r#"
steps:
  - id: app
    invoke: lib:thulasi-ram::scarab-ci::build
    with: { image: "registry.example/app:1" }
  - { id: test/unit, image: alpine, command: [echo] }
"#,
        &libraries(),
    )
    .expect("an id under no invoke's prefix compiles");
}

/// The repository's own Pipelines compile. ci.yaml stays at the IR version
/// it had before instance lists and `join`; dogfood.yaml invokes the build
/// library, whose push Step reads its build instances as a list, so it
/// compiles at that version, and its build is one `native` instance that
/// is not pushed.
#[test]
fn the_repository_pipelines_compile() {
    let mut libraries = libraries();
    libraries.installed.insert(
        "thulasi-ram::scarab-ci::clone".to_string(),
        InstalledLibrary {
            content: include_str!("../../scarab-testkit/fixtures/libraries/clone.yaml").to_string(),
            source: "github.com/thulasi-ram/scarab-ci//libs/clone.yaml@1111111111111111111111111111111111111111".to_string(),
        },
    );
    libraries.files.insert(
        ".scarab/lib/notify.yaml".to_string(),
        include_str!("../../../.scarab/lib/notify.yaml").to_string(),
    );
    let compile = |name: &str, yaml: &str| {
        compile_with_libraries(yaml, &libraries)
            .unwrap_or_else(|e| panic!("{name} compiles: {e:?}"))
    };
    let ci = compile("ci.yaml", include_str!("../../../.scarab/ci.yaml"));
    assert!(
        ci.ir_version < scarab_pipeline::IR_VERSION_INSTANCES,
        "ci.yaml: version {}",
        ci.ir_version
    );
    let dogfood = compile(
        "dogfood.yaml",
        include_str!("../../../.scarab/dogfood.yaml"),
    );
    assert_eq!(dogfood.ir_version, scarab_pipeline::IR_VERSION_INSTANCES);
    let build = step(&dogfood, "build/build[arch=native]");
    let env = launch(build, serde_json::json!({})).unwrap();
    assert_eq!(get(&env, "SCARAB_BUILD_PUSH"), "false");
    assert_eq!(get(&env, "SCARAB_BUILD_PLATFORM"), "native");
    assert!(step(&dogfood, "build/push").registry_auth);
}
