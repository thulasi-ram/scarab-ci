//! The repository's own pipelines and unknown keys.

use super::{compile, errors, launch, libs, parse_error, with_clone, with_clone_and_build};
use crate::compile::{compile_with_libraries, Libraries};
use crate::ir::is_clone_library;
use crate::step::{ReadyProbe, ServiceSpec, SharedServiceSpec};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

// --- kitchen-sink sample guard --------------------------------------------

/// The repo's OWN CI pipeline must compile, and its trigger must stay
/// exactly `push:` with NO filter. `dogfood.yaml` was guarded here and
/// `ci.yaml` was not — yet this is the one that runs on every push.
///
/// THE UNFILTERED `push:` IS LOAD-BEARING, and this test exists because it
/// was broken once. `.github/workflows/demo-keepalive.yml` force-pushes an
/// empty commit to the `demo-keepalive` branch every four hours, and this
/// pipeline compiling at that commit is what keeps the public demo's Oracle
/// Always Free box from being reclaimed for idleness — nothing schedules
/// `on: cron:` yet, so that push is its only recurring run. Narrowing this
/// to `event.branch == 'main'` makes those pushes produce NO run, silently,
/// and the box disappears about a week later. There is no failing build in
/// that story, which is why it needs an assertion rather than a comment.
///
/// `pull_request:` must stay ABSENT: GitHub delivers both a `push` and a
/// `pull_request` for one push to a branch with an open PR, so having both
/// ran this pipeline twice per PR push.
#[test]
fn the_repos_own_ci_pipeline_compiles_and_keeps_an_unfiltered_push_trigger() {
    let ci = include_str!("../../../../../.scarab/ci.yaml");
    let ir = compile_with_libraries(ci, &with_clone())
        .expect("the repo's own .scarab/ci.yaml must compile to IR");

    assert!(
        ir.steps
            .iter()
            .any(|s| s.origin.iter().any(is_clone_library)),
        "checks out the repository"
    );

    assert_eq!(
        ir.triggers.0.keys().collect::<Vec<_>>(),
        vec!["push"],
        "`push` ONLY — adding `pull_request` back runs this twice per PR push"
    );
    let push = ir.triggers.0.get("push").expect("runs on push");
    assert!(
        push.when.is_none(),
        "the push trigger must stay UNFILTERED: a branch predicate here kills \
         the demo-keepalive run (see this test's doc comment) with no failing \
         build to notice, got {:?}",
        push.when
    );
}

/// `.scarab/dogfood.yaml` is DISPATCH-ONLY on purpose. It is sized for a build
/// farm, not for the demo box that also runs the control plane, and it shares
/// the `scarab` commit-status context with `ci.yaml` — so when it ran on every
/// PR push its contention failures overwrote ci.yaml's green.
#[test]
fn the_dogfood_pipeline_is_dispatch_only() {
    let dogfood = include_str!("../../../../../.scarab/dogfood.yaml");
    let notify = include_str!("../../../../../.scarab/lib/notify.yaml");
    let ir = compile_with_libraries(
        dogfood,
        &Libraries {
            files: libs(&[(".scarab/lib/notify.yaml", notify)]),
            ..with_clone_and_build()
        },
    )
    .expect("the dogfood sample must compile");
    assert_eq!(
        ir.triggers.0.keys().collect::<Vec<_>>(),
        vec!["manual"],
        "manual dispatch ONLY — adding `pull_request` back re-creates the \
         status-overwrite race on the demo box"
    );
}

/// The repo's `.scarab/dogfood.yaml` kitchen-sink sample (and the library it
/// invokes) must always compile to IR — this guards the teaching sample in CI
/// so a schema change can never leave it stale/broken. The invoke is resolved
/// against the inlined library source, mirroring the server trigger path.
#[test]
fn dogfood_sample_compiles() {
    let dogfood = include_str!("../../../../../.scarab/dogfood.yaml");
    let notify = include_str!("../../../../../.scarab/lib/notify.yaml");
    let libraries = Libraries {
        files: libs(&[(".scarab/lib/notify.yaml", notify)]),
        ..with_clone_and_build()
    };
    let ir = compile_with_libraries(dogfood, &libraries)
        .expect("the dogfood kitchen-sink sample must compile to IR");

    // A few features must have survived compilation.
    assert!(
        ir.steps
            .iter()
            .any(|s| s.origin.iter().any(is_clone_library)),
        "checks out the repository"
    );
    assert!(
        !ir.services.is_empty(),
        "has pipeline-level shared services"
    );
    assert_eq!(ir.environment.as_deref(), Some("production"));
    assert!(ir.interface.inputs.iter().any(|p| p.name == "deploy_env"));
    // Matrix expanded (2 x 2 minus one exclude = 3 instances), invokes inlined.
    assert_eq!(
        ir.steps
            .iter()
            .filter(|s| s.id.starts_with("test["))
            .count(),
        3,
        "matrix expanded with the excluded combo dropped"
    );
    assert!(ir.steps.iter().all(|s| !s.is_invoke()), "invokes inlined");
    let post = ir.steps.iter().find(|s| s.id == "notify/post");
    let post = post.expect("library step inlined");
    // The library's `${{ inputs.channel }}` is the caller's `with:` value.
    let launched = launch(post, json!({}), json!({})).unwrap();
    assert!(
        launched
            .env
            .contains(&("CHANNEL".to_string(), "deploys".to_string())),
        "{:?}",
        launched.env
    );

    // The sample is not just a compile fixture — it is the LOCAL DOGFOOD
    // TARGET, dispatched against this repo, so the paths it names must
    // actually exist here. Compilation cannot catch that: a build naming
    // an absent Dockerfile only fails in-cluster, after the expensive
    // lint/test legs it depends on have already run.
    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut builds = 0;
    for step in ir
        .steps
        .iter()
        // The library's build Steps (one per platform, `<invoke>/build[arch=…]`);
        // its push Step names no context.
        .filter(|s| {
            s.origin.iter().any(|l| l.name == "scarab-ci::image::build")
                && s.id.contains("/build[arch=")
        })
    {
        builds += 1;
        let launched = launch(step, json!({}), json!({})).unwrap();
        let env = |name: &str| {
            launched
                .env
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("step `{}` sets no {name}", step.id))
        };
        let (context_path, dockerfile) =
            (env("SCARAB_BUILD_CONTEXT"), env("SCARAB_BUILD_DOCKERFILE"));
        let context = repo.join(&context_path);
        assert!(
            context.is_dir(),
            "step `{}` builds context `{context_path}`, which is not a directory in this repo",
            step.id,
        );
        // BuildKit resolves `filename` INSIDE the context dir.
        assert!(
            context.join(&dockerfile).is_file(),
            "step `{}` names dockerfile `{dockerfile}`, absent from context `{context_path}`",
            step.id,
        );
    }
    assert_eq!(builds, 1, "the sample builds one image");

    // The results channel (ADR-0042) drains `/scarab/results/<name>.json`
    // and NOTHING else. A step that redirects into a bare
    // `/scarab/results/tag` publishes nothing, logs only "no results to
    // drain", and STILL EXITS 0 — so the pipeline goes green while
    // `${{ outputs.<step>.<name> }}` silently resolves empty downstream.
    // This sample shipped that exact bug. Only a check like this catches it.
    for step in ir.steps.iter() {
        for arg in step.command.iter() {
            // Redirect targets only: the surrounding prose mentions the
            // wrong form on purpose, to document it.
            for (i, _) in arg.match_indices('>') {
                let target: String = arg[i + 1..]
                    .trim_start()
                    .chars()
                    .take_while(|c| !c.is_whitespace() && *c != ';' && *c != '|')
                    .collect();
                if let Some(name) = target.strip_prefix("/scarab/results/") {
                    assert!(
                        name.ends_with(".json"),
                        "step `{}` writes result `{}` — the sidecar drains \
                         `<name>.json` only, so this publishes nothing while \
                         the step still passes",
                        step.id,
                        target
                    );
                }
            }
        }
    }
}

/// The `steps[i].resources` typo that started this: `cpu_milis` for
/// `cpu_millis`. Before `deny_unknown_fields` this compiled clean and
/// `validate` reported "ok: 2 step(s)" — while the step silently requested
/// no CPU at all. A resource request dropped on the floor is worse than a
/// rejected one, because nothing ever says so.
#[test]
fn a_misspelled_key_is_a_parse_error_not_a_silent_no_op() {
    let yaml = r#"
            steps:
              - id: build
                image: rust:1
                resources:
                  cpu_milis: 500
            "#;
    let err = parse_error(yaml);
    assert!(err.contains("cpu_milis"), "{err}");
    assert!(err.contains("cpu_millis"), "names the key it meant: {err}");
    // And the correct spelling still lands.
    let ir = compile(&yaml.replace("cpu_milis", "cpu_millis"));
    assert_eq!(ir.steps[0].resources.cpu_millis, Some(500));
}

/// One case per nesting level of the authored schema, because the attribute
/// is PER-STRUCT: a level that is missed fails open and silently, so the
/// coverage has to be enumerated rather than assumed.
#[test]
fn an_unknown_key_is_rejected_at_every_level_of_the_schema() {
    let cases: &[(&str, &str)] = &[
        ("top level", "stepz: []\nsteps: [{id: a, image: alpine}]\n"),
        ("step", "steps: [{id: a, image: alpine, dependsOn: [b]}]\n"),
        (
            "interface input",
            "interface: {inputs: [{name: v, requried: false}]}\nsteps: [{id: a, image: alpine}]\n",
        ),
        (
            "concurrency",
            "concurrency: {group: g, polciy: queue}\nsteps: [{id: a, image: alpine}]\n",
        ),
        (
            "trigger filter",
            "on: {push: {whn: \"true\"}}\nsteps: [{id: a, image: alpine}]\n",
        ),
        (
            "retry",
            "steps: [{id: a, image: alpine, retry: {max: 2, onn: failure}}]\n",
        ),
        (
            "cache",
            "steps: [{id: a, image: alpine, cache: {dirs: [t], keys: [f]}}]\n",
        ),
        (
            "security",
            "steps: [{id: a, image: alpine, security: {run_as_rot: true}}]\n",
        ),
        (
            "matrix",
            "steps: [{id: a, image: alpine, matrix: {dimensions: {os: [l]}, excludes: []}}]\n",
        ),
        (
            "sidecar service",
            "steps: [{id: a, image: alpine, services: [{image: postgres:16, portz: [5432]}]}]\n",
        ),
        (
            "sidecar ready probe",
            "steps: [{id: a, image: alpine, services: [{image: postgres:16, ready: {tcpp: 5432}}]}]\n",
        ),
        (
            "http ready probe",
            "steps: [{id: a, image: alpine, services: [{image: n, ready: {http: {port: 80, pth: /}}}]}]\n",
        ),
        // The shared service is the one level the derive could NOT cover:
        // it flattens `ServiceSpec`, and serde's flatten forwards only the
        // keys the flattened struct declares, so `deny_unknown_fields`
        // never sees the stray one. Hence the hand-written `Deserialize`.
        (
            "shared service",
            "services: [{name: db, image: postgres:16, portz: [5432]}]\nsteps: [{id: a, image: alpine}]\n",
        ),
    ];
    for (level, yaml) in cases {
        let err = parse_error(yaml);
        assert!(
            err.contains("unknown field"),
            "{level}: expected an unknown-field parse error, got: {err}"
        );
    }
}

/// A shared service must accept exactly what a sidecar service accepts,
/// plus `name`. The hand-written `Deserialize` delegates to [`ServiceSpec`]
/// precisely so there is no second field list to drift, and this holds it:
/// every field a fully-populated `ServiceSpec` serializes must survive the
/// round-trip through the shared-service form.
#[test]
fn a_shared_service_accepts_every_field_a_sidecar_service_declares() {
    // An exhaustive literal on purpose: adding a field to `ServiceSpec`
    // breaks THIS line, which is the reminder to re-check the delegation.
    let spec = ServiceSpec {
        image: "postgres:16".to_string(),
        command: vec!["docker-entrypoint.sh".to_string()],
        args: vec!["postgres".to_string()],
        env: BTreeMap::from([("POSTGRES_PASSWORD".to_string(), "test".to_string())]),
        ports: vec![5432],
        ready: Some(ReadyProbe {
            tcp: Some(5432),
            exec: Vec::new(),
            http: None,
        }),
        run_as_user: Some(999),
        run_as_root: false,
    };
    let shared = SharedServiceSpec {
        name: "db".to_string(),
        spec: spec.clone(),
    };

    let shared_keys: BTreeSet<String> = serde_json::to_value(&shared)
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    let mut expected: BTreeSet<String> = serde_json::to_value(&spec)
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    expected.insert("name".to_string());
    assert_eq!(shared_keys, expected);

    let back: SharedServiceSpec =
        serde_json::from_value(serde_json::to_value(&shared).unwrap()).unwrap();
    assert_eq!(back, shared);
}

/// `name` is absent-tolerant (that becomes a `validate` diagnostic, matching
/// what `ServiceSpec` does with a missing `image`) but not type-tolerant.
#[test]
fn a_shared_service_name_must_be_a_string_when_present() {
    let err = parse_error("services: [{name: 7, image: n}]\nsteps: [{id: a, image: alpine}]\n");
    assert!(err.contains("`name` must be a string"), "{err}");
    let errs = errors("services: [{image: n}]\nsteps: [{id: a, image: alpine}]\n");
    assert!(
        errs.iter().any(|e| e.contains("name")),
        "expected a name diagnostic, got {errs:?}"
    );
}
