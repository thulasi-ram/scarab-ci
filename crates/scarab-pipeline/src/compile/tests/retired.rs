//! Retired step kinds: `build:`, `clone:` and deployments.

use super::{compile, errors, errors_with, library_errors, libs, with_clone, with_clone_and_build};
use crate::compile::compile_with_libraries;
use crate::diagnostic;
use crate::diagnostic::PipelineError;
use crate::ir::PipelineIr;
use crate::validate::lint::lint;

/// A Pipeline as 0.3.2 accepted it, with every field a `build:` Step
/// could set there, written beside the clone library.
const PIPELINE_0_3_2: &str = r#"
on: { push: {} }
steps:
  - id: checkout
    invoke: lib:scarab-ci::source::clone
  - id: img
    needs: [checkout]
    when: "event.branch == 'main'"
    timeout: 1800
    retry: { on: failure, max: 2 }
    placement_profiles: [arm64, big]
    resources: { cpu_millis: 2000, memory_mib: 4096 }
    env: [[FOO, bar]]
    artifacts: ["*.txt"]
    build:
      image: "ghcr.io/acme/app:${{ event.sha }}"
      context: services/api
      dockerfile: Dockerfile.prod
      push: true
  - id: deploy
    image: alpine:3.20
    needs: [img]
    env: [[BUILT, "${{ outputs.img.image }}"]]
    command: [sh, -c, 'echo "$BUILT"']
"#;

/// A 0.3.2 `build:` Step gets one diagnostic, and nothing else in the
/// Pipeline is reported: no unknown field, no missing image, no other
/// kind rule. It suggests the replacement from the Step's own fields
/// (the `needs` as written, the `${{ … }}` as written) and says what an
/// org admin does first.
#[test]
fn a_0_3_2_build_step_gets_only_its_replacement() {
    let errs = library_errors(PIPELINE_0_3_2, &with_clone());
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert_eq!(
        errs[0],
        "step `img`: the `build` step kind was removed; replace the step with:\n    \
         - id: img\n      needs: [checkout]\n      when: \"event.branch == 'main'\"\n      \
         timeout: 1800\n      resources: { cpu_millis: 2000, memory_mib: 4096 }\n      \
         placement_profiles: [arm64, big]\n      \
         invoke: lib:scarab-ci::image::build\n      with: { image: \"ghcr.io/acme/app:${{ event.sha }}\", \
         context: services/api, dockerfile: Dockerfile.prod, push: true }\n\
         The old step's `env`, `retry` and `artifacts` are not carried over: an invoke \
         step does not take them. The library cannot pull a private base image yet.\n\
         An org admin must first install lib:scarab-ci::image::build and trust it for the build \
         sandbox, and with the registry credential to push: see \
         https://thulasi-ram.github.io/scarab-ci/usage/libraries/#install-scarabs-build-library"
    );
    assert!(!errs[0].contains("ADR"), "{}", errs[0]);

    // The suggestion pastes in: with it in place of the old Step, the
    // Pipeline compiles against the build library once the downstream
    // read of `outputs.img.image` (BuildKit's metadata, which the
    // library no longer exports) reads `outputs.img.push` instead.
    // Indented four spaces in the message; two under `steps:` here.
    let replacement: String = errs[0]
        .lines()
        .skip(1)
        .take_while(|l| l.starts_with("    "))
        .map(|l| format!("{}\n", &l[2..]))
        .collect();
    // The compile error's list keeps it as one diagnostic.
    let listed = diagnostic::diagnostics(&PipelineError::Validation(errs.clone()).to_string());
    assert_eq!(listed.len(), 1, "{listed:#?}");
    assert_eq!(listed[0].step.as_deref(), Some("img"));
    let start = PIPELINE_0_3_2.find("  - id: img").unwrap();
    let end = PIPELINE_0_3_2.find("  - id: deploy").unwrap();
    let pasted = format!(
        "{}{replacement}{}",
        &PIPELINE_0_3_2[..start],
        &PIPELINE_0_3_2[end..]
    );
    match compile_with_libraries(&pasted, &with_clone_and_build()) {
        Err(PipelineError::Validation(errs)) => assert_eq!(
            errs,
            [
                "step `deploy`: references undeclared output `outputs.img.image` (library \
              `lib:scarab-ci::image::build` exposes: [push])"
            ]
        ),
        other => panic!("the read of the dropped `image` output compiled: {other:?}"),
    }
    let pasted = pasted.replace("outputs.img.image", "outputs.img.push");
    let ir = compile_with_libraries(&pasted, &with_clone_and_build())
        .unwrap_or_else(|e| panic!("{e:?}\n{pasted}"));
    let build = ir
        .steps
        .iter()
        .find(|s| s.id == "img/build[arch=native]")
        .unwrap();
    assert_eq!(build.needs.0, vec!["checkout/git".to_string()]);
    assert_eq!(build.placement_profiles, vec!["arm64", "big"]);
    assert_eq!(build.timeout, Some(1800));
    assert_eq!(build.resources.cpu_millis, Some(2000));
    let deploy = ir.steps.iter().find(|s| s.id == "deploy").unwrap();
    assert_eq!(deploy.needs.0, ["img/push"]);
}

/// The smallest `build:` Steps get one diagnostic each too: one with no
/// image says where to write it, and a matrix's copies share one, under
/// the id written.
#[test]
fn every_build_step_gets_one_diagnostic() {
    let errs = errors("steps: [{ id: image, build: {} }]");
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert!(
        errs[0].contains("with: { image: <the image to build> }"),
        "{}",
        errs[0]
    );
    let errs = errors(
        "steps: [{ id: img, matrix: { dimensions: { arch: [amd64, arm64] } }, build: { image: \"a/b:1\", push: false } }]",
    );
    assert_eq!(errs.len(), 1, "{errs:#?}");
    assert!(errs[0].starts_with("step `img`: "), "{}", errs[0]);
    assert!(
        errs[0].contains("with: { image: \"a/b:1\" }"),
        "{}",
        errs[0]
    );
}

#[test]
fn missing_clone_on_push_pipeline_lints_but_compiles() {
    // The lint fires — and compilation still SUCCEEDS (non-fatal).
    let ir = compile(
        r#"
            on: { push: {} }
            steps: [{ id: build, image: busybox }]
            "#,
    );
    let warnings = lint(&ir);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("without source"), "{warnings:?}");

    // pull_request triggers warn too.
    let ir = compile(
        r#"
            on: { pull_request: {} }
            steps: [{ id: test, image: busybox }]
            "#,
    );
    assert_eq!(lint(&ir).len(), 1);
}

#[test]
fn lint_is_quiet_with_a_clone_or_on_repo_less_triggers() {
    // A push pipeline WITH a checkout: quiet.
    let ir = compile_with_libraries(
        r#"
            on: { push: {} }
            steps:
              - { id: checkout, invoke: lib:scarab-ci::source::clone }
              - { id: build, image: busybox, needs: [checkout] }
            "#,
        &with_clone(),
    )
    .unwrap();
    assert!(lint(&ir).is_empty());

    // Repo-less triggers (cron/upstream) never warn — they legitimately
    // may have no source.
    let ir = compile(
        r#"
            on: { cron: { schedule: "@daily" } }
            steps: [{ id: sweep, image: busybox }]
            "#,
    );
    assert!(lint(&ir).is_empty());

    // No triggers at all (API/manual-only): quiet.
    let ir = compile("steps: [{ id: a, image: busybox }]");
    assert!(lint(&ir).is_empty());
}

// --- ADR-0074: the Deployment record's pipeline fields are refused -------

const REPLACEMENT: &str = "mark the step `deploy: true` and wait for your CD tool";

#[test]
fn deployment_requests_are_refused_naming_the_replacement() {
    let ds = errors(
        r#"
            environment: prod
            steps:
              - id: bump
                image: busybox
                results: [version]
                deployment_requests:
                  - { target: { source: argocd, id: web }, version: version }
            "#,
    );
    assert!(
        ds.iter().any(|d| d.contains("`bump`")
            && d.contains("deployment_requests")
            && d.contains("no longer recorded by Scarab (ADR-0074)")
            && d.contains(REPLACEMENT)),
        "got: {ds:?}"
    );
}

#[test]
fn a_deployment_gate_is_refused_once_naming_the_replacement() {
    let ds = errors(
        r#"
            environment: prod
            steps:
              - { id: bump, image: busybox }
              - id: live
                gate: deployment
                needs: [bump]
                deployment: { step: bump }
            "#,
    );
    let hits: Vec<_> = ds.iter().filter(|d| d.contains("`live`")).collect();
    assert_eq!(hits.len(), 1, "one diagnostic for the gate, got: {ds:?}");
    assert!(
        hits[0].contains("gate: deployment")
            && hits[0].contains("ADR-0074")
            && hits[0].contains(REPLACEMENT),
        "got: {ds:?}"
    );
}

#[test]
fn deployment_fields_on_an_invoke_step_are_refused() {
    let lib = "steps: [{ id: bump, image: busybox }]";
    let ds = errors_with(
        r#"
            steps:
              - id: deploy
                invoke: file:.scarab/lib/deploy.yaml
                deployment_requests: []
            "#,
        &libs(&[(".scarab/lib/deploy.yaml", lib)]),
    );
    assert!(
        ds.iter()
            .any(|d| d.contains("`deploy`") && d.contains(REPLACEMENT)),
        "got: {ds:?}"
    );
}

/// An IR stored before ADR-0074 still decodes, so an old Run's pipeline
/// can be read back; only the Pipeline check refuses the fields.
#[test]
fn a_stored_ir_with_the_removed_fields_still_decodes() {
    let stored = serde_json::json!({
        "steps": [
            { "id": "bump", "image": "busybox", "results": ["v"],
              "deployment_requests": [{ "target": { "source": "s", "id": "t" }, "version": "v" }] },
            { "id": "live", "gate": "deployment", "needs": ["bump"],
              "deployment": { "step": "bump" } }
        ]
    });
    let ir: PipelineIr = serde_json::from_value(stored).expect("old IR decodes");
    assert!(ir.steps[0].deployment_requests.is_some());
    assert!(ir.steps[1].deployment.is_some());
}
