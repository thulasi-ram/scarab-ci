//! Seed org-level Environment governance (ADR-0071) on real Postgres: one
//! Project's overlay over an Environment's baseline, with the Project
//! eligible for it.

use scarab_db_postgres::PostgresDb;
use scarab_project::EnvironmentGovernanceChange;
use scarab_project::{
    EnvironmentGovernanceStore, EnvironmentProjectEligibility, EnvironmentProjectOverlay,
    EnvironmentProtectionRules, NewEnvironmentProjectEligibility, OrgEnvironment,
    OrgEnvironmentStore,
};

/// Give `project` the overlay `rules` over Environment `name`, replacing any
/// it had. The Environment is created with the permissive baseline if
/// missing, and `project` is added to its eligibility by exact name unless
/// it already admits every Project.
pub async fn seed_project_overlay(
    pg: &PostgresDb,
    org: &str,
    project: &str,
    name: &str,
    rules: EnvironmentProtectionRules,
) {
    let existing = pg.get_org_environment(org, name).await.unwrap();
    let env = match existing {
        Some(env) => env,
        None => pg
            .put_org_environment(&OrgEnvironment {
                id: scarab_testkit::environment_id_for(org, name),
                org: org.into(),
                name: name.into(),
                display_name: None,
                description: String::new(),
                protection: Default::default(),
                eligibility: Default::default(),
                created_at: 0,
                updated_at: 0,
                updated_by: "test".into(),
            })
            .await
            .unwrap(),
    };
    if let EnvironmentProjectEligibility::Projects(mut projects) = env.eligibility {
        if !projects.iter().any(|p| p == project) {
            projects.push(project.into());
            pg.change_environment_governance(
                EnvironmentGovernanceChange::Eligibility {
                    org,
                    environment: name,
                    eligibility: &NewEnvironmentProjectEligibility::parse(
                        EnvironmentProjectEligibility::Projects(projects),
                    )
                    .unwrap(),
                    expected: None,
                },
                "test",
                0,
                None,
            )
            .await
            .unwrap();
        }
    }
    let overlay = EnvironmentProjectOverlay {
        org: org.into(),
        environment: name.into(),
        project: project.into(),
        rules,
    };
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectOverlay {
            overlay: &overlay,
            expected: None,
        },
        "test",
        0,
        None,
    )
    .await
    .unwrap();
}
