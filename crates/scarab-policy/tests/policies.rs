//! Realistic `run.create` policies: the ones that must check and decide as
//! expected, and the ones the checker must refuse with a useful message.

use scarab_policy::check::{check, Diagnostic, MAX_COST};
use scarab_policy::decision::PolicyOutcome;
use scarab_policy::evaluate::{evaluate, MatchContext};
use scarab_policy::ir::{compile, Level, PolicyIr};
use scarab_policy::policy::{Checkpoint, Policy};
use scarab_policy::run_create::{
    schema, FileInput, ForgeToken, Gate, GateKind, Org, Origin, OriginKind, Pipeline, Project,
    RunCreateInput, SharedService, SidecarService, Step, Trigger, TriggerKind, UpstreamGate,
};
use scarab_policy::schema::{Capped, EmptyIfAbsent, FreeText, Schema, Timestamp, Type};

fn cap<T, const N: usize>(items: Vec<T>) -> Capped<T, N> {
    Capped::new(items).expect("within the cap")
}

fn strings<const N: usize>(items: &[&str]) -> Capped<String, N> {
    cap(items.iter().map(|s| s.to_string()).collect())
}

fn at(time: &str) -> Timestamp {
    Timestamp(
        chrono::DateTime::parse_from_rfc3339(time)
            .expect("valid time")
            .to_utc(),
    )
}

fn library(name: &str, source: &str) -> Origin {
    Origin {
        kind: OriginKind::Library,
        name: name.to_string(),
        source: Some(source.to_string()),
        content_hash: "ab".repeat(32),
    }
}

fn origin(kind: OriginKind, name: &str) -> Origin {
    Origin {
        kind,
        name: name.to_string(),
        source: None,
        content_hash: "cd".repeat(32),
    }
}

fn step(id: &str) -> Step {
    Step {
        id: id.to_string(),
        image: "registry.acme.dev/rust:1.84".to_string(),
        digest: Some(format!("sha256:{}", "e".repeat(64))),
        grants: strings(&[]),
        k8s_overlay: false,
        secrets: strings(&[]),
        env_secrets: None,
        secret_inputs: None,
        identities: None,
        identity_targets: None,
        identities_before_approval: None,
        placement_profiles: strings(&[]),
        deploy: false,
        forge_token: Some(ForgeToken::Read),
        sandbox: None,
        registry_auth: None,
        run_as_user: None,
        services: None,
        uses_environment_authority: false,
        origin: cap(vec![]),
        upstream_gates: cap(vec![]),
        guarded_off: None,
        skip_when: None,
    }
}

/// A push to main of `payments-api`'s production Pipeline: a test Step, a
/// manual gate, and a deploy Step from an approved library behind it.
fn base() -> RunCreateInput {
    let deploy = Step {
        deploy: true,
        uses_environment_authority: true,
        secrets: strings(&["KUBECONFIG"]),
        origin: cap(vec![library(
            "deploy-helm",
            "github.com/acme/scarab-libs//deploy-helm.yaml",
        )]),
        upstream_gates: cap(vec![UpstreamGate {
            id: "approve".to_string(),
            kind: GateKind::Manual,
        }]),
        ..step("deploy/helm")
    };
    RunCreateInput {
        org: Org {
            name: "acme".to_string(),
        },
        project: Project {
            name: "payments-api".to_string(),
        },
        trigger: Trigger {
            kind: TriggerKind::Push,
            r#ref: Some("refs/heads/main".to_string()),
            sha: Some("f".repeat(40)),
            fork: false,
            actor: Some("octocat".to_string()),
            principal: Some("user:octocat".to_string()),
            principal_id: None,
            reason: None,
        },
        pipeline: Pipeline {
            name: "release".to_string(),
            environment: Some("production".to_string()),
            deploy: false,
        },
        steps: cap(vec![step("test"), deploy]),
        gates: cap(vec![Gate {
            id: "approve".to_string(),
            kind: GateKind::Manual,
            origin: cap(vec![]),
            dependents: strings(&["deploy/helm"]),
            skip_when: None,
            environment_approval_gate: None,
            upstream_skip_when: None,
            connections: None,
            secret_inputs: None,
        }]),
        services: None,
        file_inputs: EmptyIfAbsent(cap(vec![])),
        secret_inputs: EmptyIfAbsent(cap(vec![])),
        principal: None,
        principal_id: None,
        time: at("2026-11-02T10:00:00Z"),
    }
}

/// `base()` with the deploy Step's invoke chain replaced.
fn deploying_from(chain: Vec<Origin>) -> RunCreateInput {
    let mut input = base();
    let mut steps: Vec<Step> = vec![step("test")];
    steps.push(Step {
        origin: cap(chain),
        ..step("deploy/helm")
    });
    input.steps = cap(steps);
    input
}

fn with_steps(steps: Vec<Step>) -> RunCreateInput {
    RunCreateInput {
        steps: cap(steps),
        ..base()
    }
}

// ---------------------------------------------------------------------------
// One rule through the production path: a one-rule enforced org Policy,
// `ir::compile`d and `evaluate::evaluate`d against the input as JSON.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum RuleOutcome {
    /// `when` was false.
    DoesNotApply,
    /// `when` was true: the Policy denied with this message.
    Applies { message: String },
    /// Evaluation failed, so the Policy denied.
    DeniedOnError { error: String },
}

struct Rule {
    ir: PolicyIr,
}

impl Rule {
    fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.ir.warnings()
    }
}

/// `schema` is `run_create::schema()`, the one `compile` checks against.
fn compile_rule(schema: &Schema, when: &str, message: &str) -> Result<Rule, Vec<Diagnostic>> {
    assert_eq!(schema.checkpoint, "run.create");
    let policy = Policy::from_json(serde_json::json!({
        "name": "rule",
        "checkpoint": "run.create",
        "mode": "enforce",
        "rules": [{ "when": when, "effect": "deny", "message": message }]
    }))
    .expect("a valid Policy");
    compile(&policy, Level::Org).map(|ir| Rule { ir })
}

fn evaluate_rule(_schema: &Schema, rule: &Rule, input: &RunCreateInput) -> RuleOutcome {
    let ctx = MatchContext {
        project: input.project.name.clone(),
        environment: input.pipeline.environment.clone(),
        trigger_kind: input.trigger.kind,
    };
    let input = serde_json::to_value(input).expect("serialises");
    let d = evaluate(
        Checkpoint::RunCreate,
        scarab_policy::run_create::SCHEMA_VERSION,
        &input,
        &ctx,
        std::slice::from_ref(&rule.ir),
    );
    match &d.results[0].outcome {
        PolicyOutcome::Passed => RuleOutcome::DoesNotApply,
        PolicyOutcome::Denied { messages } => RuleOutcome::Applies {
            message: messages.join("; "),
        },
        PolicyOutcome::Error { message } => RuleOutcome::DeniedOnError {
            error: message.clone(),
        },
        other => panic!("an enforced, matched Policy: {other:?}"),
    }
}

fn outcome(schema: &Schema, when: &str, input: &RunCreateInput) -> RuleOutcome {
    let rule = compile_rule(schema, when, "denied")
        .unwrap_or_else(|e| panic!("`{when}` should check: {e:?}"));
    evaluate_rule(schema, &rule, input)
}

fn applies(schema: &Schema, when: &str, input: &RunCreateInput) -> bool {
    let rule = compile_rule(schema, when, "denied")
        .unwrap_or_else(|e| panic!("`{when}` should check: {e:?}"));
    let warnings: Vec<_> = rule.warnings().collect();
    assert!(
        warnings.is_empty(),
        "`{when}`: unexpected warnings {warnings:?}"
    );
    match evaluate_rule(schema, &rule, input) {
        RuleOutcome::Applies { .. } => true,
        RuleOutcome::DoesNotApply => false,
        RuleOutcome::DeniedOnError { error, .. } => panic!("`{when}` failed: {error}"),
    }
}

// ---------------------------------------------------------------------------
// ADR-0075 §4's example rule.
// ---------------------------------------------------------------------------

const ADR_EXAMPLE: &str = r#"steps.exists(s, s.origin.exists(o,
        o.kind == "library" &&
        !(o.source.startsWith("github.com/thulasi-ram/scarab-ci/") ||
          o.source in ["github.com/acme/scarab-libs//deploy-helm.yaml"])))"#;

#[test]
fn adr_example_checks_within_the_cost_bound_and_warns_on_source() {
    let s = schema();
    let checked = check(&s, ADR_EXAMPLE, &Type::Bool).expect("the ADR's example checks");
    // 1 + MAX_STEPS × (3 + 18 × MAX_ORIGIN), see run_create's module docs.
    assert_eq!(checked.cost, 75_265);
    assert!(checked.cost <= MAX_COST);
    // `source` is optional: `o.kind == "library"` does not tell the checker
    // it is present, so both reads draw the editor's warning.
    let warnings: Vec<String> = checked.warnings.iter().map(|w| w.to_string()).collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    for w in &warnings {
        assert!(
            w.contains("`source` is optional; guard the read with `has(o.source) && ...`"),
            "{w}"
        );
    }
}

#[test]
fn adr_example_decides() {
    let s = schema();
    let allowed = |chain: Vec<Origin>| outcome(&s, ADR_EXAMPLE, &deploying_from(chain));
    assert_eq!(outcome(&s, ADR_EXAMPLE, &base()), RuleOutcome::DoesNotApply);
    assert_eq!(
        allowed(vec![library(
            "rust",
            "github.com/thulasi-ram/scarab-ci/libs/rust.yaml"
        )]),
        RuleOutcome::DoesNotApply
    );
    assert!(matches!(
        allowed(vec![library("miner", "github.com/evil/libs//miner.yaml")]),
        RuleOutcome::Applies { .. }
    ));
    // Deeper in the chain counts too.
    assert!(matches!(
        allowed(vec![
            origin(OriginKind::File, ".scarab/lib/deploy.yaml"),
            library("miner", "github.com/evil/libs//miner.yaml"),
        ]),
        RuleOutcome::Applies { .. }
    ));
    // Files and plugins are not libraries.
    assert_eq!(
        allowed(vec![origin(OriginKind::Plugin, "argocd")]),
        RuleOutcome::DoesNotApply
    );
    // A library link without a source fails closed: the warning's point.
    assert!(matches!(
        allowed(vec![origin(OriginKind::Library, "nameless")]),
        RuleOutcome::DeniedOnError { .. }
    ));
}

#[test]
fn adr_example_with_has_guard_has_no_warnings() {
    let s = schema();
    let when = r#"steps.exists(s, s.origin.exists(o,
        o.kind == "library" && has(o.source) &&
        !(o.source.startsWith("github.com/thulasi-ram/scarab-ci/") ||
          o.source in ["github.com/acme/scarab-libs//deploy-helm.yaml"])))"#;
    assert!(!applies(&s, when, &base()));
    assert!(applies(
        &s,
        when,
        &deploying_from(vec![library("miner", "github.com/evil/libs//miner.yaml")])
    ));
}

// ---------------------------------------------------------------------------
// Policies that check and decide.
// ---------------------------------------------------------------------------

#[test]
fn every_plugin_gate_is_refused() {
    let s = schema();
    let when = r#"gates.exists(g, g.kind == "plugin")"#;
    assert!(!applies(&s, when, &base()));
    let mut input = base();
    input.gates = cap(vec![Gate {
        id: "argocd".to_string(),
        kind: GateKind::Plugin,
        origin: cap(vec![origin(OriginKind::Plugin, "argocd")]),
        dependents: strings(&[]),
        skip_when: None,
        environment_approval_gate: None,
        upstream_skip_when: None,
        connections: None,
        secret_inputs: None,
    }]);
    assert!(applies(&s, when, &input));
}

#[test]
fn holiday_freeze_window_in_production() {
    let s = schema();
    let when = r#"has(pipeline.environment) && pipeline.environment == "production" &&
        time >= timestamp("2026-12-20T00:00:00Z") && time < timestamp("2027-01-04T00:00:00Z")"#;
    let christmas = RunCreateInput {
        time: at("2026-12-24T12:00:00Z"),
        ..base()
    };
    assert!(applies(&s, when, &christmas));
    assert!(!applies(&s, when, &base()));
    let mut staging = RunCreateInput {
        time: at("2026-12-24T12:00:00Z"),
        ..base()
    };
    staging.pipeline.environment = Some("staging".to_string());
    assert!(!applies(&s, when, &staging));
    // No Environment: the guard short-circuits instead of failing closed.
    let mut none = RunCreateInput {
        time: at("2026-12-24T12:00:00Z"),
        ..base()
    };
    none.pipeline.environment = None;
    assert!(!applies(&s, when, &none));
}

#[test]
fn privileged_grant_blocks_with_exists() {
    let s = schema();
    let when = r#"steps.exists(s, s.grants.exists(g, g == "privileged"))"#;
    assert!(!applies(&s, when, &base()));
    let privileged = Step {
        grants: strings(&["add-capabilities", "privileged"]),
        ..step("build")
    };
    assert!(applies(&s, when, &with_steps(vec![privileged])));
    assert!(!applies(&s, when, &with_steps(vec![])));
}

#[test]
fn every_image_from_the_registry_with_all_and_matches() {
    let s = schema();
    let when = r#"!steps.all(s, s.image.matches("^registry\\.acme\\.dev/"))"#;
    assert!(!applies(&s, when, &base()));
    let docker_hub = Step {
        image: "docker.io/library/alpine:3".to_string(),
        ..step("lint")
    };
    assert!(applies(
        &s,
        when,
        &with_steps(vec![step("test"), docker_hub])
    ));
}

#[test]
fn exactly_one_deploy_step_with_exists_one() {
    let s = schema();
    let when = "!steps.exists_one(s, s.deploy)";
    assert!(!applies(&s, when, &base()));
    assert!(applies(&s, when, &with_steps(vec![step("test")])));
    let two = vec![
        Step {
            deploy: true,
            ..step("a")
        },
        Step {
            deploy: true,
            ..step("b")
        },
    ];
    assert!(applies(&s, when, &with_steps(two)));
}

#[test]
fn unpinned_or_latest_image_with_has() {
    let s = schema();
    let when = r#"steps.exists(s, !has(s.digest) || s.image.endsWith(":latest"))"#;
    assert!(!applies(&s, when, &base()));
    let unpinned = Step {
        digest: None,
        ..step("build")
    };
    assert!(applies(&s, when, &with_steps(vec![unpinned])));
    let latest = Step {
        image: "registry.acme.dev/rust:latest".to_string(),
        ..step("build")
    };
    assert!(applies(&s, when, &with_steps(vec![latest])));
}

#[test]
fn content_hash_must_be_a_sha256() {
    let s = schema();
    let when = r#"steps.exists(s, s.origin.exists(o,
        size(o.content_hash) != 64 || !o.content_hash.matches("^[0-9a-f]+$")))"#;
    assert!(!applies(&s, when, &base()));
    let mut short = origin(OriginKind::File, ".scarab/lib/x.yaml");
    short.content_hash = "abc".to_string();
    assert!(applies(&s, when, &deploying_from(vec![short])));
}

#[test]
fn payments_projects_get_one_plugin() {
    let s = schema();
    let when = r#"project.name.startsWith("payments-") && gates.exists(g,
        g.origin.exists(o, o.kind == "plugin" && !(o.name in ["scarab/argocd"])))"#;
    let with_plugin = |project: &str, plugin: &str| {
        let mut input = base();
        input.project.name = project.to_string();
        input.gates = cap(vec![Gate {
            id: "sync".to_string(),
            kind: GateKind::Plugin,
            origin: cap(vec![origin(OriginKind::Plugin, plugin)]),
            dependents: strings(&[]),
            skip_when: None,
            environment_approval_gate: None,
            upstream_skip_when: None,
            connections: None,
            secret_inputs: None,
        }]);
        input
    };
    assert!(applies(&s, when, &with_plugin("payments-api", "acme/helm")));
    assert!(!applies(
        &s,
        when,
        &with_plugin("payments-api", "scarab/argocd")
    ));
    assert!(!applies(&s, when, &with_plugin("web", "acme/helm")));
}

#[test]
fn no_local_files_in_production_with_a_conditional() {
    let s = schema();
    let when = r#"has(pipeline.environment)
        ? pipeline.environment == "production" &&
          steps.exists(s, s.origin.exists(o, o.kind == "file"))
        : false"#;
    let local = deploying_from(vec![origin(OriginKind::File, ".scarab/lib/deploy.yaml")]);
    assert!(applies(&s, when, &local));
    let mut no_env = local;
    no_env.pipeline.environment = None;
    assert!(!applies(&s, when, &no_env));
    assert!(!applies(&s, when, &base()));
}

#[test]
fn blocklist_as_a_map_literal() {
    let s = schema();
    let when = r#"steps.exists(s, s.image in {"evil/miner:1": true, "bad/image:2": true})"#;
    let bad = Step {
        image: "bad/image:2".to_string(),
        ..step("x")
    };
    assert!(applies(&s, when, &with_steps(vec![bad])));
    assert!(!applies(&s, when, &base()));
}

#[test]
fn path_traversal_in_an_origin_name() {
    let s = schema();
    let when = r#"steps.exists(s, s.origin.exists(o,
        o.name.contains("..") || o.name.endsWith("/")))"#;
    assert!(applies(
        &s,
        when,
        &deploying_from(vec![origin(OriginKind::File, ".scarab/../x.yaml")])
    ));
    assert!(!applies(&s, when, &base()));
}

#[test]
fn environment_authority_needs_a_manual_gate_upstream() {
    // ADR-0075 §5's deny: a Step using the Environment's authority with no
    // manual gate before it. It must fit the cost bound.
    let s = schema();
    let when = r#"steps.exists(s, s.uses_environment_authority &&
        !s.upstream_gates.exists(g, g.kind == "manual"))"#;
    assert_eq!(check(&s, when, &Type::Bool).expect("checks").cost, 85_505);
    assert!(!applies(&s, when, &base()));
    let ungated = Step {
        uses_environment_authority: true,
        secrets: strings(&["TOKEN"]),
        ..step("deploy")
    };
    assert!(applies(&s, when, &with_steps(vec![ungated])));
}

/// The rules of the docs that forbid or narrow cloud identities usable before
/// approval. An input recorded before the field existed matches neither.
/// Kills: a Policy that cannot see them, or errors on an older input.
#[test]
fn a_policy_forbids_or_narrows_identities_before_approval() {
    let s = schema();
    let none = r#"steps.exists(s, has(s.identities_before_approval) &&
        s.identities_before_approval.size() > 0)"#;
    let narrow = r#"steps.exists(s, has(s.identities_before_approval) &&
        s.identities_before_approval.exists(i, i != 'aws-plan' || project.name != 'infra'))"#;
    let plan = |project: &str, listed: Option<&[&str]>| {
        let mut input = with_steps(vec![Step {
            identities: Some(strings(&["aws-plan"])),
            identities_before_approval: listed.map(strings),
            ..step("plan")
        }]);
        input.project.name = project.to_string();
        input
    };
    let cases = [
        ("older input", plan("infra", None), false, false),
        ("gated", plan("infra", Some(&[])), false, false),
        ("in infra", plan("infra", Some(&["aws-plan"])), true, false),
        ("elsewhere", plan("web", Some(&["aws-plan"])), true, true),
        ("another", plan("infra", Some(&["aws-deploy"])), true, true),
    ];
    for (what, input, denied_by_none, denied_by_narrow) in cases {
        assert_eq!(applies(&s, none, &input), denied_by_none, "{what}");
        assert_eq!(applies(&s, narrow, &input), denied_by_narrow, "{what}");
    }
}

#[test]
fn manual_dispatch_needs_a_reason() {
    // ADR-0075 §5: a missing reason is a deny over `reason`.
    let s = schema();
    let when = r#"trigger.kind in ["manual", "api"] && !has(trigger.reason)"#;
    assert!(!applies(&s, when, &base()));
    let mut manual = base();
    manual.trigger.kind = TriggerKind::Manual;
    assert!(applies(&s, when, &manual));
    manual.trigger.reason = Some("hotfix".into());
    assert!(!applies(&s, when, &manual));
}

#[test]
fn duration_literals_compare() {
    let s = schema();
    assert!(applies(
        &s,
        r#"duration("1h30m") > duration("1h")"#,
        &base()
    ));
}

#[test]
fn rule_message_is_static() {
    let s = schema();
    let rule = compile_rule(
        &s,
        r#"trigger.fork"#,
        "Runs from forks are not allowed here.",
    )
    .expect("checks");
    let mut fork = base();
    fork.trigger.fork = true;
    assert_eq!(
        evaluate_rule(&s, &rule, &fork),
        RuleOutcome::Applies {
            message: "Runs from forks are not allowed here.".to_string()
        }
    );
}

/// git-bug 328010f: the documented rule denying root services.
const NO_ROOT_SERVICES: &str = r#"(services != null && services.exists(v, v.run_as_root))
    || steps.exists(s, has(s.services) && s.services.exists(v, v.run_as_root))"#;

fn sidecar(run_as_root: bool, run_as_user: Option<u64>) -> SidecarService {
    SidecarService {
        index: 0,
        image: "postgres:16".to_string(),
        digest: None,
        grants: strings(if run_as_root { &["run-as-root"] } else { &[] }),
        run_as_root,
        run_as_user,
    }
}

fn shared(run_as_root: bool, run_as_user: Option<u64>) -> SharedService {
    SharedService {
        name: "db".to_string(),
        image: "postgres:16".to_string(),
        digest: None,
        grants: strings(if run_as_root { &["run-as-root"] } else { &[] }),
        run_as_root,
        run_as_user,
    }
}

/// A Policy denying root services checks within the cost bound with no
/// warning, and denies a root sidecar or a root shared service, not a
/// non-root one.
#[test]
fn root_services_are_denied() {
    let s = schema();
    let checked = check(&s, NO_ROOT_SERVICES, &Type::Bool).expect("checks");
    assert!(checked.cost <= MAX_COST, "{}", checked.cost);

    let with_sidecar = |v: SidecarService| {
        with_steps(vec![Step {
            services: Some(cap(vec![v])),
            ..step("test")
        }])
    };
    let with_shared = |v: SharedService| RunCreateInput {
        services: Some(cap(vec![v])),
        ..base()
    };
    assert!(applies(
        &s,
        NO_ROOT_SERVICES,
        &with_sidecar(sidecar(true, Some(0)))
    ));
    assert!(applies(
        &s,
        NO_ROOT_SERVICES,
        &with_shared(shared(true, None))
    ));
    assert!(!applies(
        &s,
        NO_ROOT_SERVICES,
        &with_sidecar(sidecar(false, Some(999)))
    ));
    assert!(!applies(
        &s,
        NO_ROOT_SERVICES,
        &with_shared(shared(false, Some(999)))
    ));
    assert!(!applies(&s, NO_ROOT_SERVICES, &base()));
}

/// An input recorded before services were part of it has no `services` key
/// on the Run or on any Step. It still binds to the schema, and the guarded
/// rule passes rather than failing.
#[test]
fn an_input_recorded_before_services_still_evaluates() {
    let s = schema();
    let rule = compile_rule(&s, NO_ROOT_SERVICES, "denied").expect("checks");
    let mut old = serde_json::to_value(base()).unwrap();
    old.as_object_mut().unwrap().remove("services");
    for step in old["steps"].as_array_mut().unwrap() {
        step.as_object_mut().unwrap().remove("services");
    }
    assert!(old.get("services").is_none());
    let ctx = MatchContext {
        project: "payments-api".to_string(),
        environment: Some("production".to_string()),
        trigger_kind: TriggerKind::Push,
    };
    let d = evaluate(
        Checkpoint::RunCreate,
        scarab_policy::run_create::SCHEMA_VERSION,
        &old,
        &ctx,
        std::slice::from_ref(&rule.ir),
    );
    assert_eq!(d.results[0].outcome, PolicyOutcome::Passed, "{d:?}");
}

const BIG_FILES: &str = "file_inputs.exists(f, f.size > 1048576u)";

fn file_input(size: u64) -> FileInput {
    FileInput {
        name: "notes".to_string(),
        path: "notes/release.md".to_string(),
        filename: FreeText("release notes.md".to_string()),
        size,
        sha256: "ab".repeat(32),
        uploader: "p_wes".to_string(),
        from_run: None,
    }
}

/// A rule reads the Run's file inputs: their size, and what else the list
/// carries, decides it.
/// Kills: a `file_inputs` field that does not bind, or binds the wrong
/// type for `size`.
#[test]
fn a_rule_reads_the_runs_file_inputs() {
    let s = schema();
    let with = |files: Vec<FileInput>| RunCreateInput {
        file_inputs: EmptyIfAbsent(cap(files)),
        ..base()
    };
    assert!(applies(&s, BIG_FILES, &with(vec![file_input(2 * 1048576)])));
    assert!(!applies(&s, BIG_FILES, &with(vec![file_input(10)])));
    assert!(!applies(&s, BIG_FILES, &with(Vec::new())));
    assert!(applies(
        &s,
        r#"file_inputs.exists(f, f.path == "notes/release.md" && f.uploader == "p_wes")"#,
        &with(vec![file_input(10)])
    ));
}

/// An input recorded before file inputs were part of it has no
/// `file_inputs` key. It still binds, `file_inputs` reading as an empty
/// list: a rule with no guard checks clean and does not apply, as to a Run
/// with no file.
/// Kills: a required `file_inputs` field, which would fail every stored
/// decision from before it; an absent list bound as null, which would deny
/// on error.
#[test]
fn an_input_recorded_before_file_inputs_still_evaluates() {
    let s = schema();
    let rule = compile_rule(&s, BIG_FILES, "denied").expect("checks");
    let mut old = serde_json::to_value(base()).unwrap();
    old.as_object_mut().unwrap().remove("file_inputs");
    assert!(old.get("file_inputs").is_none());
    let ctx = MatchContext {
        project: "payments-api".to_string(),
        environment: Some("production".to_string()),
        trigger_kind: TriggerKind::Push,
    };
    let d = evaluate(
        Checkpoint::RunCreate,
        scarab_policy::run_create::SCHEMA_VERSION,
        &old,
        &ctx,
        std::slice::from_ref(&rule.ir),
    );
    assert_eq!(d.results[0].outcome, PolicyOutcome::Passed, "{d:?}");
}

/// A rule refuses a reused file with `has(f.from_run)`. An input recorded
/// before reuse existed has no `from_run` key on its file; it still decides,
/// as a file uploaded for the Run does.
/// Kills: a required `from_run` field (every stored decision with a file
/// from before it would fail to bind); a `from_run` the rule cannot read.
#[test]
fn a_stored_file_input_without_from_run_decodes() {
    let s = schema();
    let when = "file_inputs.exists(f, has(f.from_run))";
    let with = |files: Vec<FileInput>| RunCreateInput {
        file_inputs: EmptyIfAbsent(cap(files)),
        ..base()
    };
    let reused = FileInput {
        from_run: Some("run-1".to_string()),
        ..file_input(10)
    };
    assert!(applies(&s, when, &with(vec![reused])));
    assert!(!applies(&s, when, &with(vec![file_input(10)])));

    let rule = compile_rule(&s, when, "denied").expect("checks");
    let mut old = serde_json::to_value(with(vec![file_input(10)])).unwrap();
    for f in old["file_inputs"].as_array_mut().unwrap() {
        f.as_object_mut().unwrap().remove("from_run");
    }
    let ctx = MatchContext {
        project: "payments-api".to_string(),
        environment: Some("production".to_string()),
        trigger_kind: TriggerKind::Push,
    };
    let d = evaluate(
        Checkpoint::RunCreate,
        scarab_policy::run_create::SCHEMA_VERSION,
        &old,
        &ctx,
        std::slice::from_ref(&rule.ir),
    );
    assert_eq!(d.results[0].outcome, PolicyOutcome::Passed, "{d:?}");
}

// ---------------------------------------------------------------------------
// Optional reads: a warning when checked, a deny when evaluated.
// ---------------------------------------------------------------------------

#[test]
fn unguarded_optional_field_warns_and_fails_closed() {
    let s = schema();
    let rule = compile_rule(
        &s,
        r#"trigger.ref.startsWith("refs/heads/release/")"#,
        "denied",
    )
    .expect("a warning, not an error");
    let warnings: Vec<String> = rule.warnings().map(|w| w.to_string()).collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("guard the read with `has(trigger.ref) && ...`"),
        "{warnings:?}"
    );
    assert_eq!(evaluate_rule(&s, &rule, &base()), RuleOutcome::DoesNotApply);
    let mut cron = base();
    cron.trigger.kind = TriggerKind::Cron;
    cron.trigger.r#ref = None;
    let RuleOutcome::DeniedOnError { error, .. } = evaluate_rule(&s, &rule, &cron) else {
        panic!("a missing optional field must deny");
    };
    assert!(error.contains("ref"), "{error}");
}

#[test]
fn unguarded_optional_variable_warns_and_fails_closed() {
    let s = schema();
    let rule = compile_rule(&s, r#"principal.startsWith("user:")"#, "denied")
        .expect("a warning, not an error");
    let warnings: Vec<String> = rule.warnings().map(|w| w.to_string()).collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("`principal` may be null"),
        "{warnings:?}"
    );
    assert!(matches!(
        evaluate_rule(&s, &rule, &base()),
        RuleOutcome::DeniedOnError { .. }
    ));
    // Equality with a null variable is false, not an error: no warning.
    assert!(!applies(&s, r#"principal == "user:octocat""#, &base()));
    assert!(applies(
        &s,
        r#"principal == "user:octocat""#,
        &RunCreateInput {
            principal: Some("user:octocat".to_string()),
            principal_id: None,
            ..base()
        }
    ));
    // Guarded, it neither warns nor fails.
    assert!(!applies(
        &s,
        r#"principal != null && principal.startsWith("bot:")"#,
        &RunCreateInput {
            principal: Some("user:octocat".to_string()),
            principal_id: None,
            ..base()
        }
    ));
    assert!(!applies(
        &s,
        r#"principal != null && principal.startsWith("bot:")"#,
        &base()
    ));
}

// ---------------------------------------------------------------------------
// Policies the checker refuses.
// ---------------------------------------------------------------------------

/// Checks `when` as a bool rule and returns its first error, rendered.
fn rejected(when: &str) -> String {
    match check(&schema(), when, &Type::Bool) {
        Ok(c) => panic!("`{when}` should be rejected, checked as {:?}", c.result),
        Err(errors) => errors[0].to_string(),
    }
}

fn assert_rejected(when: &str, expected: &str) {
    let error = rejected(when);
    assert!(
        error.contains(expected),
        "`{when}`\n  got:      {error}\n  expected: …{expected}…"
    );
}

#[test]
fn misspelt_field() {
    assert_eq!(
        rejected(r#"trigger.rfe == "x""#),
        "1:8: `trigger.rfe`: no field `rfe` on Trigger (did you mean `ref`?); \
         fields are kind, ref, sha, fork, actor, principal, principal_id, reason"
    );
}

#[test]
fn misspelt_variable() {
    assert_rejected(
        r#"triger.kind == "push""#,
        "`triger`: no variable `triger` at run.create (did you mean `trigger`?); \
         variables are org, project, trigger, pipeline, steps, gates, services, file_inputs, secret_inputs, principal, principal_id, time",
    );
}

#[test]
fn misspelt_enum_value() {
    assert_rejected(
        r#"trigger.kind == "pul_request""#,
        r#"`"pul_request"`: "pul_request" is not a TriggerKind (did you mean `pull_request`?); values are push, pull_request, tag, release, comment, cron, manual, api, upstream"#,
    );
    assert_rejected(
        r#"steps.exists(s, s.origin.exists(o, o.kind in ["file", "libary"]))"#,
        r#""libary" is not a OriginKind"#,
    );
}

#[test]
fn string_compared_with_int() {
    assert_rejected(
        r#"pipeline.name == 1"#,
        "`pipeline.name == 1`: cannot compare string with int",
    );
}

#[test]
fn timestamp_ordered_against_a_string() {
    assert_rejected(
        r#"time > "2026-01-01T00:00:00Z""#,
        "cannot order timestamp against string",
    );
}

#[test]
fn when_that_is_not_a_bool() {
    assert_rejected(
        "pipeline.name",
        "the rule must return bool, but this returns string",
    );
}

#[test]
fn string_concatenation_is_not_supported() {
    // String `+` existed for `message_expr`, which ADR-0075 removed.
    assert_rejected(
        r#"pipeline.name + "-prod" == "release-prod""#,
        "the `+` operator is not supported in policies",
    );
    assert_rejected(
        r#"steps.exists(s, s.id == pipeline.name + "/deploy")"#,
        "`pipeline.name + \"/deploy\"`: the `+` operator is not supported in policies",
    );
}

#[test]
fn unsupported_function_and_operator() {
    assert_rejected(
        r#"pipeline.name.lowerAscii() == "x""#,
        "the function `lowerAscii` is not supported in policies",
    );
    assert_rejected(
        "size(steps) * 2 > 4",
        "the `*` operator is not supported in policies",
    );
    assert_rejected(
        r#"steps[0].id == "x""#,
        "the `[]` operator is not supported in policies",
    );
}

#[test]
fn non_literal_and_invalid_regex() {
    assert_rejected(
        "pipeline.name.matches(project.name)",
        "`project.name`: matches() takes a string literal pattern in policies",
    );
    assert_rejected(r#"pipeline.name.matches("[")"#, "invalid pattern");
}

#[test]
fn macro_over_a_non_list() {
    assert_rejected(
        r#"pipeline.name.exists(c, c == "a")"#,
        "`pipeline.name`: `exists` needs a list, not string",
    );
    assert_rejected(
        "steps.map(s, s.id).size() > 0",
        "the `map/filter` macro is not supported in policies",
    );
}

#[test]
fn iteration_variable_has_the_element_type() {
    assert_rejected(
        "steps.exists(s, s.id > 3)",
        "`s.id > 3`: cannot order string against int",
    );
    assert_rejected(
        r#"steps.exists(s, s.secrets.all(x, x.name == "x"))"#,
        "`x.name`: cannot select a field from string",
    );
}

#[test]
fn cost_above_the_limit() {
    // Two macros nested over the Steps: quadratic in the Run.
    let error = rejected("steps.exists(a, steps.exists(b, a.id == b.id && a.image != b.image))");
    assert!(
        error.contains(&format!("above the limit of {MAX_COST}")),
        "{error}"
    );
    // One over the Steps and one over each Step's origin fits (the ADR's
    // example, above); so does one over the Steps and one over its secrets.
    check(
        &schema(),
        r#"steps.exists(s, s.secrets.exists(x, x == "PROD_DB"))"#,
        &Type::Bool,
    )
    .expect("steps × secrets fits");
}

#[test]
fn absent_field_is_not_null() {
    assert_rejected(
        "trigger.ref == null",
        "trigger.ref is string and is never null; test presence with has(trigger.ref)",
    );
}

#[test]
fn has_on_a_misspelt_field_and_bad_literals() {
    assert_rejected(
        "has(trigger.rfe)",
        "no field `rfe` on Trigger (did you mean `ref`?)",
    );
    assert_rejected(
        r#"time > timestamp("yesterday")"#,
        "not a valid timestamp: yesterday",
    );
    assert_rejected("does not parse (", "does not parse");
}

#[test]
fn oversized_and_overnested_rules() {
    let long = format!("pipeline.name == \"{}\"", "x".repeat(5000));
    assert_rejected(&long, "a rule is at most 4096 bytes");
    // A left-recursive chain, not `((((…`: in a debug build cel 0.15's parser
    // overflows a test thread's 2 MiB stack at about 12 nested parentheses.
    let deep = format!("pipeline{} == \"x\"", ".name".repeat(70));
    assert_rejected(&deep, "nested more than 64 deep");
}

/// git-bug 57c00ff: a field's doc comment is what the policy editor shows
/// beside the field (`GET /v1/policy-checkpoints`), and the UI cites no
/// decision record, so no checkpoint schema's doc names one.
#[test]
fn checkpoint_schema_docs_cite_no_decision_record() {
    for c in Checkpoint::ALL.into_iter().filter(|c| c.is_consulted()) {
        let version = scarab_policy::ir::schema_version(c).expect("consulted");
        let schema = scarab_policy::ir::schema_for(c, version).expect("its schema");
        let json = serde_json::to_value(&schema).expect("serialises");
        let mut docs = Vec::new();
        collect_docs(&json, &mut docs);
        assert!(!docs.is_empty(), "{}: no field docs read", c.as_str());
        for doc in docs {
            assert!(!doc.contains("ADR-"), "{}: {doc}", c.as_str());
        }
    }
}

fn collect_docs(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m {
                match (k.as_str(), x) {
                    ("doc", serde_json::Value::String(s)) => out.push(s.clone()),
                    _ => collect_docs(x, out),
                }
            }
        }
        serde_json::Value::Array(xs) => xs.iter().for_each(|x| collect_docs(x, out)),
        _ => {}
    }
}

/// ADR 0093: a rule reads a Step's `guarded_off` with `has()`, so it
/// decides an input recorded before the field existed, which has no
/// `guarded_off` at all, as it decides one where the field is unset.
#[test]
fn guarded_off_reads_with_has_and_an_input_recorded_without_it_still_decides() {
    let s = schema();
    let when = "steps.exists(s, s.deploy && !(has(s.guarded_off) && s.guarded_off))";
    assert!(applies(&s, when, &base()));
    let deploy_off = Step {
        deploy: true,
        guarded_off: Some(true),
        ..step("deploy/helm")
    };
    let test_on = Step {
        guarded_off: Some(false),
        ..step("test")
    };
    assert!(!applies(&s, when, &with_steps(vec![test_on, deploy_off])));

    // A recorded input with no `guarded_off` key on any Step.
    let rule = compile_rule(&s, when, "denied").unwrap();
    let mut recorded = serde_json::to_value(base()).unwrap();
    for step in recorded["steps"].as_array_mut().unwrap() {
        step.as_object_mut().unwrap().remove("guarded_off");
    }
    let input = base();
    let ctx = MatchContext {
        project: input.project.name.clone(),
        environment: input.pipeline.environment.clone(),
        trigger_kind: input.trigger.kind,
    };
    let d = evaluate(
        Checkpoint::RunCreate,
        scarab_policy::run_create::SCHEMA_VERSION,
        &recorded,
        &ctx,
        std::slice::from_ref(&rule.ir),
    );
    assert!(
        matches!(d.results[0].outcome, PolicyOutcome::Denied { .. }),
        "{:?}",
        d.results[0].outcome
    );
}

/// ADR 0094 §6: an org that wants a person on every prod gate refuses a
/// `skip_when` on an Environment approval gate. Both fields are read with
/// `has()`, so an input recorded before they existed still decides.
#[test]
fn a_rule_refuses_skip_when_on_an_environment_approval_gate() {
    let s = schema();
    let when = "gates.exists(g, has(g.skip_when) && has(g.environment_approval_gate) && \
                g.environment_approval_gate)";
    assert!(!applies(&s, when, &base()));
    let mut input = base();
    input.gates = cap(vec![Gate {
        id: "approve".to_string(),
        kind: GateKind::Manual,
        origin: cap(vec![]),
        dependents: strings(&["deploy/helm"]),
        skip_when: Some("outputs.plan.changes == 0".into()),
        environment_approval_gate: Some(true),
        upstream_skip_when: None,
        connections: None,
        secret_inputs: None,
    }]);
    assert!(applies(&s, when, &input));

    // A recorded input with neither key on its gate.
    let rule = compile_rule(&s, when, "denied").unwrap();
    let mut recorded = serde_json::to_value(base()).unwrap();
    for gate in recorded["gates"].as_array_mut().unwrap() {
        let gate = gate.as_object_mut().unwrap();
        gate.remove("skip_when");
        gate.remove("environment_approval_gate");
    }
    let input = base();
    let ctx = MatchContext {
        project: input.project.name.clone(),
        environment: input.pipeline.environment.clone(),
        trigger_kind: input.trigger.kind,
    };
    let d = evaluate(
        Checkpoint::RunCreate,
        scarab_policy::run_create::SCHEMA_VERSION,
        &recorded,
        &ctx,
        std::slice::from_ref(&rule.ir),
    );
    assert!(
        matches!(d.results[0].outcome, PolicyOutcome::Passed),
        "{:?}",
        d.results[0].outcome
    );
}

/// A Policy can refuse a `skip_when` placed on a Step in front of a prod
/// gate, which skips the gate as a skip on the gate does.
#[test]
fn a_rule_refuses_a_skip_when_upstream_of_an_environment_approval_gate() {
    let s = schema();
    let when =
        "gates.exists(g, has(g.environment_approval_gate) && g.environment_approval_gate && \
                has(g.upstream_skip_when) && size(g.upstream_skip_when) > 0)";
    let gate = |upstream: Option<&[&str]>| Gate {
        id: "approve".to_string(),
        kind: GateKind::Manual,
        origin: cap(vec![]),
        dependents: strings(&["deploy/helm"]),
        skip_when: None,
        environment_approval_gate: Some(true),
        upstream_skip_when: upstream.map(strings),
        connections: None,
        secret_inputs: None,
    };
    let mut input = base();
    input.gates = cap(vec![gate(Some(&["noop"]))]);
    assert!(applies(&s, when, &input));
    input.gates = cap(vec![gate(Some(&[]))]);
    assert!(!applies(&s, when, &input));
    // An input recorded before the field existed.
    input.gates = cap(vec![gate(None)]);
    assert!(!applies(&s, when, &input));
}
