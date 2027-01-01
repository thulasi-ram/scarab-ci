//! Triggers: event kinds, predicates, cron schedules and upstream pipelines.

use super::{compile, errors, guarded_off};
use crate::compile::{catalog_of, cron_schedules_of, triggers_of, upstream_pipeline_of};
use crate::ir::{cron_schedules, PipelineIr};
use crate::when::{changed_paths_unapplied, matches_trigger, reads_changed_paths};
use serde_json::json;

#[test]
fn on_triggers_compile_and_match_by_kind_and_predicate() {
    let ir = compile(
        r#"
            on:
              push:
                when: "event.branch == 'main'"
              pull_request: {}
            steps:
              - { id: a, image: busybox }
            "#,
    );

    let on_main = json!({ "event": { "branch": "main" } });
    let on_dev = json!({ "event": { "branch": "dev" } });

    // push fires only when the predicate holds.
    assert!(matches_trigger(&ir, "push", &on_main).unwrap());
    assert!(
        !matches_trigger(&ir, "push", &on_dev).unwrap(),
        "ref filtered out"
    );
    // pull_request has no predicate → always fires when declared.
    assert!(matches_trigger(&ir, "pull_request", &on_main).unwrap());
    // a kind not in `on:` never fires.
    assert!(!matches_trigger(&ir, "tag", &on_main).unwrap());
}

#[test]
fn bad_trigger_predicate_fails_at_submit() {
    let diags = errors(
        r#"
            on:
              push:
                when: "1 +"
            steps:
              - { id: a, image: busybox }
            "#,
    );
    assert!(
        diags.iter().any(|d| d.contains("trigger `push`")),
        "got {diags:?}"
    );
}

#[test]
fn a_cron_trigger_takes_one_schedule_or_a_list() {
    let one = compile(
        r#"
            on: { cron: { schedule: "0 2 * * *" } }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert_eq!(cron_schedules(&one), ["0 2 * * *"]);
    let many = compile(
        r#"
            on: { cron: { schedule: ["@hourly", "30 6 * * mon"] } }
            steps: [{ id: a, image: busybox }]
            "#,
    );
    assert_eq!(cron_schedules(&many), ["@hourly", "30 6 * * mon"]);
    // The schedule survives the IR's own round trip (a Run stores it).
    let back: PipelineIr = serde_json::from_value(serde_json::to_value(&many).unwrap()).unwrap();
    assert_eq!(cron_schedules(&back), cron_schedules(&many));
    assert!(cron_schedules(&compile("steps: [{ id: a, image: busybox }]")).is_empty());
}

#[test]
fn schedules_are_read_from_a_file_that_does_not_compile() {
    // The steps are wrong, the `on:` block is not: the schedule index
    // keeps the schedule, and each fire records the compile failure.
    let yaml = r#"
            on: { cron: { schedule: [" @hourly", "0 2 * * *", "*/1 * * * *", "nope"] } }
            steps: [{ id: a }]
            "#;
    assert_eq!(cron_schedules_of(yaml), ["0 2 * * *", "@hourly"]);
    assert!(cron_schedules_of("kind: library\non: { cron: { schedule: \"@daily\" } }").is_empty());
    assert!(cron_schedules_of(": not yaml").is_empty());
    assert!(cron_schedules_of("on: { push: {} }").is_empty());
}

#[test]
fn the_catalog_marks_an_empty_or_comment_only_file_unreadable() {
    // `triggers_of` reads every field as optional, so a file with no
    // document must still be refused, not listed as a Pipeline with no
    // triggers.
    for text in [
        "",
        "\n\n",
        "# a Pipeline, one day\n",
        "  # indented\n\n# two\n",
    ] {
        match triggers_of(text) {
            Err(crate::PipelineError::Parse(e)) => {
                assert!(e.contains("no document"), "{text:?}: {e}")
            }
            other => panic!("{text:?}: {other:?}"),
        }
    }
    assert!(triggers_of("on: { push: {} }\n").is_ok());
}

/// The list of pipelines reads a file without compiling it. Kills: an
/// unusable `display_category` or `name` taking the pipeline, or its
/// triggers, out of the list; and showing an unchecked category.
#[test]
fn the_catalog_reads_the_category_and_leaves_out_one_it_cannot_use() {
    let read =
        catalog_of("name: Ship it\ndisplay_category: \" Deploys \"\non: { manual: {} }\n").unwrap();
    assert_eq!(read.name.as_deref(), Some("Ship it"));
    assert_eq!(read.display_category.as_deref(), Some("Deploys"));
    for bad in [
        "[a, b]".to_string(),
        "3".into(),
        "\"\"".into(),
        "x".repeat(41),
    ] {
        let read = catalog_of(&format!(
            "display_category: {bad}\non: {{ manual: {{}} }}\n"
        ))
        .unwrap_or_else(|e| panic!("{bad}: {e}"));
        assert_eq!(read.display_category, None, "{bad}");
        assert!(read.triggers.0.contains_key("manual"), "{bad}");
    }
}

#[test]
fn a_cron_trigger_without_a_valid_schedule_fails_at_submit() {
    for (on, says) in [
        ("{ cron: {} }", "trigger `cron`: needs a `schedule`"),
        (
            r#"{ cron: { schedule: "0 25 * * *" } }"#,
            "hour: `25` is outside 0-23",
        ),
        (
            r#"{ cron: { schedule: ["@daily", "@daily"] } }"#,
            "listed twice",
        ),
        (
            r#"{ cron: { schedule: "*/2 * * * *" } }"#,
            "at most every 5 minutes",
        ),
        (
            r#"{ push: { schedule: "@daily" } }"#,
            "`schedule` belongs to `on: cron:`",
        ),
    ] {
        let diags = errors(&format!("on: {on}\nsteps: [{{ id: a, image: busybox }}]"));
        assert!(diags.iter().any(|d| d.contains(says)), "{on}: {diags:?}");
    }
}

#[test]
fn an_upstream_trigger_names_a_pipeline_and_known_endings() {
    for (on, says) in [
        ("{ upstream: {} }", "trigger `upstream`: needs a `pipeline`"),
        (r#"{ upstream: { pipeline: " " } }"#, "needs a `pipeline`"),
        (
            "{ upstream: { pipeline: ci, status: cancelled } }",
            "status `cancelled` is not one of succeeded, failed",
        ),
        (
            "{ push: { pipeline: ci } }",
            "`pipeline` belongs to `on: upstream:`",
        ),
        (
            "{ push: { status: failed } }",
            "`status` belongs to `on: upstream:`",
        ),
    ] {
        let diags = errors(&format!("on: {on}\nsteps: [{{ id: a, image: busybox }}]"));
        assert!(diags.iter().any(|d| d.contains(says)), "{on}: {diags:?}");
    }
    let ir = compile(
        "on: { upstream: { pipeline: ci, status: [succeeded, failed] } }\n\
         steps: [{ id: a, image: busybox }]",
    );
    assert_eq!(ir.triggers.0["upstream"].status, ["succeeded", "failed"]);
}

#[test]
fn an_upstream_trigger_matches_its_pipeline_and_endings_only() {
    let ir = compile(
        r#"
            on:
              upstream:
                pipeline: ci
                when: "event.branch == 'main'"
            steps:
              - { id: a, image: busybox }
            "#,
    );
    let ctx = |pipeline: &str, status: &str, branch: &str| json!({ "event": { "pipeline": pipeline, "status": status, "branch": branch } });
    assert!(matches_trigger(&ir, "upstream", &ctx("ci", "succeeded", "main")).unwrap());
    // Another pipeline, a failure (the default is successes only), and
    // the `when:` all still apply.
    assert!(!matches_trigger(&ir, "upstream", &ctx("lint", "succeeded", "main")).unwrap());
    assert!(!matches_trigger(&ir, "upstream", &ctx("ci", "failed", "main")).unwrap());
    assert!(!matches_trigger(&ir, "upstream", &ctx("ci", "succeeded", "dev")).unwrap());
    assert_eq!(
        upstream_pipeline_of("on: { upstream: { pipeline: ci } }\nsteps: [{ id: a }]").as_deref(),
        Some("ci"),
        "read from a file that does not compile"
    );
    assert_eq!(upstream_pipeline_of("on: { push: {} }"), None);
}

#[test]
fn bad_cel_in_when_or_interpolation_fails_at_submit() {
    let when = errors(r#"steps: [{ id: a, image: busybox, when: "1 +" }]"#);
    assert!(when.iter().any(|d| d.contains("when")), "got {when:?}");

    let interp = errors(r#"steps: [{ id: a, image: "img:${{ 1 + }}" }]"#);
    assert!(!interp.is_empty(), "expected a submit-time CEL error");
}

/// git-bug 418f55e: `event.changed_paths` in a `when:`.
const PATH_FILTER: &str = r#"
on:
  push:
    when: 'event.changed_paths.exists(p, p.startsWith("docker/ci-tools/"))'
steps:
  - { id: build, image: busybox }
"#;

/// A push's `when:` context as the server builds it once the paths are
/// decided: `Some` is a known list, `None` an unknown one, and
/// `event.changed_paths_known` says which.
fn push_ctx(branch: &str, paths: Option<&[&str]>) -> serde_json::Value {
    let mut ctx = json!({ "event": { "kind": "push", "branch": branch } });
    ctx["event"]["changed_paths_known"] = json!(paths.is_some());
    if let Some(p) = paths {
        ctx["event"]["changed_paths"] = json!(p);
    }
    ctx
}

#[test]
fn a_known_path_list_filters_the_trigger() {
    let ir = compile(PATH_FILTER);
    assert!(reads_changed_paths(&ir, "push"));
    assert!(!matches_trigger(&ir, "push", &push_ctx("main", Some(&["README.md"]))).unwrap());
    assert!(matches_trigger(
        &ir,
        "push",
        &push_ctx("main", Some(&["README.md", "docker/ci-tools/Dockerfile"]))
    )
    .unwrap());
    // An empty list is known: nothing changed under the directory.
    assert!(!matches_trigger(&ir, "push", &push_ctx("main", Some(&[]))).unwrap());
    assert!(
        changed_paths_unapplied(&ir, "push", &push_ctx("main", Some(&[])))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn an_unknown_path_list_counts_a_when_that_needs_it_as_true() {
    let ir = compile(PATH_FILTER);
    let ctx = push_ctx("feat", None);
    assert!(matches_trigger(&ir, "push", &ctx).unwrap());
    assert_eq!(
        changed_paths_unapplied(&ir, "push", &ctx).unwrap(),
        vec!["on.push".to_string()]
    );
}

#[test]
fn the_rest_of_a_when_still_decides_alone_when_it_can() {
    let ir = compile(
        r#"
on:
  push:
    when: 'event.branch == "main" && event.changed_paths.exists(p, p.startsWith("docker/"))'
steps:
  - { id: build, image: busybox }
"#,
    );
    // Another branch: false whatever the paths are, so nothing was skipped
    // for want of them.
    assert!(!matches_trigger(&ir, "push", &push_ctx("feat", None)).unwrap());
    assert!(
        changed_paths_unapplied(&ir, "push", &push_ctx("feat", None))
            .unwrap()
            .is_empty()
    );
    // `main`: the answer needs the paths, so the trigger runs.
    assert!(matches_trigger(&ir, "push", &push_ctx("main", None)).unwrap());
    // An error that no path list removes is still an error. (With `||`,
    // a list that makes the other side true absorbs the error, as it
    // does when the list is known.)
    let typo = compile(
        r#"
on:
  push:
    when: 'event.nope == "x" && event.changed_paths.size() >= 0'
steps:
  - { id: build, image: busybox }
"#,
    );
    assert!(matches_trigger(&typo, "push", &push_ctx("main", None)).is_err());
}

#[test]
fn a_when_that_does_not_read_the_paths_is_unaffected() {
    let ir = compile(
        r#"
on:
  push:
    when: "event.branch == 'main'"
steps:
  - { id: build, image: busybox }
"#,
    );
    assert!(!reads_changed_paths(&ir, "push"));
    assert!(!matches_trigger(&ir, "push", &push_ctx("feat", None)).unwrap());
    assert!(
        changed_paths_unapplied(&ir, "push", &push_ctx("feat", None))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_step_when_follows_the_same_rule() {
    let ir = compile(
        r#"
on: { push: {} }
steps:
  - id: image
    image: busybox
    when: 'event.changed_paths.exists(p, p.startsWith("docker/ci-tools/"))'
  - { id: test, image: busybox }
"#,
    );
    assert!(reads_changed_paths(&ir, "push"));
    let readme = push_ctx("main", Some(&["README.md"]));
    assert_eq!(guarded_off(&ir, &readme).unwrap(), vec!["image"]);
    let unknown = push_ctx("main", None);
    assert!(guarded_off(&ir, &unknown).unwrap().is_empty());
    assert_eq!(
        changed_paths_unapplied(&ir, "push", &unknown).unwrap(),
        vec!["step `image`".to_string()]
    );
}

// Attack: a `when:` that tests for the field before reading it decides
// `false` on its own when the list is unknown (a new branch, a pull request
// with 3000 files), so the Pipeline is skipped with no note. Safe outcome:
// it counts as matched and is reported as not applied.
#[test]
fn a_presence_test_on_an_unknown_path_list_does_not_skip_the_trigger() {
    for when in [
        r#"has(event.changed_paths) && event.changed_paths.exists(p, p.startsWith("src/"))"#,
        r#""changed_paths" in event && event.changed_paths.exists(p, p.startsWith("src/"))"#,
    ] {
        let ir = compile(&format!(
            "on:\n  push:\n    when: '{when}'\nsteps:\n  - {{ id: scan, image: busybox }}\n"
        ));
        let ctx = push_ctx("feat", None);
        assert!(
            matches_trigger(&ir, "push", &ctx).unwrap_or(false),
            "skipped silently: {when}"
        );
        assert_eq!(
            changed_paths_unapplied(&ir, "push", &ctx).unwrap_or_default(),
            vec!["on.push".to_string()],
            "{when}"
        );
    }
}

// Attack: a `when:` that indexes the list fails on the empty probe list, so
// an unknown list turns the trigger into an error and the delivery stops
// there, before the Pipeline files after it. Safe outcome: it counts as
// matched, like any other `when:` that needs the list.
#[test]
fn a_when_that_indexes_an_unknown_path_list_still_matches() {
    let ir = compile(
        r#"
on:
  push:
    when: 'event.changed_paths[0].startsWith("src/")'
steps:
  - { id: scan, image: busybox }
"#,
    );
    let got = matches_trigger(&ir, "push", &push_ctx("feat", None));
    assert!(matches!(got, Ok(true)), "got: {got:?}");
}

// Attack: make the list unknown (push a new branch) so that a `when:` which
// also restricts the branch counts as matched. Safe outcome: the branch
// test still decides, whichever side of `&&` it is written on.
#[test]
fn an_unknown_path_list_does_not_override_a_false_branch_test_on_either_side() {
    for when in [
        r#"event.changed_paths.exists(p, p.startsWith("deploy/")) && event.branch == "main""#,
        r#"event.branch == "main" && event.changed_paths.exists(p, p.startsWith("deploy/"))"#,
        r#"!(event.branch != "main" || !event.changed_paths.exists(p, p.startsWith("deploy/")))"#,
    ] {
        let ir = compile(&format!(
            "on:\n  push:\n    when: '{when}'\nsteps:\n  - {{ id: deploy, image: busybox }}\n"
        ));
        assert!(
            !matches_trigger(&ir, "push", &push_ctx("feat", None)).unwrap(),
            "ran off main: {when}"
        );
        assert!(matches_trigger(&ir, "push", &push_ctx("main", None)).unwrap());
    }
}

/// `event.changed_paths_known` (ADR-0081 §6): an author writes
/// `event.changed_paths_known && …` so a trigger skips on an unknown list.
/// It decides on either side of `&&`, an empty list is known, and a
/// `when:` the flag decided was applied, so no place is reported.
#[test]
fn changed_paths_known_decides_a_when_on_either_side_and_negated() {
    let guarded = [
        r#"event.changed_paths_known && event.changed_paths.exists(p, p.startsWith("docker/"))"#,
        r#"event.changed_paths.exists(p, p.startsWith("docker/")) && event.changed_paths_known"#,
    ];
    let contexts: [(&str, Option<&[&str]>); 4] = [
        ("unknown", None),
        ("docker", Some(&["docker/x"])),
        ("readme", Some(&["README.md"])),
        ("empty", Some(&[])),
    ];
    let cases = guarded
        .iter()
        .map(|w| (*w, [false, true, false, false]))
        .chain([("!event.changed_paths_known", [true, false, false, false])]);
    for (when, want) in cases {
        let ir = compile(&format!(
            "on:\n  push:\n    when: '{when}'\nsteps:\n  - {{ id: deploy, image: busybox }}\n"
        ));
        assert!(reads_changed_paths(&ir, "push"), "{when}");
        for ((name, paths), want) in contexts.iter().zip(want) {
            let ctx = push_ctx("main", *paths);
            assert_eq!(
                matches_trigger(&ir, "push", &ctx).unwrap(),
                want,
                "{when} on {name}"
            );
            assert!(
                changed_paths_unapplied(&ir, "push", &ctx)
                    .unwrap()
                    .is_empty(),
                "{when} on {name}: the flag decided, nothing was counted as true"
            );
        }
    }
}

// Attack on the order the server decides in: before the forge is asked
// (neither field in the context), a guard that read the flag as `false`,
// or as any one value (`==`, `!=` and `in` answer for every value),
// would decide "no match", the server would never ask, and the trigger
// would skip on every push whose list is in fact known. Safe outcome: a
// `when:` whose answer differs between an unknown list (flag `false`)
// and a known one (flag `true`) counts as matched, and the server asks
// and decides again; one that is `false` in both still asks nothing.
#[test]
fn changed_paths_known_is_not_decided_before_the_forge_is_asked() {
    let on_push = |when: &str| {
        compile(&format!(
            "on:\n  push:\n    when: '{when}'\nsteps:\n  - {{ id: deploy, image: busybox }}\n"
        ))
    };
    let not_asked = json!({ "event": { "kind": "push", "branch": "main" } });
    for when in [
        r#"event.changed_paths_known && event.changed_paths.exists(p, p.startsWith("docker/"))"#,
        r#"event.changed_paths_known == true && event.changed_paths.exists(p, p.startsWith("docker/"))"#,
        r#"true == event.changed_paths_known"#,
        r#"event.changed_paths_known == false"#,
        r#"event.changed_paths_known != true"#,
        r#"event.changed_paths_known in [true]"#,
        r#"event.changed_paths_known && event.changed_paths == []"#,
        r#"event.changed_paths == []"#,
        r#"event.changed_paths_known"#,
    ] {
        let ir = on_push(when);
        assert!(reads_changed_paths(&ir, "push"), "{when}");
        let got = matches_trigger(&ir, "push", &not_asked);
        assert!(matches!(got, Ok(true)), "{when}: {got:?}");
    }
    // False whatever the forge answers: decided, no request.
    let other_branch = on_push(r#"event.branch == "release" && event.changed_paths_known == true"#);
    let got = matches_trigger(&other_branch, "push", &not_asked);
    assert!(matches!(got, Ok(false)), "{got:?}");

    // After the answer, the same `when:`s decide as written.
    let unknown = push_ctx("main", None);
    let docker = push_ctx("main", Some(&["docker/x"]));
    for (when, on_unknown, on_docker) in [
        (
            r#"event.changed_paths_known == true && event.changed_paths.exists(p, p.startsWith("docker/"))"#,
            false,
            true,
        ),
        (r#"event.changed_paths_known == false"#, true, false),
    ] {
        let ir = on_push(when);
        assert_eq!(
            matches_trigger(&ir, "push", &unknown).unwrap(),
            on_unknown,
            "{when}"
        );
        assert_eq!(
            matches_trigger(&ir, "push", &docker).unwrap(),
            on_docker,
            "{when}"
        );
        assert!(
            changed_paths_unapplied(&ir, "push", &unknown)
                .unwrap()
                .is_empty(),
            "{when}"
        );
    }
}
