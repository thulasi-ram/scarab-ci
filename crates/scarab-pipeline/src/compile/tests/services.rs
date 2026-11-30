//! Sidecar and shared services.

use super::{compile, errors};
use crate::compile::compile_yaml;
use crate::diagnostic::PipelineError;
use crate::ir::PipelineIr;
use crate::step::{Retry, RetryOn};

#[test]
fn retry_survives_matrix_expansion() {
    let ir = compile(
        r#"
            steps:
              - id: test
                image: busybox
                retry: { max: 2 }
                matrix:
                  dimensions:
                    os: [linux, mac]
            "#,
    );
    assert_eq!(ir.steps.len(), 2);
    for step in &ir.steps {
        assert_eq!(
            step.retry,
            Some(Retry {
                on: RetryOn::Failure,
                max: 2
            })
        );
    }
}

// --- sidecar services (ADR-0058) ----------------------------------------

#[test]
fn sidecar_services_parse_with_a_ready_probe() {
    let ir = compile(
        r#"
            steps:
              - id: test
                image: rust:1
                command: [cargo, test]
                services:
                  - image: postgres:16
                    env: { POSTGRES_PASSWORD: test }
                    ports: [5432]
                    ready: { tcp: 5432 }
            "#,
    );
    let svcs = &ir.steps[0].services;
    assert_eq!(svcs.len(), 1);
    assert_eq!(svcs[0].image, "postgres:16");
    assert_eq!(svcs[0].ports, vec![5432]);
    assert_eq!(svcs[0].ready.as_ref().unwrap().tcp, Some(5432));
    assert_eq!(
        svcs[0].env.get("POSTGRES_PASSWORD").map(String::as_str),
        Some("test")
    );
}

#[test]
fn a_service_without_an_image_is_rejected() {
    match compile_yaml(
        r#"
            steps:
              - id: test
                image: rust:1
                services:
                  - env: { A: b }
            "#,
    ) {
        Err(PipelineError::Validation(errs)) => assert!(
            errs.iter().any(|e| e.contains("must name an `image`")),
            "{errs:?}"
        ),
        other => panic!("expected validation error, got {other:?}"),
    }
}

#[test]
fn services_on_a_gate_step_are_rejected() {
    match compile_yaml(
        r#"
            steps:
              - id: approve
                gate: manual
                services:
                  - image: postgres:16
            "#,
    ) {
        Err(PipelineError::Validation(errs)) => assert!(
            errs.iter()
                .any(|e| e.contains("`services` is only valid on an ordinary executed step")),
            "{errs:?}"
        ),
        other => panic!("expected validation error, got {other:?}"),
    }
}

/// git-bug d2a8efc: a sidecar service in a `registry_auth` Step's Pod
/// would run under the ServiceAccount a `registry_auth_only` profile
/// gives that Pod, so the two do not compile together.
#[test]
fn a_registry_auth_step_with_sidecar_services_does_not_compile() {
    let errs = errors(
        "steps: [{ id: push, image: x, command: [y], registry_auth: true, services: [{ image: postgres:16 }] }]",
    );
    assert!(
        errs.iter().any(|e| e.starts_with("step `push`: ")
            && e.contains("`registry_auth` must not set `services:`")),
        "{errs:?}"
    );
    // Without `registry_auth` the same services compile.
    compile("steps: [{ id: push, image: x, command: [y], services: [{ image: postgres:16 }] }]");
}

/// git-bug 1a20384: a service's `run_as_user: 0` is its `run_as_root`
/// request. `run_as_root: true` beside `run_as_user: 0` agree and compile
/// as root, as they did before (a sidecar or a shared service); beside a
/// non-zero uid they contradict and do not compile.
#[test]
fn a_service_uid_follows_the_run_as_root_rule() {
    let ir =
        compile("steps: [{ id: t, image: x, services: [{ image: postgres:16, run_as_user: 0 }] }]");
    assert!(ir.steps[0].services[0].runs_as_root());
    let ir = compile(
        "steps: [{ id: t, image: x, services: [{ image: postgres:16, run_as_user: 999 }] }]",
    );
    assert!(!ir.steps[0].services[0].runs_as_root());
    // The agreeing pair compiles and runs as root.
    let ir = compile(
        "steps: [{ id: t, image: x, services: [{ image: postgres:16, run_as_root: true, run_as_user: 0 }] }]",
    );
    assert!(ir.steps[0].services[0].runs_as_root());
    let ir = compile(
        "services: [{ name: db, image: postgres:16, run_as_root: true, run_as_user: 0 }]\nsteps: [{ id: t, image: x, uses: [db] }]",
    );
    assert!(ir.services[0].spec.runs_as_root());
    // The contradicting pair is a diagnostic.
    let errs = errors(
        "steps: [{ id: t, image: x, services: [{ image: postgres:16, run_as_root: true, run_as_user: 999 }] }]",
    );
    assert!(
        errs.iter()
            .any(|e| e.starts_with("step `t`: ")
                && e.contains("contradicts its `run_as_root: true`")),
        "{errs:?}"
    );
    let errs = errors(
        "services: [{ name: db, image: postgres:16, run_as_root: true, run_as_user: 999 }]\nsteps: [{ id: t, image: x, uses: [db] }]",
    );
    assert!(
        errs.iter().any(|e| e.starts_with("service `db`: ")
            && e.contains("contradicts its `run_as_root: true`")),
        "{errs:?}"
    );
}

#[test]
fn shared_services_parse_and_steps_opt_in_with_uses() {
    let ir = compile(
        r#"
            services:
              - name: db
                image: postgres:16
                env: { POSTGRES_PASSWORD: test }
                ready: { tcp: 5432 }
            steps:
              - id: migrate
                image: migrate:latest
                uses: [db]
                command: [migrate, up]
              - id: test
                image: rust:1
                uses: [db]
                needs: [migrate]
            "#,
    );
    assert_eq!(ir.services.len(), 1);
    assert_eq!(ir.services[0].name, "db");
    assert_eq!(ir.services[0].spec.image, "postgres:16");
    assert_eq!(ir.services[0].spec.ready.as_ref().unwrap().tcp, Some(5432));
    assert_eq!(ir.steps[0].uses, vec!["db".to_string()]);
    assert_eq!(ir.steps[1].uses, vec!["db".to_string()]);
    // Round-trips through serde_json unchanged (self-describing IR).
    let json = serde_json::to_string(&ir).unwrap();
    let back: PipelineIr = serde_json::from_str(&json).unwrap();
    assert_eq!(ir, back);
}

#[test]
fn uses_an_undeclared_service_is_rejected() {
    let errs = errors(
        r#"
            services:
              - name: db
                image: postgres:16
            steps:
              - id: test
                image: rust:1
                uses: [cache]
            "#,
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("unknown shared service `cache`")),
        "{errs:?}"
    );
}

#[test]
fn a_shared_service_without_name_or_image_is_rejected() {
    let errs = errors(
        r#"
            services:
              - image: postgres:16
              - name: cache
            steps:
              - { id: a, image: busybox }
            "#,
    );
    assert!(
        errs.iter().any(|e| e.contains("must set a `name`")),
        "{errs:?}"
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("service `cache`: a shared service must name an `image`")),
        "{errs:?}"
    );
}

#[test]
fn duplicate_shared_service_names_are_rejected() {
    let errs = errors(
        r#"
            services:
              - { name: db, image: postgres:16 }
              - { name: db, image: mysql:8 }
            steps:
              - { id: a, image: busybox }
            "#,
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("duplicate shared service name `db`")),
        "{errs:?}"
    );
}

#[test]
fn a_non_dns_label_service_name_is_rejected() {
    let errs = errors(
        r#"
            services:
              - { name: My_DB, image: postgres:16 }
            steps:
              - { id: a, image: busybox }
            "#,
    );
    assert!(
        errs.iter().any(|e| e.contains("must be a DNS label")),
        "{errs:?}"
    );
}

#[test]
fn uses_on_a_gate_step_is_rejected() {
    let errs = errors(
        r#"
            services:
              - { name: db, image: postgres:16 }
            steps:
              - { id: g, gate: manual, uses: [db] }
            "#,
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("`uses` is only valid on a step that runs a Pod")),
        "{errs:?}"
    );
}

#[test]
fn a_shared_service_bad_ready_probe_is_rejected() {
    let errs = errors(
        r#"
            services:
              - name: db
                image: postgres:16
                ready: { tcp: 5432, exec: [pg_isready] }
            steps:
              - { id: a, image: busybox }
            "#,
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("service `db`: a service `ready` probe must set exactly one")),
        "{errs:?}"
    );
}
