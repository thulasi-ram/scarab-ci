//! `allow_failure:` (ADR-0088): the exit codes with which a Step's failure
//! does not fail its Run, where it may be set, and how a matrix and a
//! library carry it.

use super::{compile, compile_with, errors, errors_with, library_errors, libs, parse_error};
use crate::compile::{compile_with_libraries, Libraries};
use crate::params::Interface;
use crate::step::{AllowFailure, ExitCodes, PluginGateDef, StepSpec};
use crate::validate::validate;
use serde_json::json;
use std::collections::BTreeMap;

fn step<'a>(ir: &'a crate::ir::PipelineIr, id: &str) -> &'a StepSpec {
    ir.steps
        .iter()
        .find(|s| s.id == id)
        .unwrap_or_else(|| panic!("no step `{id}`"))
}

fn codes(list: &[i32]) -> Option<AllowFailure> {
    Some(AllowFailure {
        exit_codes: ExitCodes::Codes(list.to_vec()),
        when: None,
    })
}

#[test]
fn exit_codes_are_any_or_a_list_and_round_trip() {
    let ir = compile(
        "steps:\n  - { id: lint, image: busybox, allow_failure: { exit_codes: [1, 2] } }\n  - { id: scan, image: busybox, allow_failure: { exit_codes: any } }\n",
    );
    assert_eq!(step(&ir, "lint").allow_failure, codes(&[1, 2]));
    assert_eq!(
        step(&ir, "scan").allow_failure,
        Some(AllowFailure {
            exit_codes: ExitCodes::Any,
            when: None
        })
    );
    // Stored IR: JSON, written back as it was read.
    let stored = serde_json::to_value(&ir.steps).unwrap();
    assert_eq!(stored[0]["allow_failure"], json!({ "exit_codes": [1, 2] }));
    assert_eq!(stored[1]["allow_failure"], json!({ "exit_codes": "any" }));
    let back: Vec<StepSpec> = serde_json::from_value(stored).unwrap();
    assert_eq!(back, ir.steps);
    // And YAML.
    let yaml = serde_yaml::to_string(&ir.steps[1].allow_failure).unwrap();
    let again: Option<AllowFailure> = serde_yaml::from_str(&yaml).unwrap();
    assert_eq!(again, ir.steps[1].allow_failure);
}

#[test]
fn a_step_without_allow_failure_is_stored_as_before() {
    let ir = compile("steps:\n  - { id: a, image: busybox }\n");
    let stored = serde_json::to_value(&ir.steps[0]).unwrap();
    assert!(stored.get("allow_failure").is_none(), "{stored}");
    // A Step stored before the field existed reads back.
    let old: StepSpec = serde_json::from_value(json!({ "id": "a", "image": "busybox" })).unwrap();
    assert_eq!(old.allow_failure, None);
}

#[test]
fn any_allows_1_to_127_and_a_list_only_its_codes() {
    let any = AllowFailure {
        exit_codes: ExitCodes::Any,
        when: None,
    };
    for code in [1, 2, 127] {
        assert!(any.allows(code), "{code}");
    }
    for code in [0, -1, 128, 137, 139, 255] {
        assert!(!any.allows(code), "{code}");
    }
    let list = codes(&[1, 3]).unwrap();
    assert!(list.allows(1) && list.allows(3));
    assert!(!list.allows(2) && !list.allows(0));
    // A stored list naming a signal death still does not allow it.
    assert!(!codes(&[137]).unwrap().allows(137));
}

#[test]
fn bad_exit_codes_are_refused() {
    for (list, expect) in [
        ("[]", "lists no code"),
        ("[0]", "exit code 0 cannot be listed"),
        ("[-1]", "exit code -1 cannot be listed"),
        ("[128]", "a signal killed the process"),
        ("[1, 137]", "exit code 137 cannot be listed"),
    ] {
        let e = errors(&format!(
            "steps:\n  - {{ id: lint, image: busybox, allow_failure: {{ exit_codes: {list} }} }}\n"
        ));
        assert!(e.iter().any(|d| d.contains(expect)), "{list}: {e:?}");
    }
    // `exit_codes` is required, `any` is the only word, and nothing else
    // may be set.
    for block in [
        "{}",
        "{ exit_codes: all }",
        "{ exit_codes: [1], timeout: true }",
    ] {
        parse_error(&format!(
            "steps:\n  - {{ id: lint, image: busybox, allow_failure: {block} }}\n"
        ));
    }
}

#[test]
fn a_gate_a_deploy_step_and_an_invoke_step_cannot_allow_failure() {
    let e = errors("steps:\n  - { id: hold, gate: manual, allow_failure: { exit_codes: any } }\n");
    assert!(
        e.iter()
            .any(|d| d.contains("a gate cannot allow its failure")),
        "{e:?}"
    );
    let e = errors(
        "steps:\n  - { id: ship, image: busybox, deploy: true, allow_failure: { exit_codes: [1] } }\n",
    );
    assert!(
        e.iter()
            .any(|d| d.contains("a `deploy: true` Step cannot allow its failure")),
        "{e:?}"
    );
    let l = libs(&[(".scarab/lib/a.yaml", "steps: [{ id: a, image: busybox }]")]);
    let e = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml, allow_failure: { exit_codes: [1] } }]",
        &l,
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `s`: an invoke step cannot set `allow_failure`")),
        "{e:?}"
    );
    // An invoke's `deploy: true` marks the Steps it inlines, which then
    // cannot allow their failure.
    let l = libs(&[(
        ".scarab/lib/a.yaml",
        "steps: [{ id: a, image: busybox, allow_failure: { exit_codes: [1] } }]",
    )]);
    let e = errors_with(
        "steps: [{ id: s, invoke: file:.scarab/lib/a.yaml, deploy: true }]",
        &l,
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `s/a`: `allow_failure`: a `deploy: true` Step")),
        "{e:?}"
    );
}

#[test]
fn a_plugin_gate_cannot_allow_failure() {
    let libraries = Libraries {
        plugin_gates: BTreeMap::from([(
            "argocd/wait".to_string(),
            PluginGateDef {
                interface: Interface::default(),
                manifest_sha256: "a".repeat(64),
            },
        )]),
        ..Default::default()
    };
    let yaml = "steps:\n  - { id: live, invoke: plugin:argocd/wait, gate_expires_after: 60, allow_failure: { exit_codes: any } }\n";
    let e = library_errors(yaml, &libraries);
    assert!(
        e.iter()
            .any(|d| d.contains("step `live`: a plugin gate cannot set `allow_failure`")),
        "{e:?}"
    );
    // A stored IR is checked too: a gate node holding one is refused.
    let mut ir = compile_with_libraries(
        "steps:\n  - { id: live, invoke: plugin:argocd/wait, gate_expires_after: 60 }\n",
        &libraries,
    )
    .unwrap();
    ir.steps[0].allow_failure = codes(&[1]);
    let e = validate(&ir).unwrap_err();
    assert!(
        e.iter()
            .any(|d| d.contains("a gate cannot allow its failure")),
        "{e:?}"
    );
}

#[test]
fn when_is_decided_per_matrix_instance() {
    let ir = compile(
        r#"
steps:
  - id: test
    image: busybox
    matrix: { dimensions: { os: [linux, windows], arch: [amd64, arm64] } }
    allow_failure: { exit_codes: [1], when: "os == 'windows' && arch != 'amd64'" }
  - id: all
    image: busybox
    matrix: { dimensions: { os: [linux, windows] } }
    allow_failure: { exit_codes: any }
"#,
    );
    assert_eq!(
        step(&ir, "test[arch=arm64,os=windows]").allow_failure,
        codes(&[1])
    );
    for id in [
        "test[arch=amd64,os=linux]",
        "test[arch=arm64,os=linux]",
        "test[arch=amd64,os=windows]",
    ] {
        assert_eq!(step(&ir, id).allow_failure, None, "{id}");
    }
    for id in ["all[os=linux]", "all[os=windows]"] {
        assert_eq!(
            step(&ir, id).allow_failure,
            Some(AllowFailure {
                exit_codes: ExitCodes::Any,
                when: None
            }),
            "{id}"
        );
    }
    // No compiled Step keeps a `when`.
    assert!(ir
        .steps
        .iter()
        .all(|s| s.allow_failure.as_ref().is_none_or(|a| a.when.is_none())));
}

#[test]
fn when_runs_after_exclude_and_must_be_a_valid_predicate() {
    let ir = compile(
        r#"
steps:
  - id: test
    image: busybox
    matrix: { dimensions: { os: [linux, windows, mac] }, exclude: ["os == 'mac'"] }
    allow_failure: { exit_codes: [1], when: "os != 'linux'" }
"#,
    );
    let ids: Vec<&str> = ir.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ["test[os=linux]", "test[os=windows]"]);
    assert_eq!(step(&ir, "test[os=windows]").allow_failure, codes(&[1]));
    for (when, expect) in [
        ("os ==", "`allow_failure.when`"),
        ("matrix.os == 'linux'", "`allow_failure.when`"),
        ("'linux'", "`allow_failure.when`"),
    ] {
        let e = errors(&format!(
            "steps:\n  - id: t\n    image: busybox\n    matrix: {{ dimensions: {{ os: [linux] }} }}\n    allow_failure: {{ exit_codes: [1], when: \"{when}\" }}\n"
        ));
        assert!(e.iter().any(|d| d.contains(expect)), "{when}: {e:?}");
    }
}

#[test]
fn when_without_a_matrix_is_refused() {
    let e = errors(
        "steps:\n  - { id: t, image: busybox, allow_failure: { exit_codes: [1], when: \"true\" } }\n",
    );
    assert!(
        e.iter()
            .any(|d| d.contains("step `t`: `allow_failure`: `when` chooses which instances")),
        "{e:?}"
    );
}

#[test]
fn a_library_steps_allow_failure_is_kept_through_nested_invokes() {
    let l = libs(&[
        (
            ".scarab/lib/outer.yaml",
            "steps:\n  - { id: lint, image: busybox, allow_failure: { exit_codes: [1] } }\n  - { id: inner, invoke: file:.scarab/lib/inner.yaml, needs: [lint] }\n",
        ),
        (
            ".scarab/lib/inner.yaml",
            "steps:\n  - id: test\n    image: busybox\n    matrix: { dimensions: { os: [linux, windows] } }\n    allow_failure: { exit_codes: any, when: \"os == 'windows'\" }\n",
        ),
    ]);
    let ir = compile_with(
        "steps:\n  - { id: app, invoke: file:.scarab/lib/outer.yaml }\n",
        &l,
    );
    assert_eq!(step(&ir, "app/lint").allow_failure, codes(&[1]));
    assert_eq!(
        step(&ir, "app/inner/test[os=windows]").allow_failure,
        Some(AllowFailure {
            exit_codes: ExitCodes::Any,
            when: None
        })
    );
    assert_eq!(step(&ir, "app/inner/test[os=linux]").allow_failure, None);
}
