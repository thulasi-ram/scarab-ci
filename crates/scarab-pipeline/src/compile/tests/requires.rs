//! A library's `requires:`: the Scarab versions it works with, checked
//! before the rest of the file is parsed.

use super::{compile, compile_with, errors_with, installed, library_errors, libs, parse_error};
use crate::compile::{check_installed_library, compile_with_libraries, Libraries};
use std::collections::BTreeMap;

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
            "step `b`: library `.scarab/lib/new.yaml` needs Scarab >=999.0.0; this server is \
             {THIS}"
        )]
    );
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
    };
    let errs = library_errors(&caller("lib:acme::libs::new"), &libraries);
    assert_eq!(
        errs,
        vec![format!(
            "step `b`: library `lib:acme::libs::new` needs Scarab >=0.0.1, <0.0.2; this server \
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
            "library `acme::libs::new` needs Scarab >=999.0.0; this server is {THIS}"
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
            "step `b`: library `.scarab/lib/l.yaml` needs Scarab >=999; this server is {THIS}"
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
