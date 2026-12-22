//! The repository's own Pipelines (`.scarab/`) compile with the clone and
//! build libraries installed, as Run creation reads them. The libraries are
//! the pinned copies in `scarab-testkit` (scripts/pin_libraries.sh); their
//! own tests live in github.com/scarab-ci/source and github.com/scarab-ci/image.

use std::collections::BTreeMap;

use scarab_pipeline::{
    compile_with_libraries, render, Facts, InstalledLibrary, Libraries, Results, StepSpec,
    Templates,
};

const BUILD: &str = include_str!("../../scarab-testkit/fixtures/libraries/build.yaml");

fn libraries() -> Libraries {
    Libraries {
        installed: BTreeMap::from([(
            "scarab-ci::image::build".to_string(),
            InstalledLibrary {
                content: BUILD.to_string(),
                source: "github.com/scarab-ci/image//build.yaml@1111111111111111111111111111111111111111".to_string(),
                cloud_identities: Default::default(),
            },
        )]),
        ..Default::default()
    }
}

fn step<'a>(ir: &'a scarab_pipeline::PipelineIr, id: &str) -> &'a StepSpec {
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
            statuses: &Default::default(),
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

/// The repository's own Pipelines compile. ci.yaml stays at the IR version
/// it had before instance lists and `join`; dogfood.yaml invokes the build
/// library, which lists its permissions, so it compiles at that version,
/// and its build is one `native` instance that is not pushed.
#[test]
fn the_repository_pipelines_compile() {
    let mut libraries = libraries();
    libraries.installed.insert(
        "scarab-ci::source::clone".to_string(),
        InstalledLibrary {
            content: include_str!("../../scarab-testkit/fixtures/libraries/clone.yaml").to_string(),
            source:
                "github.com/scarab-ci/source//clone.yaml@1111111111111111111111111111111111111111"
                    .to_string(),
            cloud_identities: Default::default(),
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
    assert_eq!(
        dogfood.ir_version,
        scarab_pipeline::IR_VERSION_LIBRARY_PERMISSIONS
    );
    let build = step(&dogfood, "build/build[arch=native]");
    let env = launch(build, serde_json::json!({})).unwrap();
    assert_eq!(get(&env, "SCARAB_BUILD_PUSH"), "false");
    assert_eq!(get(&env, "SCARAB_BUILD_PLATFORM"), "native");
    assert!(step(&dogfood, "build/push").registry_auth.asks());
}
