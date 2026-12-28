//! Placement profiles at Run creation and in the policy test: both refuse the
//! same Steps with the same text.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::json;

use scarab_engine::stores::RunStore;
use scarab_forge::{Event, RepoRef};
use scarab_project::EnvironmentGovernanceChange;
use scarab_server::{trigger_runs_from_event, AdmissionPorts};
use scarab_testkit::{FakeClock, FakeForge, InMemoryPolicies};

use super::api::{admin, form, push, refused_reason, SHA};
use crate::step_up_harness::*;

/// The operator's placement config: profiles `big` and `ecr-push`, the
/// second carrying a registry credential.
fn placement() -> scarab_executor_k8s::PlacementConfig {
    serde_json::from_value(json!({
        "profiles": [
            { "name": "big", "k8s": { "spec": { "nodeSelector": { "pool": "big" } } } },
            { "name": "ecr-push", "registry_auth_only": true,
              "k8s": { "spec": { "serviceAccountName": "ecr-pusher" } } }
        ]
    }))
    .unwrap()
}

// RT-R2-2: a Step's `placement_profiles` come from the Pipeline file, and
// the executor's error for a name its registry does not hold, or for a
// `registry_auth_only` profile on a Step without `registry_auth`, was found
// only at launch: retried for 300 s, then the Run dead-lettered. Run
// creation now refuses both, naming the Step and the profile, and the policy
// test (what `validate --server` asks) answers a deny with the same text.
#[tokio::test]
async fn run_creation_and_the_policy_test_refuse_a_placement_profile_the_registry_refuses() {
    let h = harness_with(|st| {
        st.with_policies(Arc::new(InMemoryPolicies::new()))
            .with_placement(placement())
    });
    let (s, _) = admin(&h).await;
    let config = placement();
    let ports = AdmissionPorts {
        placement: Some(&config),
        ..AdmissionPorts::default()
    };
    for (yaml, says) in [
        (
            "on: { push: {} }\nsteps:\n  - { id: b, image: busybox, placement_profiles: [bgi] }\n",
            vec!["step `b`", "`bgi`"],
        ),
        (
            "on: { push: {} }\nsteps:\n  - { id: b, image: busybox, placement_profiles: [ecr-push] }\n",
            vec!["step `b`", "`ecr-push`", "registry_auth"],
        ),
    ] {
        let forge = FakeForge::new()
            .with_file(".scarab/ci.yaml", yaml)
            .with_commit("refs/heads/main", SHA);
        let err = refused_reason(
            trigger_runs_from_event(
                &forge,
                h.db.as_ref(),
                &FakeClock::new(1_000),
                ports,
                &push(),
            )
            .await,
        );
        for want in &says {
            assert!(err.contains(want), "{want}: {err}");
        }
        assert!(
            !err.contains("`big`"),
            "the refusal lists no other profile: {err}"
        );

        let trigger = json!({ "kind": "push", "ref": "refs/heads/main", "sha": SHA });
        let (st, b) = h
            .cookie(
                "POST",
                "/v1/orgs/acme/policy-test",
                Some(form(yaml, trigger)),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(b["decision"]["outcome"]["kind"], "deny", "{b}");
        assert_eq!(b["refusal"], json!(err), "{b}");
    }

    // A name the registry holds, and the push profile on a `registry_auth`
    // Step, are admitted. The `registry_auth` Step comes from a library the
    // org trusts with the registry credential: a Pipeline-file one is
    // refused (flow audit R2).
    use scarab_policy::library::{
        content_hash, trust_key, LibraryStore, LibraryVersion, NewInstallation, Replaces,
        TrustGrant, TrustedSource,
    };
    const LIB: &str = "kind: library\nsteps:\n  - { id: p, image: busybox, registry_auth: true }\n";
    const SOURCE: &str = "github.com/acme/libs//push.yaml@1111111111111111111111111111111111111111";
    let libs = scarab_testkit::InMemoryLibraries::new();
    libs.put_version(&LibraryVersion {
        repository_id: None,
        org: "acme".into(),
        content_hash: content_hash(LIB),
        content: LIB.into(),
        source: SOURCE.into(),
        name: "acme::push".into(),
        fetched_by: "amy".into(),
        fetched_at: 1,
        requested_ref: None,
        resolved_commit: String::new(),
    })
    .await
    .unwrap();
    libs.install(
        &NewInstallation {
            org: "acme".into(),
            name: "acme::push".into(),
            content_hash: content_hash(LIB),
            installed_by: "amy".into(),
            installed_at: 1,
            step_up_ref: None,
            requested_ref: None,
            resolved_commit: String::new(),
        },
        &Replaces::Nothing,
    )
    .await
    .unwrap();
    libs.trust_source(&TrustedSource {
        repository_id: None,
        org: "acme".into(),
        source: trust_key(SOURCE).into(),
        grant: TrustGrant::RegistryCredential,
        trusted_by: "amy".into(),
        trusted_at: 2,
        step_up_ref: Some("su-1".into()),
    })
    .await
    .unwrap();
    let yaml = "on: { push: {} }\nsteps:\n  - { id: b, image: busybox, placement_profiles: [big] }\n  - { id: p, invoke: lib:acme::push, placement_profiles: [ecr-push] }\n";
    let forge = FakeForge::new()
        .with_file(".scarab/ci.yaml", yaml)
        .with_commit("refs/heads/main", SHA);
    let created = trigger_runs_from_event(
        &forge,
        h.db.as_ref(),
        &FakeClock::new(1_000),
        ports.with_libraries(&libs),
        &push(),
    )
    .await
    .expect("admitted");
    assert_eq!(created.runs.len(), 1, "{:?}", created.refused);
}

// git-bug 952b9d8. Attack: the author of a fork's pull request writes the
// Pipeline its Run reads and names an operator profile with a ServiceAccount.
// Safe outcome: Run creation refuses it, and the policy test says the same.
// The profile that only chooses nodes stays open to the fork.
#[tokio::test]
async fn a_forks_run_may_not_name_a_profile_with_a_service_account() {
    let config: scarab_executor_k8s::PlacementConfig = serde_json::from_value(json!({
        "profiles": [
            { "name": "big", "k8s": { "spec": { "nodeSelector": { "pool": "big" } } } },
            { "name": "deployer", "k8s": { "spec": { "serviceAccountName": "prod-sa" } } }
        ]
    }))
    .unwrap();
    let h = harness_with(|st| {
        st.with_policies(Arc::new(InMemoryPolicies::new()))
            .with_placement(config.clone())
    });
    let (s, _) = admin(&h).await;
    for (profile, fork, refused) in [
        ("deployer", true, true),
        ("deployer", false, false),
        ("big", true, false),
    ] {
        let yaml = format!(
            "on: {{ pull_request: {{}} }}\nsteps:\n  - {{ id: b, image: busybox, \
             placement_profiles: [{profile}] }}\n"
        );
        // The head branch at the head commit: a pull request that says it is
        // the repository's own is believed only when the forge has that.
        let forge = FakeForge::new()
            .with_file(".scarab/ci.yaml", yaml.as_str())
            .with_commit("refs/heads/main", SHA)
            .with_branch("feature", SHA);
        let event = Event::PullRequest {
            actor: "mallory".into(),
            actor_id: String::new(),
            repo: RepoRef {
                owner: "acme".into(),
                name: "web".into(),
            },
            number: 7,
            head: SHA.into(),
            title: "fix".into(),
            base: "main".into(),
            head_branch: "feature".into(),
            fork,
        };
        let created = trigger_runs_from_event(
            &forge,
            h.db.as_ref(),
            &FakeClock::new(1_000),
            AdmissionPorts {
                placement: Some(&config),
                ..AdmissionPorts::default()
            },
            &event,
        )
        .await;
        let trigger = json!({
            "kind": "pull_request", "ref": "refs/pull/7/head", "sha": SHA, "fork": fork
        });
        let (st, b) = h
            .cookie(
                "POST",
                "/v1/orgs/acme/policy-test",
                Some(form(&yaml, trigger)),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        if refused {
            let refusal = b["refusal"].as_str().expect("a refusal");
            assert!(refusal.contains("`deployer`"), "{refusal}");
            assert!(!refusal.contains("prod-sa"), "{refusal}");
            assert_eq!(refused_reason(created), refusal);
        } else {
            let created = created.unwrap_or_else(|e| panic!("{profile}, fork {fork}: {e}"));
            assert_eq!(created.runs.len(), 1, "{:?}", created.refused);
            assert!(b.get("refusal").is_none(), "{profile}, fork {fork}: {b}");
        }
    }
}

// git-bug 9045415. Attack: an author names a profile the operator opened to
// other Orgs and Projects only. Safe outcome: no Run is created, the policy
// test gives the same refusal, and neither says who may have the profile. A
// Run of a listed Org is created.
#[tokio::test]
async fn a_run_may_not_name_a_profile_closed_to_its_project() {
    let yaml = "on: { push: {} }\nsteps:\n  - { id: b, image: busybox, \
                placement_profiles: [gpu] }\n";
    for (only_for, open) in [
        (
            json!({ "orgs": ["globex"], "projects": ["acme/ml"] }),
            false,
        ),
        (json!({ "orgs": ["Acme"] }), true),
    ] {
        let config: scarab_executor_k8s::PlacementConfig = serde_json::from_value(json!({
            "profiles": [{ "name": "gpu", "only_for": only_for }]
        }))
        .unwrap();
        let h = harness_with(|st| {
            st.with_policies(Arc::new(InMemoryPolicies::new()))
                .with_placement(config.clone())
        });
        let (s, _) = admin(&h).await;
        let forge = FakeForge::new()
            .with_file(".scarab/ci.yaml", yaml)
            .with_commit("refs/heads/main", SHA);
        let created = trigger_runs_from_event(
            &forge,
            h.db.as_ref(),
            &FakeClock::new(1_000),
            AdmissionPorts {
                placement: Some(&config),
                ..AdmissionPorts::default()
            },
            &push(),
        )
        .await;
        let trigger = json!({ "kind": "push", "ref": "refs/heads/main", "sha": SHA });
        let (st, b) = h
            .cookie(
                "POST",
                "/v1/orgs/acme/policy-test",
                Some(form(yaml, trigger)),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        if open {
            let created = created.expect("admitted");
            assert_eq!(created.runs.len(), 1, "{:?}", created.refused);
            assert!(b.get("refusal").is_none(), "{b}");
        } else {
            let refusal = refused_reason(created);
            assert!(
                refusal.contains("step `b`")
                    && refusal.contains("`gpu`")
                    && !refusal.contains("globex")
                    && !refusal.contains("acme/ml"),
                "{refusal}"
            );
            assert_eq!(b["refusal"], json!(refusal), "{b}");
            assert!(h.db.list_runs(10).await.unwrap().is_empty(), "no Run");
        }
    }
}

// git-bug 625c337: a Step with an admitted `privileged` or `SYS_ADMIN` runs
// only on a `privileged_only` placement profile, and no other Step may name
// one. Run creation refuses what the config cannot place, the policy test
// answers a deny with the same text, and neither lists a profile the author
// did not write. With one such profile the Run is created.
#[tokio::test]
async fn run_creation_and_the_policy_test_refuse_a_privileged_step_with_nowhere_to_run() {
    use scarab_project::{
        EnvironmentGovernanceStore, EnvironmentProjectEligibility,
        EnvironmentProjectPrivilegeGrant, ImageGrant,
    };
    let digest = format!("sha256:{}", "a".repeat(64));
    let grant = EnvironmentProjectPrivilegeGrant {
        org: "acme".into(),
        environment: "prod".into(),
        project: "web".into(),
        privileged_images: vec![ImageGrant {
            image_digest: digest.clone(),
            privileged: true,
            capabilities: vec!["SYS_ADMIN".into()],
        }],
        permit_k8s_overlay: false,
    };
    let governance = Arc::new(
        scarab_testkit::InMemoryEnvironmentGovernance::new().with_environment(
            "acme",
            "prod",
            EnvironmentProjectEligibility::AllProjects,
        ),
    );
    governance
        .change_environment_governance(
            EnvironmentGovernanceChange::ProjectPrivilegeGrant {
                grant: &grant,
                expected: None,
            },
            "amy",
            1,
            None,
        )
        .await
        .unwrap();
    let privileged_only = |name: &str| {
        json!({ "name": name, "privileged_only": true,
                "k8s": { "spec": { "nodeSelector": { "pool": name } } } })
    };
    let step = |fields: &str| {
        format!(
            "on: {{ manual: {{}} }}\nenvironment: prod\nsteps:\n  - {{ id: flash, image: \
             \"reg/x@{digest}\", command: [\"true\"], {fields} }}\n"
        )
    };
    for (profiles, yaml, refused) in [
        (
            json!([{ "name": "big" }]),
            step("security: { privileged: true }"),
            Some("step `flash` uses `privileged`."),
        ),
        (
            json!([privileged_only("shed"), privileged_only("vault")]),
            step("security: { add_capabilities: [SYS_ADMIN] }"),
            Some("step `flash` uses `SYS_ADMIN`."),
        ),
        (
            json!([privileged_only("shed"), privileged_only("vault")]),
            step("placement_profiles: [shed]"),
            Some("placement profile `shed` is only for"),
        ),
        (
            json!([privileged_only("shed")]),
            step("security: { privileged: true }"),
            None,
        ),
    ] {
        let config: scarab_executor_k8s::PlacementConfig =
            serde_json::from_value(json!({ "profiles": profiles })).unwrap();
        let (g, p) = (governance.clone(), config.clone());
        let h = harness_with(move |st| {
            st.with_policies(Arc::new(InMemoryPolicies::new()))
                .with_environment_governance(g)
                .with_placement(p)
        });
        let forge = FakeForge::new()
            .with_file(".scarab/ci.yaml", yaml.as_str())
            .with_commit("refs/heads/main", SHA);
        let created = scarab_server::dispatch_run(
            &forge,
            h.db.as_ref(),
            &FakeClock::new(1_000),
            AdmissionPorts {
                placement: Some(&config),
                ..AdmissionPorts::governance(Some(governance.as_ref()))
            },
            "amy".into(),
            RepoRef {
                owner: "acme".into(),
                name: "web".into(),
            },
            "refs/heads/main".into(),
            "ci".into(),
            Default::default(),
            scarab_server::DispatchKind::Manual,
            None,
        )
        .await;

        let (s, _) = admin(&h).await;
        let trigger = json!({ "kind": "manual", "ref": "refs/heads/main", "sha": SHA });
        let (st, b) = h
            .cookie(
                "POST",
                "/v1/orgs/acme/policy-test",
                Some(form(&yaml, trigger)),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let Some(says) = refused else {
            created.expect("the one privileged-only profile takes the step");
            assert_eq!(b["decision"]["outcome"]["kind"], "allow", "{b}");
            continue;
        };
        let err = created.expect_err(says).to_string();
        assert!(err.contains(says), "{err}");
        assert!(!err.contains("`big`") && !err.contains("`vault`"), "{err}");
        assert_eq!(b["decision"]["outcome"]["kind"], "deny", "{b}");
        let refusal = b["refusal"].as_str().expect("a refusal");
        assert!(err.contains(refusal), "{err} / {refusal}");
    }
}

// The policy test decides a library Step's `registry_auth: ${{ inputs.push }}`
// as Run creation does (owner decision 2026-12-06). With `push: false` the
// Step asks for no credential: neither its `file:` library (the repository's
// own Step) nor the push profile it names refuses the Run, and the answer is
// allow. With `push: true` it asks, and the answer is the deny Run creation
// gives a repository's own `registry_auth` Step.
#[tokio::test]
async fn the_policy_test_decides_registry_auth_from_a_library_input() {
    let h = harness_with(|st| {
        st.with_policies(Arc::new(InMemoryPolicies::new()))
            .with_placement(placement())
    });
    let (s, _) = admin(&h).await;
    const LIB: &str = "kind: library\ninterface:\n  inputs:\n    - { name: push, type: boolean, required: false, default: false }\nsteps:\n  - { id: p, image: busybox, registry_auth: \"${{ inputs.push }}\" }\n";
    for push in [false, true] {
        let yaml = format!(
            "on: {{ push: {{}} }}\nsteps:\n  - {{ id: x, invoke: file:.scarab/lib/push.yaml, placement_profiles: [ecr-push], with: {{ push: {push} }} }}\n"
        );
        let trigger = json!({ "kind": "push", "ref": "refs/heads/main", "sha": SHA });
        let mut body = form(&yaml, trigger);
        body["pipeline"]["libs"] = json!({ ".scarab/lib/push.yaml": LIB });
        let (st, b) = h
            .cookie("POST", "/v1/orgs/acme/policy-test", Some(body), &s)
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        if push {
            assert_eq!(b["decision"]["outcome"]["kind"], "deny", "{b}");
            let refusal = b["refusal"].as_str().expect("a refusal");
            assert!(
                refusal.contains("step `x/p` asks for `registry_auth`"),
                "{refusal}"
            );
        } else {
            assert_eq!(b["decision"]["outcome"]["kind"], "allow", "{b}");
            assert!(b.get("refusal").is_none(), "{b}");
        }
    }
}
