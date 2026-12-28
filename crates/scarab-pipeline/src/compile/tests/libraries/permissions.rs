//! A library's `permissions:` list (ADR 0099): what the check refuses, the
//! list Scarab builds, what the compiler writes on a Step, and what an
//! upgrade shows as new or changed.

use crate::compile::permissions::{
    asked_permissions, permission_changes, AskedPermission, PermissionChange,
};
use crate::compile::tests::{
    errors, errors_with, library_errors, step_by_id, BUILD_LIBRARY, CLONE_LIBRARY,
};
use crate::compile::{
    check_installed_library, compile_with_libraries, InstalledLibrary, Libraries,
};
use crate::ir::{PipelineIr, IR_VERSION_IDENTITY_TARGETS, IR_VERSION_LIBRARY_PERMISSIONS};
use crate::render::decide_library_identities;
use crate::step::StepSpec;
use serde_json::json;
use std::collections::BTreeMap;

/// The library of ADR 0099 §1.
const IMAGE_LIB: &str = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: registry, reason: Pushes the image, optional: true }
  secrets:
    - { name: npm_token, reason: Private packages in the Dockerfile }
  build_sandbox: { reason: Runs BuildKit }
  registry_credential: { reason: Pushes the image, optional: true }
interface:
  inputs:
    - { name: push, type: boolean, required: false, default: false }
    - { name: tag, type: string, required: false, default: latest, validate: 'value.matches("^[a-z0-9.-]+$")' }
steps:
  - id: build
    image: buildkit:1
    security: { sandbox: rootless-buildkit }
    secrets: [npm_token]
  - id: push
    image: crane:1
    needs: [build]
    registry_auth: ${{ inputs.push }}
    identities: [{ name: registry, if: "${{ inputs.push }}" }]
    env: [[SCARAB_PUSH_TAG, "${{ inputs.tag }}"]]
"#;

const SOURCE: &str = "github.com/scarab-ci/image//build.yaml@abc";

fn library(source: &str, content: &str, chosen: &[(&str, &str)]) -> InstalledLibrary {
    InstalledLibrary {
        content: content.to_string(),
        source: source.to_string(),
        cloud_identities: chosen
            .iter()
            .map(|(entry, identity)| (entry.to_string(), identity.to_string()))
            .collect(),
    }
}

fn compile_lib(yaml: &str, installed: &[(&str, InstalledLibrary)]) -> PipelineIr {
    compile_with_libraries(
        yaml,
        &Libraries {
            installed: installed
                .iter()
                .map(|(name, l)| (name.to_string(), l.clone()))
                .collect(),
            ..Default::default()
        },
    )
    .expect("expected valid pipeline")
}

fn library_env(step: &StepSpec) -> Vec<(&str, &str)> {
    step.env
        .iter()
        .filter(|(n, _)| n.starts_with("SCARAB_LIBRARY_IDENTITY_"))
        .map(|(n, v)| (n.as_str(), v.as_str()))
        .collect()
}

/// `text` with `old` replaced, which must be there.
fn with(text: &str, old: &str, new: &str) -> String {
    assert!(text.contains(old), "no `{old}`");
    text.replacen(old, new, 1)
}

/// The list against the Steps, and the rules of a Step that may hold an
/// identity. Each case changes one thing in a file that passes, and the
/// message names it. Kills: a list that is only read, never compared; a
/// holder rule that waits for the org to choose an identity.
#[test]
fn the_check_names_what_a_library_list_gets_wrong() {
    let check =
        |lib: &str| check_installed_library("scarab-ci::image::build", lib, &BTreeMap::new());
    check(IMAGE_LIB).unwrap();

    let push_env = r#"env: [[SCARAB_PUSH_TAG, "${{ inputs.tag }}"]]"#;
    let cases: Vec<(String, &[&str])> = vec![
        (
            with(
                IMAGE_LIB,
                "secrets: [npm_token]",
                "secrets: [npm_token, db_password]",
            ),
            &["step `build`", "secret:db_password", "does not list"],
        ),
        (
            with(
                IMAGE_LIB,
                "    security: { sandbox: rootless-buildkit }\n",
                "",
            ),
            &["`build_sandbox`", "no step"],
        ),
        (
            with(IMAGE_LIB, "requires: { scarab: \">=0.26.0\" }\n", ""),
            &["requires"],
        ),
        (with(IMAGE_LIB, ">=0.26.0", ">0.25.9, <1"), &["requires"]),
        (
            with(
                IMAGE_LIB,
                "Private packages in the Dockerfile }",
                "Private packages, optional: true }",
            ),
            &["`permissions.secrets`", "needs Scarab 0.27.0"],
        ),
        (
            with(
                IMAGE_LIB,
                "Runs BuildKit }",
                "Runs BuildKit, optional: true }",
            ),
            &["build_sandbox", "does not work without it"],
        ),
        (
            with(IMAGE_LIB, "reason: Runs BuildKit", "reason: \"\""),
            &["build_sandbox", "1 to 200 characters"],
        ),
        (
            with(
                IMAGE_LIB,
                r#"if: "${{ inputs.push }}""#,
                r#"if: "${{ inputs.tag }}""#,
            ),
            &["entry `registry`", "inputs.tag", "not a `boolean`"],
        ),
        (
            with(
                IMAGE_LIB,
                r#"if: "${{ inputs.push }}""#,
                r#"if: "${{ !inputs.push }}""#,
            ),
            &["entry `registry`", "exactly"],
        ),
        (
            with(
                IMAGE_LIB,
                push_env,
                r#"env: [[SCARAB_LIBRARY_IDENTITY_REGISTRY, "${{ inputs.tag }}"]]"#,
            ),
            &["step `push`", "SCARAB_LIBRARY_IDENTITY_REGISTRY"],
        ),
        // A library with no list asks for no identity.
        (
            "kind: library\nsteps: [{ id: a, image: busybox, identities: [ecr-push] }]\n".into(),
            &["step `a`", "no `permissions:` list"],
        ),
        // The Step that may hold an identity, checked before the org chose
        // one. Without `registry_auth`, whose rules are the same.
        (
            with(
                &with(IMAGE_LIB, "    registry_auth: ${{ inputs.push }}\n", ""),
                "  registry_credential: { reason: Pushes the image, optional: true }\n",
                "",
            )
            .replace(push_env, r#"command: [push, "${{ inputs.tag }}"]"#),
            &["library/push", "`command[1]`", "`identities`"],
        ),
        (
            with(
                &with(IMAGE_LIB, "    registry_auth: ${{ inputs.push }}\n", ""),
                "  registry_credential: { reason: Pushes the image, optional: true }\n",
                "",
            )
            .replace(push_env, "services: [{ image: registry:2 }]"),
            &["library/push", "`services:`"],
        ),
        // A string its library does not check, beside an identity alone.
        (
            with(
                &with(
                    &with(IMAGE_LIB, "    registry_auth: ${{ inputs.push }}\n", ""),
                    "  registry_credential: { reason: Pushes the image, optional: true }\n",
                    "",
                ),
                r#", validate: 'value.matches("^[a-z0-9.-]+$")'"#,
                "",
            ),
            &[
                "input `tag`",
                "step `push`",
                "`identities`",
                "`validate:` rule",
            ],
        ),
    ];
    for (lib, expected) in cases {
        let errs = check(&lib).expect_err(&lib);
        assert!(
            errs.iter().any(|e| expected.iter().all(|x| e.contains(x))),
            "expected {expected:?} in {errs:?}"
        );
    }

    let errs = errors(
        "permissions: { build_sandbox: { reason: x } }\nsteps: [{ id: a, image: busybox }]\n",
    );
    assert!(
        errs[0].contains("only a library sets `permissions`"),
        "{errs:?}"
    );
}

/// A build library as it was before it had a list: a sandboxed build Step,
/// and a push Step with the registry credential.
const UNLISTED_BUILD: &str = r#"
kind: library
interface:
  inputs:
    - { name: push, type: boolean, required: false, default: false }
steps:
  - id: build
    image: buildkit:1
    security: { sandbox: rootless-buildkit }
  - id: push
    image: crane:1
    needs: [build]
    registry_auth: ${{ inputs.push }}
"#;

/// The list Scarab builds for a library that has none (the clone library,
/// and a build library before its list), and the build library's own list,
/// which is read as written.
#[test]
fn a_library_with_no_list_gets_one_built_from_its_steps() {
    let read = |content: &str| {
        let asked = asked_permissions(content).unwrap();
        assert!(!asked.declared);
        asked
            .entries
            .iter()
            .map(|e: &AskedPermission| {
                assert_eq!(e.reason, None);
                (
                    e.key.to_string(),
                    e.optional,
                    e.steps().join(","),
                    e.builds_dockerfile(),
                )
            })
            .collect::<Vec<_>>()
    };
    let entry = |key: &str, optional, steps: &str, dockerfile| {
        (key.to_string(), optional, steps.to_string(), dockerfile)
    };
    assert_eq!(
        read(UNLISTED_BUILD),
        vec![
            entry("build_sandbox", false, "build", true),
            entry("registry_credential", true, "push", false),
            // Its registry credential may be the forge's own.
            entry("forge_credentials", true, "push", false),
        ]
    );
    assert_eq!(
        read(CLONE_LIBRARY),
        vec![entry("forge_credentials", false, "git", false)]
    );

    let own = asked_permissions(BUILD_LIBRARY).unwrap();
    assert!(own.declared);
    assert_eq!(
        own.entries
            .iter()
            .map(|e| {
                assert!(e.reason.is_some(), "{}", e.key);
                entry(
                    &e.key.to_string(),
                    e.optional,
                    &e.steps().join(","),
                    e.builds_dockerfile(),
                )
            })
            .collect::<Vec<_>>(),
        vec![
            entry("cloud_identity:registry", true, "push", false),
            entry("build_sandbox", false, "build", true),
            entry("registry_credential", true, "push", false),
            entry("forge_credentials", true, "push", false),
        ]
    );
}

/// What a Step gets: the chosen name and the variable, on every matrix leg;
/// two entries with one identity ask for it once; an inner library uses the
/// choice of its own source. Kills: an entry with no choice looked up by its
/// own name, though the org has an identity called `registry` too.
#[test]
fn a_librarys_steps_get_the_identities_the_org_chose() {
    let two = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: registry, reason: Pushes the image }
    - { name: layer-cache, reason: Keeps layers, optional: true }
steps:
  - id: push
    image: crane:1
    identities: [registry, layer-cache]
    matrix: { dimensions: { arch: [amd64, arm64] } }
"#;
    let ir = compile_lib(
        "steps: [{ id: app, invoke: lib:two }]",
        &[(
            "two",
            library(
                "github.com/acme/two//two.yaml@1",
                two,
                &[("registry", "ecr-push"), ("layer-cache", "ecr-push")],
            ),
        )],
    );
    assert_eq!(ir.steps.len(), 2);
    assert_eq!(ir.ir_version, IR_VERSION_LIBRARY_PERMISSIONS);
    for leg in &ir.steps {
        assert_eq!(leg.identity_names(), ["ecr-push"], "{}", leg.id);
        assert_eq!(
            library_env(leg),
            [
                ("SCARAB_LIBRARY_IDENTITY_REGISTRY", "ecr-push"),
                ("SCARAB_LIBRARY_IDENTITY_LAYER_CACHE", "ecr-push"),
            ]
        );
    }

    // `outer` invokes the image library, whose source has no choice, and has
    // an entry of the same name with one.
    let outer = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: registry, reason: Signs the image }
steps:
  - { id: image, invoke: lib:image, with: { push: true } }
  - { id: sign, image: cosign:1, identities: [registry] }
"#;
    let ir = compile_lib(
        "environment: prod\nsteps: [{ id: app, invoke: lib:outer }]",
        &[
            (
                "outer",
                library(
                    "github.com/acme/outer//outer.yaml@1",
                    outer,
                    &[("registry", "sign")],
                ),
            ),
            ("image", library(SOURCE, IMAGE_LIB, &[])),
        ],
    );
    assert_eq!(step_by_id(&ir, "app/sign").identity_names(), ["sign"]);
    let push = step_by_id(&ir, "app/image/push");
    assert!(push.identities.is_empty(), "{:?}", push.identities);
    assert!(library_env(push).is_empty());
    let request = &push.library_requests[0];
    assert_eq!(
        (request.name.as_deref(), request.given),
        (Some("registry"), false)
    );

    // No list, no requests, and the version it had.
    let ir = compile_lib(
        "steps: [{ id: app, invoke: lib:plain }]",
        &[(
            "plain",
            library(
                "github.com/acme/p//p.yaml@1",
                "kind: library\nsteps: [{ id: a, image: busybox }]\n",
                &[("registry", "ecr-push")],
            ),
        )],
    );
    assert!(ir.steps[0].library_requests.is_empty());
    assert!(ir.ir_version < IR_VERSION_LIBRARY_PERMISSIONS);
}

/// ADR 0105: the invoke Step names the target of each entry, which each copy
/// of the library's Steps gets, one per matrix leg of the invoke Step. A
/// library that one invokes is given none by the Pipeline, and an entry with
/// no target keeps none.
/// Kills: one copy's target on every leg; an inner library's entry of the
/// same name that takes the outer one's target.
#[test]
fn an_invoke_step_names_the_target_of_a_librarys_identity() {
    let ir = compile_lib(
        r#"
environment: prod
steps:
  - id: app
    invoke: lib:image
    with: { push: true }
    targets: { registry: "${{ matrix.account }}" }
    matrix: { dimensions: { account: [data, web] } }
"#,
        &[(
            "image",
            library(SOURCE, IMAGE_LIB, &[("registry", "ecr-push")]),
        )],
    );
    assert_eq!(ir.ir_version, IR_VERSION_IDENTITY_TARGETS);
    for account in ["data", "web"] {
        let push = step_by_id(&ir, &format!("app[account={account}]/push"));
        assert_eq!(push.identity_names(), ["ecr-push"], "{account}");
        assert_eq!(push.identities[0].target.as_deref(), Some(account));
        let request = &push.library_requests[0];
        assert_eq!(request.name.as_deref(), Some("registry"), "{account}");
        assert_eq!(request.target.as_deref(), Some(account));
        let build = step_by_id(&ir, &format!("app[account={account}]/build"));
        assert!(build.identities.is_empty(), "{account}");
    }

    let outer = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: registry, reason: Signs the image }
    - { name: log, reason: Writes the log }
steps:
  - { id: image, invoke: lib:image, with: { push: true } }
  - { id: sign, image: cosign:1, identities: [registry, log] }
"#;
    let ir = compile_lib(
        "environment: prod\nsteps: [{ id: app, invoke: lib:outer, targets: { registry: data } }]",
        &[
            (
                "outer",
                library(
                    "github.com/acme/outer//outer.yaml@1",
                    outer,
                    &[("registry", "sign"), ("log", "log")],
                ),
            ),
            (
                "image",
                library(SOURCE, IMAGE_LIB, &[("registry", "ecr-push")]),
            ),
        ],
    );
    let targets = |id: &str| -> Vec<(String, Option<String>)> {
        step_by_id(&ir, id)
            .identities
            .iter()
            .map(|i| (i.name.clone(), i.target.clone()))
            .collect()
    };
    assert_eq!(
        targets("app/sign"),
        [
            ("sign".to_string(), Some("data".to_string())),
            ("log".to_string(), None),
        ]
    );
    assert_eq!(targets("app/image/push"), [("ecr-push".to_string(), None)]);
}

/// Where `targets` and a `target` are refused, each message naming what is
/// wrong: an entry the library does not list, a library that asks for no
/// identity, a file of the repository, and a library that names a target
/// itself.
/// Kills: a misspelt entry that is dropped, so that the Run is refused for a
/// missing target the author has written; the advice to write `targets` on an
/// invoke Step that would refuse them.
#[test]
fn targets_that_choose_nothing_are_refused() {
    let invoke = "environment: prod\nsteps: [{ id: app, invoke: lib:image, with: { push: true }, \
                  targets: { registri: data } }]";
    let refused = |content: &str| {
        library_errors(
            invoke,
            &Libraries {
                installed: [(
                    "image".to_string(),
                    library(SOURCE, content, &[("registry", "ecr-push")]),
                )]
                .into(),
                ..Default::default()
            },
        )
    };
    let named = with(
        IMAGE_LIB,
        "identities: [{ name: registry, if",
        "identities: [{ name: registry, target: data, if",
    );
    let nested = "kind: library\nsteps:\n  - { id: a, invoke: lib:image, targets: { registry: \
                  data } }\n";
    for (content, says) in [
        (
            IMAGE_LIB,
            &["`targets` names `registri`", "it lists `registry`"][..],
        ),
        (
            "kind: library\nsteps: [{ id: a, image: busybox }]\n",
            &["library `lib:image` asks for no cloud identity"][..],
        ),
        (
            named.as_str(),
            &[
                "step `push`: `identities` entry `registry` has a `target`",
                "with `targets: { registry: <target> }` on the invoke step",
            ][..],
        ),
        (
            nested,
            &["step `a`: `targets` can be written only in a Pipeline file"][..],
        ),
    ] {
        let e = refused(content);
        assert!(
            e.iter().any(|d| says.iter().all(|s| d.contains(s))),
            "{says:?}: {e:?}"
        );
    }

    let file = |content: &str, targets: &str| {
        let files = [(".scarab/lib/a.yaml".to_string(), content.to_string())].into();
        errors_with(
            &format!("steps: [{{ id: app, invoke: file:.scarab/lib/a.yaml{targets} }}]"),
            &files,
        )
    };
    let e = file(
        "kind: library\nsteps: [{ id: a, image: busybox }]\n",
        ", targets: { registry: data }",
    );
    assert!(
        e.iter().any(|d| d.contains("is a file of the repository")),
        "{e:?}"
    );
    let e = file(
        "kind: library\nsteps: [{ id: a, image: busybox, identities: [{ name: registry, target: \
         data }] }]\n",
        "",
    );
    let about: Vec<_> = e.iter().filter(|d| d.contains("has a `target`")).collect();
    assert_eq!(about.len(), 1, "{e:?}");
    assert!(!about[0].contains("on the invoke step"), "{e:?}");
}

/// A Pipeline with no Environment gets no secrets: it may invoke a library
/// whose secret is optional, and not one whose secret is required.
/// Kills: `optional` read off the Step's name alone, which lets a required
/// secret of the same Step through.
#[test]
fn a_pipeline_with_no_environment_may_leave_an_optional_secret_out() {
    let lib = |second: &str| {
        let content = format!(
            "kind: library\nrequires: {{ scarab: \">=0.27.0\" }}\npermissions:\n  secrets:\n    \
             - {{ name: sentry, reason: Uploads maps, optional: true }}\n    - {{ name: \
             npm_token, reason: Reads packages{second} }}\nsteps:\n  - {{ id: a, image: node, \
             secrets: [sentry, npm_token] }}\n"
        );
        let mut libraries = Libraries::default();
        libraries.installed.insert(
            "web".into(),
            library("github.com/acme/web//web.yaml@1", &content, &[]),
        );
        compile_with_libraries("steps: [{ id: app, invoke: lib:web }]", &libraries)
    };
    let ir = lib(", optional: true").expect("both are optional");
    assert_eq!(ir.steps[0].secrets.len(), 2, "Run creation takes them off");
    let refused = lib("").expect_err("`npm_token` is required").to_string();
    assert!(refused.contains("names no `environment:`"), "{refused}");
}

/// `if` is decided from the library's input when the Run is created: `false`
/// leaves no trace of the entry, and a value nobody knows yet asks.
#[test]
fn run_creation_decides_an_identitys_if() {
    for (push, params, asks) in [
        ("true", json!({}), true),
        ("false", json!({}), false),
        ("\"${{ inputs.go }}\"", json!({ "go": false }), false),
        ("\"${{ outputs.plan.go }}\"", json!({}), true),
    ] {
        let yaml = format!(
            "environment: prod\ninterface: {{ inputs: [{{ name: go, type: boolean, required: \
             false, default: true }}] }}\nsteps:\n  - {{ id: plan, image: busybox, results: [go] \
             }}\n  - {{ id: app, needs: [plan], invoke: lib:image, with: {{ push: {push} }} }}\n"
        );
        let mut ir = compile_lib(
            &yaml,
            &[(
                "image",
                library(SOURCE, IMAGE_LIB, &[("registry", "ecr-push")]),
            )],
        );
        let params: BTreeMap<String, serde_json::Value> = serde_json::from_value(params).unwrap();
        decide_library_identities(&mut ir, &params);
        let step = step_by_id(&ir, "app/push");
        assert_eq!(step.identities.len(), usize::from(asks), "{push}");
        assert_eq!(library_env(step).len(), usize::from(asks), "{push}");
        let requests: Vec<_> = step
            .library_requests
            .iter()
            .filter(|r| r.name.as_deref() == Some("registry"))
            .collect();
        assert_eq!(requests.len(), usize::from(asks), "{push}");
        assert!(requests.iter().all(|r| r.only_if.is_none()));
    }
}

/// What an upgrade shows. Kills: a renamed entry read as the old one, and a
/// change of the Step behind an entry whose own text is the same.
#[test]
fn an_upgrade_shows_what_is_new_and_what_changed() {
    let old = asked_permissions(IMAGE_LIB).unwrap();
    let upgrade = |new: &str| {
        let changes = permission_changes(&old, &asked_permissions(new).unwrap());
        let entries: Vec<(String, String)> = changes
            .entries
            .into_iter()
            .map(|(key, change)| {
                let why = match change {
                    PermissionChange::New => "new".to_string(),
                    PermissionChange::Changed(why) => why.join(" "),
                };
                (key.to_string(), why)
            })
            .collect();
        let gone: Vec<String> = changes.gone.iter().map(ToString::to_string).collect();
        (entries, gone)
    };
    let one = |key: &str, why: &str| vec![(key.to_string(), why.to_string())];

    assert_eq!(upgrade(IMAGE_LIB), (vec![], vec![]));
    assert_eq!(
        upgrade(&IMAGE_LIB.replace("name: registry", "name: ecr")),
        (
            one("cloud_identity:ecr", "new"),
            vec!["cloud_identity:registry".to_string()]
        )
    );
    assert_eq!(
        upgrade(&with(
            IMAGE_LIB,
            "{ name: registry, reason: Pushes the image, optional: true }",
            "{ name: registry, reason: Pushes the image }",
        ))
        .0,
        one("cloud_identity:registry", "It is required now.")
    );
    assert_eq!(
        upgrade(&with(IMAGE_LIB, "image: buildkit:1", "image: buildkit:2")).0,
        vec![
            (
                "secret:npm_token".to_string(),
                "The image of the step build is another one.".to_string()
            ),
            (
                "build_sandbox".to_string(),
                "The image of the step build is another one.".to_string()
            ),
        ]
    );
    // Asked for only with `push: true`, and then always.
    assert_eq!(
        upgrade(&with(
            IMAGE_LIB,
            r#"identities: [{ name: registry, if: "${{ inputs.push }}" }]"#,
            "identities: [registry]",
        ))
        .0,
        one(
            "cloud_identity:registry",
            "The step push always asks for it now."
        )
    );
    assert_eq!(
        upgrade(&with(
            IMAGE_LIB,
            "registry_auth: ${{ inputs.push }}",
            "registry_auth: true",
        ))
        .0,
        one(
            "registry_credential",
            "The step push always asks for it now."
        )
    );
    assert_eq!(
        upgrade(&with(
            IMAGE_LIB,
            "secrets: [npm_token]",
            "secrets: [{ name: npm_token, env: true }]",
        ))
        .0,
        one(
            "secret:npm_token",
            "The step build has it in an environment variable now."
        )
    );
    // The same variable, another input: for each credential the Step holds.
    let another = "The step push reads another value from outside in SCARAB_PUSH_TAG.";
    assert_eq!(
        upgrade(&with(
            IMAGE_LIB,
            r#"[[SCARAB_PUSH_TAG, "${{ inputs.tag }}"]]"#,
            r#"[[SCARAB_PUSH_TAG, "${{ inputs.push }}"]]"#,
        ))
        .0,
        [
            one("cloud_identity:registry", another),
            one("registry_credential", another),
        ]
        .concat()
    );
    let read_more = upgrade(&with(
        IMAGE_LIB,
        r#"env: [[SCARAB_PUSH_TAG, "${{ inputs.tag }}"]]"#,
        r#"env: [[SCARAB_PUSH_TAG, "${{ inputs.tag }}"], [SCARAB_HOST, "${{ inputs.tag }}"]]"#,
    ))
    .0;
    assert_eq!(read_more.len(), 2, "{read_more:?}");
    assert!(read_more[0].1.contains("in SCARAB_HOST"), "{read_more:?}");
    // The secret moves to the push Step, which now builds a Dockerfile too.
    let moved = upgrade(&with(
        &with(IMAGE_LIB, "    secrets: [npm_token]\n", ""),
        "    image: crane:1\n",
        "    image: crane:1\n    secrets: [npm_token]\n    security: { sandbox: \
             rootless-buildkit }\n",
    ))
    .0;
    let why: BTreeMap<String, String> = moved.into_iter().collect();
    assert_eq!(why["secret:npm_token"], "The step push uses it now.");
    assert_eq!(
        why["cloud_identity:registry"],
        "The step push builds a Dockerfile now."
    );
    // Dropping the list changes nothing by itself.
    let start = IMAGE_LIB.find("permissions:").unwrap();
    let end = IMAGE_LIB.find("interface:").unwrap();
    let unlisted = format!("{}{}", &IMAGE_LIB[..start], &IMAGE_LIB[end..]).replace(
        "    identities: [{ name: registry, if: \"${{ inputs.push }}\" }]\n",
        "",
    );
    let (entries, gone) = upgrade(&unlisted);
    // The built list names the forge credentials the registry can carry.
    assert_eq!(entries, one("forge_credentials", "new"));
    assert_eq!(gone, ["cloud_identity:registry"]);
}
