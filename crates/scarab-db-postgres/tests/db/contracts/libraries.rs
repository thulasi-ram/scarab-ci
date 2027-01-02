//! `LibraryStore` parity contract (ADR-0076 §4-§6): one suite, run against
//! the in-memory fake (`scarab_testkit::InMemoryLibraries`, always) and the
//! Postgres adapter (a throwaway database per test, skipping cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset — see `common`).

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use std::collections::{BTreeMap, BTreeSet};

use scarab_policy::library::{
    content_hash, known_repository_ids, pinned_commit, InstallGives, LibraryIdentityChoice,
    LibraryStore, LibraryStoreError, LibraryVersion, LibraryYank, NewInstallation, Replaces,
    RepositoryRead, TrustGrant, TrustedSource, CREATED_AFTER_SLACK_MS,
};
use scarab_testkit::InMemoryLibraries;

macro_rules! contract_test {
    ($name:ident, $contract:ident) => {
        mod $name {
            use super::*;

            #[tokio::test]
            async fn in_memory() {
                $contract(&InMemoryLibraries::new()).await;
            }

            #[tokio::test]
            async fn postgres() {
                let Some(tdb) = migrated_db().await else {
                    eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
                    return;
                };
                let db = PostgresDb::with_pool(tdb.pool.clone());
                db.migrate().await.unwrap();
                $contract(&db).await;
                tdb.cleanup().await;
            }
        }
    };
}

contract_test!(versions_are_kept_per_org_by_hash, versions);
contract_test!(install_upgrade_and_remove_check_what_they_replace, installs);
contract_test!(yanks_are_per_org_and_keep_the_first_reason, yanks);
contract_test!(
    prune_deletes_the_oldest_versions_never_installed,
    prune_never_installed
);
contract_test!(trust_is_per_org_by_source_and_keeps_the_first_record, trust);
contract_test!(
    an_installation_keeps_its_id_and_is_found_by_it_in_its_org,
    ids
);
contract_test!(
    an_install_carrying_grants_names_exactly_the_grants_its_source_holds,
    install_carrying
);
contract_test!(an_install_writes_what_it_gives_or_nothing, install_giving);
contract_test!(
    an_identity_choice_is_for_one_entry_of_one_source,
    identity_choices
);
contract_test!(
    an_installation_keeps_the_ref_and_commit_it_was_installed_with,
    refs
);
contract_test!(
    the_same_content_installed_over_itself_moves_to_its_new_commit,
    moves
);

contract_test!(
    what_an_org_gives_is_for_the_repository_it_was_given_to,
    per_repository
);
contract_test!(
    a_version_with_no_id_gets_one_from_a_fetch_once_it_is_not_installed,
    id_of_a_removed_version
);
contract_test!(
    a_fetch_records_the_repository_on_what_was_given_before,
    adoption
);

const DEPLOY_FILE: &str = "github.com/acme/libs//deploy.yaml";

fn from_repository(org: &str, content: &str, source: &str, id: Option<u64>) -> LibraryVersion {
    LibraryVersion {
        repository_id: id,
        ..version(org, content, &format!("{source}@aaaa"))
    }
}

/// The build sandbox, given to the repository `id`.
fn sandbox(org: &str, source: &str, id: Option<u64>, at: i64) -> TrustedSource {
    TrustedSource {
        repository_id: id,
        org: org.into(),
        source: source.into(),
        grant: TrustGrant::BuildSandbox,
        trusted_by: "user:amy".into(),
        trusted_at: at,
        step_up_ref: None,
    }
}

/// The identity `ecr-push`, chosen for `registry` for the repository `id`.
fn registry_choice(org: &str, id: Option<u64>, at: i64) -> LibraryIdentityChoice {
    LibraryIdentityChoice {
        repository_id: id,
        org: org.into(),
        source: DEPLOY_FILE.into(),
        request: "registry".into(),
        identity: "ecr-push".into(),
        chosen_by: "user:amy".into(),
        chosen_at: at,
        step_up_ref: None,
    }
}

/// Whether the version holds the sandbox, and whether it holds the choice.
async fn holds(store: &dyn LibraryStore, v: &LibraryVersion) -> (bool, bool) {
    let held = store.held_by_version(&v.org, &v.content_hash).await;
    let held = held.unwrap();
    (
        held.grants.contains(&TrustGrant::BuildSandbox),
        held.cloud_identities.contains_key("registry"),
    )
}

/// A grant and a choice hold for versions from the repository they name.
/// Another id has neither, and neither has an id on one side only. Giving
/// them to another repository takes them from the first.
/// Kills: a match by the name alone in any of the reads (`held_by_versions`,
/// the install's own check, what the compiler is handed); a missing id read
/// as any id.
async fn per_repository(store: &dyn LibraryStore) {
    let ours = from_repository("acme", V1, DEPLOY_FILE, Some(100));
    let theirs = from_repository("acme", V2, DEPLOY_FILE, Some(200));
    let unknown = from_repository("acme", "kind: library\n", DEPLOY_FILE, None);
    for v in [&ours, &theirs, &unknown] {
        store.put_version(v).await.unwrap();
    }
    store
        .trust_source(&sandbox("acme", DEPLOY_FILE, Some(100), 1))
        .await
        .unwrap();
    store
        .choose_identity(&registry_choice("acme", Some(100), 1))
        .await
        .unwrap();
    assert_eq!(holds(store, &ours).await, (true, true));
    assert_eq!(holds(store, &theirs).await, (false, false));
    assert_eq!(holds(store, &unknown).await, (false, false));

    // The install checks the grants of the version it installs.
    let carry = BTreeSet::from([TrustGrant::BuildSandbox]);
    let gives = InstallGives::default();
    let first = install("acme", &ours.content_hash, 1);
    store
        .install_giving(&first, &Replaces::Nothing, &carry, &gives)
        .await
        .unwrap();
    let upgrade = install("acme", &theirs.content_hash, 2);
    let replaces = Replaces::Version(ours.content_hash.clone());
    let err = store
        .install_giving(&upgrade, &replaces, &carry, &gives)
        .await
        .unwrap_err();
    assert_eq!(err, LibraryStoreError::CarriedGrants(BTreeSet::new()));
    store
        .install_giving(&upgrade, &replaces, &BTreeSet::new(), &gives)
        .await
        .unwrap();
    let compiled = store.installed_for_compile("acme").await.unwrap();
    assert!(compiled["acme::libs::deploy"].cloud_identities.is_empty());

    // Given to the second repository, they move.
    let moved = store
        .trust_source(&sandbox("acme", DEPLOY_FILE, Some(200), 3))
        .await
        .unwrap();
    assert_eq!((moved.repository_id, moved.trusted_at), (Some(200), 3));
    store
        .choose_identity(&registry_choice("acme", Some(200), 3))
        .await
        .unwrap();
    assert_eq!(holds(store, &theirs).await, (true, true));
    assert_eq!(holds(store, &ours).await, (false, false));
    assert_eq!(store.trusted_sources("acme").await.unwrap().len(), 1);

    // A grant with no id is for versions with none.
    store
        .trust_source(&sandbox("globex", DEPLOY_FILE, None, 1))
        .await
        .unwrap();
    let globex = from_repository("globex", V1, DEPLOY_FILE, Some(100));
    store.put_version(&globex).await.unwrap();
    assert_eq!(holds(store, &globex).await, (false, false));
    // Given again with no repository named, it is for the version's.
    let named = store
        .trust_source(&sandbox("globex", DEPLOY_FILE, None, 2))
        .await
        .unwrap();
    assert_eq!(named.repository_id, Some(100));
    assert_eq!(holds(store, &globex).await, (true, false));
    let unknown = sandbox("globex", DEPLOY_FILE, Some(999), 3);
    assert!(matches!(
        store.trust_source(&unknown).await,
        Err(LibraryStoreError::RepositoryNotFetched { id: 999, .. })
    ));

    // Equal content from another repository: what was approved is the
    // content, and its record stays the first repository's.
    let mut copied = from_repository("globex", V1, DEPLOY_FILE, Some(200));
    copied.resolved_commit = "bbbb".into();
    let stored = store.put_version(&copied).await.unwrap();
    assert_eq!(stored.repository_id, Some(100));
    assert_eq!(stored.resolved_commit, "aaaa");
}

/// A version stored without an id keeps none, and its grants, while it is
/// installed. Not installed, it takes the id of the repository the same file
/// is fetched from, and never a second one.
/// Kills: a fetch that takes a grant from an installation; a version whose id
/// a later repository replaces; one that takes the id of another file's
/// repository.
async fn id_of_a_removed_version(store: &dyn LibraryStore) {
    let old = from_repository("acme", V1, DEPLOY_FILE, None);
    store.put_version(&old).await.unwrap();
    let new = install("acme", &old.content_hash, 1);
    let installed = store.install(&new, &Replaces::Nothing).await.unwrap();
    let given = sandbox("acme", DEPLOY_FILE, None, 1);
    store.trust_source(&given).await.unwrap();

    let fetched = |source: &str, id| from_repository("acme", V1, source, Some(id));
    let id = |v: LibraryVersion| async move { store.put_version(&v).await.unwrap().repository_id };
    assert_eq!(id(fetched(DEPLOY_FILE, 200)).await, None);
    assert_eq!(holds(store, &old).await, (true, false));

    store.remove("acme", &installed.id, None).await.unwrap();
    assert_eq!(
        id(fetched("github.com/acme/fork//deploy.yaml", 300)).await,
        None
    );
    assert_eq!(id(fetched(DEPLOY_FILE, 200)).await, Some(200));
    assert_eq!(holds(store, &old).await, (false, false));
    assert_eq!(id(fetched(DEPLOY_FILE, 400)).await, Some(200));
}

/// What an org installed and gave before ids were kept keeps working, before
/// the first fetch that reads one and after it, in every file of the
/// repository. The id is not recorded on what was written before the
/// repository was created, nor once a record names another repository.
/// Kills: an adoption that leaves a grant behind its version (the install
/// loses it); one that hands a taken-over name the first repository's
/// grants; one that crosses orgs or repositories.
async fn adoption(store: &dyn LibraryStore) {
    let other_file = "github.com/Acme/Libs//lint.yaml";
    let other_repository = "github.com/acme/libs2//deploy.yaml";
    let deploy = from_repository("acme", V1, DEPLOY_FILE, None);
    let lint = from_repository("acme", V2, other_file, None);
    let libs2 = from_repository("acme", "kind: library\n", other_repository, None);
    let globex = from_repository("globex", V1, DEPLOY_FILE, None);
    for v in [&deploy, &lint, &libs2, &globex] {
        store.put_version(v).await.unwrap();
        store
            .trust_source(&sandbox(
                &v.org,
                v.source.trim_end_matches("@aaaa"),
                None,
                1,
            ))
            .await
            .unwrap();
    }
    let chosen = registry_choice("acme", None, 1);
    store.choose_identity(&chosen).await.unwrap();
    assert_eq!(holds(store, &deploy).await, (true, true));

    let hundred = RepositoryRead {
        id: 100,
        created_at: Some(0),
    };
    let adopt = |org: &'static str, read: RepositoryRead| async move {
        store
            .adopt_repository(org, DEPLOY_FILE, &read)
            .await
            .unwrap()
    };
    // Not to a repository whose age the forge did not give.
    let ageless = RepositoryRead {
        id: 100,
        created_at: None,
    };
    assert_eq!(adopt("acme", ageless).await, 0);
    // Two versions, two grants and a choice.
    assert_eq!(adopt("acme", hundred).await, 5);
    assert_eq!(adopt("acme", hundred).await, 0);
    assert_eq!(holds(store, &deploy).await, (true, true));
    assert_eq!(holds(store, &lint).await, (true, false));
    let next = from_repository("acme", "kind: library\nsteps: []\n", DEPLOY_FILE, Some(100));
    store.put_version(&next).await.unwrap();
    assert_eq!(holds(store, &next).await, (true, true));
    let unread = [("acme", &libs2), ("globex", &globex)];
    for (org, v) in unread {
        let stored = store.version(org, &v.content_hash).await.unwrap().unwrap();
        assert_eq!(stored.repository_id, None);
        assert_eq!(holds(store, v).await, (true, false));
    }

    // Another repository under the name: nothing is recorded for it.
    let late = "github.com/acme/libs//late.yaml";
    let late = from_repository("acme", "kind: library\n# late\n", late, None);
    store.put_version(&late).await.unwrap();
    let two_hundred = RepositoryRead { id: 200, ..hundred };
    assert_eq!(adopt("acme", two_hundred).await, 0);
    let known = store
        .stored_repositories("acme", DEPLOY_FILE)
        .await
        .unwrap();
    assert_eq!(known_repository_ids(&known), BTreeSet::from([100]));

    // A repository created after the grant is not the one it was given to:
    // the installed version keeps the grant, a new version does not get it.
    let newer = RepositoryRead {
        id: 300,
        created_at: Some(1_001 + CREATED_AFTER_SLACK_MS),
    };
    assert_eq!(adopt("globex", newer).await, 0);
    assert_eq!(holds(store, &globex).await, (true, false));
    let taken = from_repository("globex", V2, DEPLOY_FILE, Some(300));
    store.put_version(&taken).await.unwrap();
    assert_eq!(holds(store, &taken).await, (false, false));
}

const C_MAIN: &str = "1a2b3c4d5e6f7a8b9c0d1a2b3c4d5e6f7a8b9c0d";
const C_TAG: &str = "9f8e7d6c5b4a39281706f9e8d7c6b5a493827160";

/// A fetch records its ref and commit on the version; a fetch of the same
/// content from the same file replaces them, and one from another file does
/// not. An install keeps what it was given, and no later fetch changes it.
async fn refs(store: &dyn LibraryStore) {
    let file = "github.com/acme/libs//deploy.yaml";
    let at_main = LibraryVersion {
        requested_ref: Some("main".into()),
        ..version("acme", V1, &format!("{file}@{C_MAIN}"))
    };
    let v = store.put_version(&at_main).await.unwrap();
    assert_eq!(v.requested_ref.as_deref(), Some("main"));
    assert_eq!(v.resolved_commit, C_MAIN);

    let mut new = install("acme", &v.content_hash, 10);
    new.requested_ref = v.requested_ref.clone();
    new.resolved_commit = v.resolved_commit.clone();
    let i = store.install(&new, &Replaces::Nothing).await.unwrap();
    assert_eq!(i.requested_ref.as_deref(), Some("main"));
    assert_eq!(i.resolved_commit, C_MAIN);

    // The same content fetched again, as a tag at another commit of the
    // same file: the version says so, and keeps its first source.
    let at_tag = LibraryVersion {
        requested_ref: Some("v1.2.0".into()),
        resolved_commit: C_TAG.into(),
        fetched_by: "user:bob".into(),
        ..version("acme", V1, &format!("{file}@{C_TAG}"))
    };
    let v = store.put_version(&at_tag).await.unwrap();
    assert_eq!(v.requested_ref.as_deref(), Some("v1.2.0"));
    assert_eq!(v.resolved_commit, C_TAG);
    assert_eq!(v.source, format!("{file}@{C_MAIN}"));
    assert_eq!(v.fetched_by, "user:amy");

    // The installation still says what it was installed with.
    for found in [
        store
            .installation("acme", "acme::libs::deploy")
            .await
            .unwrap(),
        store.installation_by_id("acme", &i.id).await.unwrap(),
        store.installations("acme").await.unwrap().pop(),
    ] {
        let found = found.expect("installed");
        assert_eq!(found.requested_ref.as_deref(), Some("main"));
        assert_eq!(found.resolved_commit, C_MAIN);
    }

    // Pinned (no ref), from the same file: the ref goes, the commit is the
    // pinned one.
    let pinned = version("acme", V1, &format!("{file}@{C_TAG}"));
    let v = store.put_version(&pinned).await.unwrap();
    assert_eq!(v.requested_ref, None);
    assert_eq!(v.resolved_commit, C_TAG);

    // The same content from another file leaves the version's ref and
    // commit: they are about its own file.
    let elsewhere = LibraryVersion {
        requested_ref: Some("dev".into()),
        ..version(
            "acme",
            V1,
            &format!("github.com/globex/libs//deploy.yaml@{C_MAIN}"),
        )
    };
    let v = store.put_version(&elsewhere).await.unwrap();
    assert_eq!(v.requested_ref, None);
    assert_eq!(v.resolved_commit, C_TAG);

    // An upgrade records the new version's ref and commit.
    let v2 = store
        .put_version(&LibraryVersion {
            requested_ref: Some("v1.3.0".into()),
            ..version("acme", V2, &format!("{file}@{C_TAG}"))
        })
        .await
        .unwrap();
    let mut up = install("acme", &v2.content_hash, 11);
    up.requested_ref = v2.requested_ref.clone();
    up.resolved_commit = v2.resolved_commit.clone();
    let up = store
        .install(&up, &Replaces::Version(i.content_hash.clone()))
        .await
        .unwrap();
    assert_eq!(up.id, i.id);
    assert_eq!(up.requested_ref.as_deref(), Some("v1.3.0"));
    assert_eq!(up.resolved_commit, C_TAG);
}

/// The same content fetched from the same file at another commit, then
/// installed over itself: the installation moves to that ref and commit, its
/// source pinned there, and keeps its id. What Pipelines compile against
/// names the same commit. The version keeps its first source.
async fn moves(store: &dyn LibraryStore) {
    let file = "github.com/acme/libs//deploy.yaml";
    let v = store
        .put_version(&LibraryVersion {
            requested_ref: Some("v1.1.0".into()),
            ..version("acme", V1, &format!("{file}@{C_MAIN}"))
        })
        .await
        .unwrap();
    let mut new = install("acme", &v.content_hash, 10);
    new.requested_ref = v.requested_ref.clone();
    new.resolved_commit = v.resolved_commit.clone();
    let i = store.install(&new, &Replaces::Nothing).await.unwrap();
    assert_eq!(i.source, format!("{file}@{C_MAIN}"));

    let v = store
        .put_version(&LibraryVersion {
            requested_ref: Some("v1.2.0".into()),
            ..version("acme", V1, &format!("{file}@{C_TAG}"))
        })
        .await
        .unwrap();
    assert_eq!(v.source, format!("{file}@{C_MAIN}"));
    assert_eq!(v.pinned_source(), format!("{file}@{C_TAG}"));
    let mut moved = install("acme", &v.content_hash, 11);
    moved.requested_ref = v.requested_ref.clone();
    moved.resolved_commit = v.resolved_commit.clone();
    let m = store
        .install(&moved, &Replaces::Version(v.content_hash.clone()))
        .await
        .unwrap();
    assert_eq!(m.id, i.id);
    assert_eq!(m.content_hash, i.content_hash);
    assert_eq!(m.requested_ref.as_deref(), Some("v1.2.0"));
    assert_eq!(m.resolved_commit, C_TAG);
    assert_eq!(m.source, format!("{file}@{C_TAG}"));
    assert_eq!(m.installed_at, 11);
    for found in [
        store
            .installation("acme", "acme::libs::deploy")
            .await
            .unwrap(),
        store.installation_by_id("acme", &i.id).await.unwrap(),
        store.installations("acme").await.unwrap().pop(),
    ] {
        assert_eq!(found.as_ref(), Some(&m));
    }
    let compiled = store.installed_for_compile("acme").await.unwrap();
    assert_eq!(compiled["acme::libs::deploy"].content, V1);
    assert_eq!(
        compiled["acme::libs::deploy"].source,
        format!("{file}@{C_TAG}")
    );
}

/// Migration 0095 is expand-only: a server from before it reads trust with
/// forge credentials from `library_trusted_sources` alone. A source trusted
/// only for the build sandbox or the registry credential is not in that
/// table, so such a server never reads it as trust with forge credentials,
/// and a forge-credentials trust is still a row there.
#[tokio::test]
async fn a_source_without_forge_trust_is_absent_from_the_table_old_servers_read() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let t = |source: &str, grant: TrustGrant| TrustedSource {
        repository_id: None,
        org: "acme".into(),
        source: source.into(),
        grant,
        trusted_by: "amy".into(),
        trusted_at: 1,
        step_up_ref: None,
    };
    for (source, grant) in [
        ("github.com/acme/libs//build.yaml", TrustGrant::BuildSandbox),
        (
            "github.com/acme/libs//build.yaml",
            TrustGrant::RegistryCredential,
        ),
        (
            "github.com/acme/libs//clone.yaml",
            TrustGrant::ForgeCredentials,
        ),
    ] {
        db.trust_source(&t(source, grant)).await.unwrap();
    }
    // The query a server from before migration 0095 runs.
    let old: Vec<String> = sqlx::query_scalar(
        "SELECT source FROM library_trusted_sources WHERE org = $1 ORDER BY source",
    )
    .bind("acme")
    .fetch_all(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(old, vec!["github.com/acme/libs//clone.yaml".to_string()]);
    tdb.cleanup().await;
}

/// A first install mints an id, unique across orgs; an upgrade keeps it; a
/// removal and a new install get a new one. A lookup by id finds only the
/// org's own installation.
async fn ids(store: &dyn LibraryStore) {
    let mut minted = std::collections::BTreeSet::new();
    let mut first = Vec::new();
    for org in ["acme", "globex"] {
        let v1 = store
            .put_version(&version(org, V1, "github.com/acme/libs//deploy.yaml@aaaa"))
            .await
            .unwrap();
        let i = store
            .install(&install(org, &v1.content_hash, 1), &Replaces::Nothing)
            .await
            .unwrap();
        assert_eq!(i.id.len(), 10, "{i:?}");
        assert!(
            i.id.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{i:?}"
        );
        assert!(minted.insert(i.id.clone()), "ids are unique: {minted:?}");
        first.push(i);
    }
    let acme = first[0].clone();
    let globex = first[1].clone();
    assert_eq!(
        store.installation_by_id("acme", &acme.id).await.unwrap(),
        Some(acme.clone())
    );
    assert_eq!(
        store.installation_by_id("acme", &globex.id).await.unwrap(),
        None,
        "another org's id is not found"
    );
    assert_eq!(
        store.installation_by_id("globex", &acme.id).await.unwrap(),
        None
    );

    // An upgrade keeps the id.
    let v2 = store
        .put_version(&version(
            "acme",
            V2,
            "github.com/acme/libs//deploy.yaml@bbbb",
        ))
        .await
        .unwrap();
    let up = store
        .install(
            &install("acme", &v2.content_hash, 2),
            &Replaces::Version(acme.content_hash.clone()),
        )
        .await
        .unwrap();
    assert_eq!(up.id, acme.id);
    assert_eq!(
        store.installations("acme").await.unwrap()[0].id,
        acme.id,
        "the list carries the id"
    );

    // Removed, the id names nothing; installed again, it gets a new one.
    store.remove("acme", &acme.id, None).await.unwrap();
    assert_eq!(
        store.installation_by_id("acme", &acme.id).await.unwrap(),
        None
    );
    let again = store
        .install(&install("acme", &v2.content_hash, 3), &Replaces::Nothing)
        .await
        .unwrap();
    assert!(minted.insert(again.id.clone()), "a new id: {minted:?}");
}

async fn trust(store: &dyn LibraryStore) {
    const SRC: &str = "github.com/acme/libs//push.yaml";
    let t = |grant: TrustGrant, by: &str, at: i64| TrustedSource {
        repository_id: None,
        org: "acme".into(),
        source: SRC.into(),
        grant,
        trusted_by: by.into(),
        trusted_at: at,
        step_up_ref: Some("su-1".into()),
    };
    let forge = |by, at| t(TrustGrant::ForgeCredentials, by, at);
    let sandbox = |by, at| t(TrustGrant::BuildSandbox, by, at);
    let registry = |by, at| t(TrustGrant::RegistryCredential, by, at);
    assert!(store.trusted_sources("acme").await.unwrap().is_empty());
    assert_eq!(
        store.trust_source(&forge("amy", 1)).await.unwrap(),
        forge("amy", 1)
    );
    // Trusting again with the same grant keeps the first record.
    assert_eq!(
        store.trust_source(&forge("bob", 2)).await.unwrap(),
        forge("amy", 1)
    );
    assert_eq!(
        store.trusted_sources("acme").await.unwrap(),
        vec![forge("amy", 1)]
    );
    // Another grant for the same source is its own record.
    assert_eq!(
        store.trust_source(&sandbox("bob", 3)).await.unwrap(),
        sandbox("bob", 3)
    );
    assert_eq!(
        store.trust_source(&registry("cat", 4)).await.unwrap(),
        registry("cat", 4)
    );
    assert_eq!(
        store.trust_source(&registry("dan", 5)).await.unwrap(),
        registry("cat", 4)
    );
    assert_eq!(
        store.trusted_sources("acme").await.unwrap(),
        vec![sandbox("bob", 3), forge("amy", 1), registry("cat", 4)]
    );
    assert!(
        store.trusted_sources("globex").await.unwrap().is_empty(),
        "per org"
    );
    // Removing one grant keeps the other.
    assert_eq!(
        store
            .untrust_source("acme", SRC, &[TrustGrant::ForgeCredentials], None)
            .await
            .unwrap(),
        vec![forge("amy", 1)]
    );
    assert_eq!(
        store
            .untrust_source("acme", SRC, &[TrustGrant::ForgeCredentials], None)
            .await
            .unwrap(),
        vec![]
    );
    assert_eq!(
        store.trusted_sources("acme").await.unwrap(),
        vec![sandbox("bob", 3), registry("cat", 4)]
    );
    assert_eq!(
        store
            .untrust_source("acme", SRC, &[TrustGrant::BuildSandbox], None)
            .await
            .unwrap(),
        vec![sandbox("bob", 3)]
    );
    assert_eq!(
        store
            .untrust_source("acme", SRC, &[TrustGrant::RegistryCredential], None)
            .await
            .unwrap(),
        vec![registry("cat", 4)]
    );
    assert!(store.trusted_sources("acme").await.unwrap().is_empty());
}

fn version(org: &str, content: &str, source: &str) -> LibraryVersion {
    LibraryVersion {
        repository_id: None,
        org: org.into(),
        content_hash: content_hash(content),
        content: content.into(),
        source: source.into(),
        name: "acme::libs::deploy".into(),
        fetched_by: "user:amy".into(),
        fetched_at: 1_000,
        requested_ref: None,
        resolved_commit: pinned_commit(source).into(),
    }
}

fn install(org: &str, hash: &str, at: i64) -> NewInstallation {
    NewInstallation {
        org: org.into(),
        name: "acme::libs::deploy".into(),
        content_hash: hash.into(),
        installed_by: "user:amy".into(),
        installed_at: at,
        step_up_ref: Some("su-1".into()),
        requested_ref: None,
        resolved_commit: String::new(),
    }
}

const V1: &str = "kind: library\nsteps: [{id: a, image: busybox}]\n";
const V2: &str = "kind: library\nsteps: [{id: b, image: busybox}]\n";

async fn versions(store: &dyn LibraryStore) {
    let v = version("acme", V1, "github.com/acme/libs//deploy.yaml@aaaa");
    let stored = store.put_version(&v).await.unwrap();
    assert_eq!(stored, v);
    // A second fetch of the same bytes keeps the first record.
    let again = LibraryVersion {
        fetched_by: "user:bob".into(),
        fetched_at: 2_000,
        ..v.clone()
    };
    assert_eq!(store.put_version(&again).await.unwrap(), v);
    // Per org: the same hash in another org is another row.
    assert_eq!(
        store.version("globex", &v.content_hash).await.unwrap(),
        None
    );
    assert_eq!(
        store.version("acme", &v.content_hash).await.unwrap(),
        Some(v)
    );
}

async fn installs(store: &dyn LibraryStore) {
    let v1 = store
        .put_version(&version(
            "acme",
            V1,
            "github.com/acme/libs//deploy.yaml@aaaa",
        ))
        .await
        .unwrap();
    let v2 = store
        .put_version(&version(
            "acme",
            V2,
            "github.com/acme/libs//deploy.yaml@bbbb",
        ))
        .await
        .unwrap();

    // An unfetched version cannot be installed.
    let err = store
        .install(&install("acme", &"f".repeat(64), 1), &Replaces::Nothing)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LibraryStoreError::UnknownVersion(_)),
        "{err:?}"
    );
    // Nor a version of another org.
    let err = store
        .install(&install("globex", &v1.content_hash, 1), &Replaces::Nothing)
        .await
        .unwrap_err();
    assert!(
        matches!(err, LibraryStoreError::UnknownVersion(_)),
        "{err:?}"
    );

    // An upgrade from a version when nothing is installed is a conflict.
    assert_eq!(
        store
            .install(
                &install("acme", &v2.content_hash, 9),
                &Replaces::Version(v1.content_hash.clone())
            )
            .await
            .unwrap_err(),
        LibraryStoreError::Conflict
    );
    assert_eq!(
        store
            .installation("acme", "acme::libs::deploy")
            .await
            .unwrap(),
        None
    );

    let i = store
        .install(&install("acme", &v1.content_hash, 10), &Replaces::Nothing)
        .await
        .unwrap();
    assert_eq!(i.content_hash, v1.content_hash);
    assert_eq!(i.source, v1.source);
    assert_eq!(i.name, "acme::libs::deploy");
    assert_eq!(i.step_up_ref.as_deref(), Some("su-1"));

    // A second first install is a conflict, as is an upgrade from a version
    // that is not the current one.
    assert_eq!(
        store
            .install(&install("acme", &v2.content_hash, 11), &Replaces::Nothing)
            .await
            .unwrap_err(),
        LibraryStoreError::Conflict
    );
    assert_eq!(
        store
            .install(
                &install("acme", &v2.content_hash, 11),
                &Replaces::Version(v2.content_hash.clone())
            )
            .await
            .unwrap_err(),
        LibraryStoreError::Conflict
    );
    // Neither conflict changed what is installed.
    assert_eq!(
        store
            .installation("acme", "acme::libs::deploy")
            .await
            .unwrap(),
        Some(i.clone())
    );
    let up = store
        .install(
            &install("acme", &v2.content_hash, 12),
            &Replaces::Version(v1.content_hash.clone()),
        )
        .await
        .unwrap();
    assert_eq!(up.content_hash, v2.content_hash);
    assert_eq!(up.installed_at, 12);

    let compiled = store.installed_for_compile("acme").await.unwrap();
    assert_eq!(compiled.len(), 1);
    assert_eq!(compiled["acme::libs::deploy"].content, V2);
    assert_eq!(compiled["acme::libs::deploy"].source, v2.source);
    assert!(store
        .installed_for_compile("globex")
        .await
        .unwrap()
        .is_empty());

    assert_eq!(store.installations("acme").await.unwrap(), vec![up.clone()]);
    assert_eq!(
        store.remove("acme", &up.id, None).await.unwrap(),
        Some(up.clone())
    );
    assert_eq!(store.remove("acme", &up.id, None).await.unwrap(), None);
    assert!(store.installations("acme").await.unwrap().is_empty());
    // The version stays, so Runs that used it still show what they ran.
    assert!(store
        .version("acme", &v1.content_hash)
        .await
        .unwrap()
        .is_some());
}

async fn yanks(store: &dyn LibraryStore) {
    let v1 = store.put_version(&version("acme", V1, "s1")).await.unwrap();
    store
        .put_version(&version("globex", V1, "s1"))
        .await
        .unwrap();
    let y = LibraryYank {
        org: "acme".into(),
        content_hash: v1.content_hash.clone(),
        reason: "pins a vulnerable image".into(),
        yanked_by: "user:amy".into(),
        yanked_at: 5,
    };
    assert_eq!(store.yank(&y, None).await.unwrap(), y);
    // A second yank keeps the first.
    let later = LibraryYank {
        reason: "other".into(),
        yanked_at: 6,
        ..y.clone()
    };
    assert_eq!(store.yank(&later, None).await.unwrap(), y);
    // A version this org never fetched cannot be yanked.
    let err = store
        .yank(
            &LibraryYank {
                content_hash: "e".repeat(64),
                ..y.clone()
            },
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, LibraryStoreError::UnknownVersion(_)),
        "{err:?}"
    );

    let hashes = vec![v1.content_hash.clone(), "d".repeat(64)];
    assert_eq!(
        store.yanked("acme", &hashes).await.unwrap(),
        vec![y.clone()]
    );
    // A yank applies to one org.
    assert!(store.yanked("globex", &hashes).await.unwrap().is_empty());
    assert!(store.yanked("acme", &[]).await.unwrap().is_empty());
    assert_eq!(store.yanks("acme").await.unwrap(), vec![y.clone()]);

    assert_eq!(
        store.unyank("acme", &v1.content_hash).await.unwrap(),
        Some(y)
    );
    assert_eq!(store.unyank("acme", &v1.content_hash).await.unwrap(), None);
    assert!(store.yanked("acme", &hashes).await.unwrap().is_empty());
}

async fn prune_never_installed(store: &dyn LibraryStore) {
    let content = |n: u32| format!("kind: library\nsteps: [{{id: s{n}, image: busybox}}]\n");
    let mut hashes = Vec::new();
    for n in 1..=5 {
        let mut v = version(
            "acme",
            &content(n),
            "github.com/acme/libs//deploy.yaml@aaaa",
        );
        v.fetched_at = i64::from(n);
        hashes.push(store.put_version(&v).await.unwrap().content_hash);
    }
    let other = store
        .put_version(&version(
            "globex",
            &content(1),
            "github.com/globex/libs//x.yaml@aaaa",
        ))
        .await
        .unwrap();
    // 1: installed once, then removed. 2: yanked. 3: just fetched again.
    let first = store
        .install(&install("acme", &hashes[0], 10), &Replaces::Nothing)
        .await
        .unwrap();
    store.remove("acme", &first.id, None).await.unwrap();
    store
        .yank(
            &LibraryYank {
                org: "acme".into(),
                content_hash: hashes[1].clone(),
                reason: "r".into(),
                yanked_by: "amy".into(),
                yanked_at: 11,
            },
            None,
        )
        .await
        .unwrap();

    // Never installed and not yanked: 3, 4, 5. Keep the newest one besides
    // 3, which is 5; 4 goes.
    assert_eq!(
        store
            .prune_never_installed("acme", 1, &hashes[2])
            .await
            .unwrap(),
        1
    );
    let mut left = Vec::new();
    for (n, h) in hashes.iter().enumerate() {
        if store.version("acme", h).await.unwrap().is_some() {
            left.push(n + 1);
        }
    }
    assert_eq!(left, vec![1, 2, 3, 5]);
    assert!(store
        .version("globex", &other.content_hash)
        .await
        .unwrap()
        .is_some());
    // An installed version is never pruned, even with nothing kept.
    store
        .install(&install("acme", &hashes[4], 12), &Replaces::Nothing)
        .await
        .unwrap();
    assert_eq!(
        store
            .prune_never_installed("acme", 0, &"0".repeat(64))
            .await
            .unwrap(),
        1
    );
    assert!(store.version("acme", &hashes[2]).await.unwrap().is_none());
    assert!(store.version("acme", &hashes[4]).await.unwrap().is_some());
}

/// git-bug 9c54b46: `install_carrying` installs only when the org trusts
/// the version's source (without its commit) with exactly the grants it
/// names, and otherwise refuses with the grants the source holds and
/// writes nothing. Another source's grants and another org's do not count.
async fn install_carrying(store: &dyn LibraryStore) {
    let v1 = version("acme", V1, "github.com/acme/libs//deploy.yaml@aaaa");
    let v2 = version("acme", V2, "github.com/acme/libs//deploy.yaml@bbbb");
    store.put_version(&v1).await.unwrap();
    store.put_version(&v2).await.unwrap();
    let none = BTreeSet::new();
    let forge = BTreeSet::from([TrustGrant::ForgeCredentials]);
    let trust = |org: &str, source: &str, grant: TrustGrant| TrustedSource {
        repository_id: None,
        org: org.into(),
        source: source.into(),
        grant,
        trusted_by: "user:amy".into(),
        trusted_at: 1,
        step_up_ref: None,
    };
    // Grants elsewhere: another source in acme, the same source in globex.
    store
        .trust_source(&trust(
            "acme",
            "github.com/acme/libs//other.yaml",
            TrustGrant::BuildSandbox,
        ))
        .await
        .unwrap();
    store
        .trust_source(&trust(
            "globex",
            "github.com/acme/libs//deploy.yaml",
            TrustGrant::ForgeCredentials,
        ))
        .await
        .unwrap();

    // The source holds no grant: naming one is refused, naming none installs.
    let err = store
        .install_carrying(
            &install("acme", &v1.content_hash, 1),
            &Replaces::Nothing,
            &forge,
        )
        .await
        .unwrap_err();
    assert_eq!(err, LibraryStoreError::CarriedGrants(BTreeSet::new()));
    assert!(store
        .installation("acme", "acme::libs::deploy")
        .await
        .unwrap()
        .is_none());
    store
        .install_carrying(
            &install("acme", &v1.content_hash, 2),
            &Replaces::Nothing,
            &none,
        )
        .await
        .unwrap();

    // The source gains grants: an upgrade naming fewer is refused with
    // what it holds, and the installed version stays.
    for grant in [TrustGrant::ForgeCredentials, TrustGrant::RegistryCredential] {
        store
            .trust_source(&trust("acme", "github.com/acme/libs//deploy.yaml", grant))
            .await
            .unwrap();
    }
    let held = BTreeSet::from([TrustGrant::ForgeCredentials, TrustGrant::RegistryCredential]);
    let upgrade = Replaces::Version(v1.content_hash.clone());
    for carry in [&none, &forge] {
        let err = store
            .install_carrying(&install("acme", &v2.content_hash, 3), &upgrade, carry)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            LibraryStoreError::CarriedGrants(held.clone()),
            "{carry:?}"
        );
        assert_eq!(
            store
                .installation("acme", "acme::libs::deploy")
                .await
                .unwrap()
                .unwrap()
                .content_hash,
            v1.content_hash,
            "{carry:?}"
        );
    }
    let up = store
        .install_carrying(&install("acme", &v2.content_hash, 4), &upgrade, &held)
        .await
        .unwrap();
    assert_eq!(up.content_hash, v2.content_hash);

    // An unknown version is that, whatever the grants.
    let err = store
        .install_carrying(
            &install("acme", &"f".repeat(64), 5),
            &Replaces::Nothing,
            &none,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, LibraryStoreError::UnknownVersion(_)),
        "{err:?}"
    );
}

/// What an install gives (ADR 0099) is stored with the installation: the
/// grants and choices are there after it, and none is after an install the
/// store refuses, here because a grant the admin carried was taken back
/// after the fetch. A choice that moved after the fetch refuses it too.
/// Kills: an install that writes back an identity another admin cleared.
async fn install_giving(store: &dyn LibraryStore) {
    let file = "github.com/acme/libs//deploy.yaml";
    let v1 = version("acme", V1, &format!("{file}@aaaa"));
    let v2 = version("acme", V2, &format!("{file}@bbbb"));
    store.put_version(&v1).await.unwrap();
    store.put_version(&v2).await.unwrap();
    let gives = |identity: Option<&str>| InstallGives {
        allow: BTreeSet::from([TrustGrant::RegistryCredential]),
        cloud_identities: BTreeMap::from([("registry".to_string(), identity.map(str::to_string))]),
        shown_cloud_identities: BTreeMap::new(),
    };
    let grants = || async {
        store
            .trusted_sources("acme")
            .await
            .unwrap()
            .into_iter()
            .map(|t| (t.source, t.grant, t.trusted_by))
            .collect::<Vec<_>>()
    };

    // The admin carried the sandbox grant, which the source lost since.
    let sandbox = BTreeSet::from([TrustGrant::BuildSandbox]);
    let new = install("acme", &v1.content_hash, 1);
    let err = store
        .install_giving(&new, &Replaces::Nothing, &sandbox, &gives(Some("ecr-push")))
        .await
        .unwrap_err();
    assert_eq!(err, LibraryStoreError::CarriedGrants(BTreeSet::new()));
    assert!(grants().await.is_empty());
    assert!(store
        .identity_choices("acme", file)
        .await
        .unwrap()
        .is_empty());

    let none = BTreeSet::new();
    store
        .install_giving(&new, &Replaces::Nothing, &none, &gives(Some("ecr-push")))
        .await
        .unwrap();
    assert_eq!(
        grants().await,
        vec![(
            file.to_string(),
            TrustGrant::RegistryCredential,
            new.installed_by.clone()
        )]
    );
    let chosen = store.identity_choices("acme", file).await.unwrap();
    assert_eq!(chosen["registry"].identity, "ecr-push");
    assert_eq!(chosen["registry"].chosen_by, new.installed_by);
    assert_eq!(chosen["registry"].chosen_at, 1);

    // An upgrade that names none for the entry takes the choice back, once it
    // says which choice it was shown.
    let held = &BTreeSet::from([TrustGrant::RegistryCredential]);
    let upgrade = |shown: Option<&str>| {
        let new = install("acme", &v2.content_hash, 2);
        let replaces = Replaces::Version(v1.content_hash.clone());
        let gives = InstallGives {
            allow: BTreeSet::new(),
            shown_cloud_identities: shown
                .map(|identity| ("registry".to_string(), identity.to_string()))
                .into_iter()
                .collect(),
            ..gives(None)
        };
        async move { store.install_giving(&new, &replaces, held, &gives).await }
    };
    for shown in [None, Some("other")] {
        assert_eq!(
            upgrade(shown).await.unwrap_err(),
            LibraryStoreError::IdentityChoiceMoved {
                request: "registry".into(),
                now: Some("ecr-push".into()),
            }
        );
    }
    let chosen = store.identity_choices("acme", file).await.unwrap();
    assert_eq!(chosen["registry"].identity, "ecr-push");
    upgrade(Some("ecr-push")).await.unwrap();
    assert!(store
        .identity_choices("acme", file)
        .await
        .unwrap()
        .is_empty());
}

/// A choice reaches the entry it was made for, in every installation of the
/// file, and nothing else: not a renamed entry, not the same entry of the
/// same path in another repository, not another org.
async fn identity_choices(store: &dyn LibraryStore) {
    let file = "github.com/acme/libs//deploy.yaml";
    let v1 = version("acme", V1, &format!("{file}@aaaa"));
    let fork = version("acme", V2, "github.com/mallory/libs//deploy.yaml@aaaa");
    for (v, name) in [
        (&v1, "acme::libs::deploy"),
        (&fork, "mallory::libs::deploy"),
    ] {
        store.put_version(v).await.unwrap();
        let mut new = install("acme", &v.content_hash, 1);
        new.name = name.into();
        store.install(&new, &Replaces::Nothing).await.unwrap();
    }
    let choice = |identity: &str, at: i64| LibraryIdentityChoice {
        repository_id: None,
        org: "acme".into(),
        source: file.into(),
        request: "registry".into(),
        identity: identity.into(),
        chosen_by: "user:amy".into(),
        chosen_at: at,
        step_up_ref: None,
    };
    store.choose_identity(&choice("ecr-push", 5)).await.unwrap();

    let chosen = |of: &'static str| async move {
        let installed = store.installed_for_compile("acme").await.unwrap();
        installed[of].cloud_identities.clone()
    };
    assert_eq!(
        chosen("acme::libs::deploy").await,
        BTreeMap::from([("registry".to_string(), "ecr-push".to_string())])
    );
    assert!(chosen("mallory::libs::deploy").await.is_empty());
    assert!(store
        .identity_choices("globex", file)
        .await
        .unwrap()
        .is_empty());
    // The repository compares ignoring case, as a grant's does.
    let recased = store
        .identity_choices("acme", "github.com/Acme/Libs//deploy.yaml")
        .await
        .unwrap();
    assert_eq!(recased["registry"].identity, "ecr-push");
    assert!(!recased.contains_key("image-registry"));

    // The same choice again keeps its record; another one replaces it.
    let again = store.choose_identity(&choice("ecr-push", 6)).await.unwrap();
    assert_eq!(again.chosen_at, 5);
    let other = store
        .choose_identity(&choice("ghcr-push", 7))
        .await
        .unwrap();
    assert_eq!((other.identity.as_str(), other.chosen_at), ("ghcr-push", 7));

    // Another entry's name clears nothing.
    let cleared = store
        .clear_identity("acme", file, "image-registry")
        .await
        .unwrap();
    assert!(cleared.is_none());
    let cleared = store
        .clear_identity("acme", file, "registry")
        .await
        .unwrap();
    assert_eq!(cleared.expect("cleared").identity, "ghcr-push");
    assert!(chosen("acme::libs::deploy").await.is_empty());
}

/// git-bug 9c54b46, the race: a trust grant made while an install carrying
/// the source's grants is in its transaction waits for that transaction,
/// so the install never commits a version the grant reaches unacknowledged.
/// The install's lock is held here by a transaction that takes the same
/// advisory lock the store takes.
#[tokio::test]
async fn a_trust_grant_waits_for_an_install_holding_the_sources_trust_lock() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let source = "github.com/acme/libs//deploy.yaml";
    let mut held = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("scarab library trust\nacme\n{source}"))
        .execute(&mut *held)
        .await
        .unwrap();
    let grant = TrustedSource {
        repository_id: None,
        org: "acme".into(),
        source: source.into(),
        grant: TrustGrant::BuildSandbox,
        trusted_by: "user:bob".into(),
        trusted_at: 1,
        step_up_ref: None,
    };
    let writer = {
        let db = PostgresDb::with_pool(tdb.pool.clone());
        tokio::spawn(async move { db.trust_source(&grant).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!writer.is_finished(), "the grant did not wait for the lock");
    assert!(db.trusted_sources("acme").await.unwrap().is_empty());
    held.commit().await.unwrap();
    writer.await.unwrap().unwrap();
    assert_eq!(db.trusted_sources("acme").await.unwrap().len(), 1);
    tdb.cleanup().await;
}

/// Take `org`'s trust lock on `key` in a transaction of its own, as the
/// store does, and hold it until the transaction ends.
async fn hold_trust_lock(
    pool: &sqlx::PgPool,
    org: &str,
    key: &str,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut held = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("scarab library trust\n{org}\n{key}"))
        .execute(&mut *held)
        .await
        .unwrap();
    held
}

/// git-bug 9c54b46 (RT-R2-T3), the store's side: an install carrying a
/// source's grants takes the source's trust lock itself, keyed on the source
/// without its `@commit` (the key a trust grant locks), and an untrust takes
/// it too. Each waits while another transaction holds it. Without the lock
/// in the install, a trust committed between its grant read and its commit
/// would be installed unacknowledged.
#[tokio::test]
async fn an_install_and_an_untrust_wait_for_the_sources_trust_lock() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let key = "github.com/acme/libs//deploy.yaml";
    let v1 = version("acme", V1, &format!("{key}@aaaa"));
    db.put_version(&v1).await.unwrap();

    // The install.
    let held = hold_trust_lock(&tdb.pool, "acme", key).await;
    let installer = {
        let db = PostgresDb::with_pool(tdb.pool.clone());
        let new = install("acme", &v1.content_hash, 1);
        tokio::spawn(async move {
            db.install_carrying(&new, &Replaces::Nothing, &BTreeSet::new())
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !installer.is_finished(),
        "the install did not wait for the source's trust lock"
    );
    assert!(db
        .installation("acme", "acme::libs::deploy")
        .await
        .unwrap()
        .is_none());
    held.commit().await.unwrap();
    installer.await.unwrap().unwrap();

    // The untrust.
    db.trust_source(&TrustedSource {
        repository_id: None,
        org: "acme".into(),
        source: key.into(),
        grant: TrustGrant::BuildSandbox,
        trusted_by: "user:bob".into(),
        trusted_at: 1,
        step_up_ref: None,
    })
    .await
    .unwrap();
    let held = hold_trust_lock(&tdb.pool, "acme", key).await;
    let untruster = {
        let db = PostgresDb::with_pool(tdb.pool.clone());
        tokio::spawn(async move {
            db.untrust_source("acme", key, &[TrustGrant::BuildSandbox], None)
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !untruster.is_finished(),
        "the untrust did not wait for the source's trust lock"
    );
    assert_eq!(db.trusted_sources("acme").await.unwrap().len(), 1);
    held.commit().await.unwrap();
    assert_eq!(untruster.await.unwrap().unwrap().len(), 1);
    assert!(db.trusted_sources("acme").await.unwrap().is_empty());
    tdb.cleanup().await;
}

/// An install that gives a grant while a fetch records the repository's id
/// on its version waits for the fetch, and stores the grant with that id.
/// Kills: an id read without the row lock, which stores the grant with none:
/// the version just installed would not have it.
#[tokio::test]
async fn an_install_gives_to_the_repository_a_fetch_is_recording() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let v = from_repository("acme", V1, DEPLOY_FILE, None);
    db.put_version(&v).await.unwrap();
    let mut fetch = tdb.pool.begin().await.unwrap();
    sqlx::query("UPDATE library_versions SET repository_id = 100")
        .execute(&mut *fetch)
        .await
        .unwrap();
    let installer = {
        let db = PostgresDb::with_pool(tdb.pool.clone());
        let new = install("acme", &v.content_hash, 1);
        let gives = InstallGives {
            allow: BTreeSet::from([TrustGrant::BuildSandbox]),
            ..Default::default()
        };
        tokio::spawn(async move {
            db.install_giving(&new, &Replaces::Nothing, &BTreeSet::new(), &gives)
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!installer.is_finished(), "the install did not wait");
    fetch.commit().await.unwrap();
    installer.await.unwrap().unwrap();
    assert_eq!(holds(&db, &v).await, (true, false));
    tdb.cleanup().await;
}

/// A grant given by hand while a fetch records the repository's id waits for
/// it, and has that id. The fetch is a transaction that takes the lock the
/// store's adoption takes.
/// Kills: the id read before the write, in another transaction: the grant is
/// stored with none and the version just given it does not have it.
#[tokio::test]
async fn a_grant_given_by_hand_gets_the_id_a_fetch_is_recording() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let v = from_repository("acme", V1, DEPLOY_FILE, None);
    db.put_version(&v).await.unwrap();
    let mut fetch = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("scarab library repository\nacme\ngithub.com/acme/libs/")
        .execute(&mut *fetch)
        .await
        .unwrap();
    sqlx::query("UPDATE library_versions SET repository_id = 100")
        .execute(&mut *fetch)
        .await
        .unwrap();
    let hand = {
        let db = PostgresDb::with_pool(tdb.pool.clone());
        tokio::spawn(async move {
            let given = sandbox("acme", DEPLOY_FILE, None, 1);
            db.trust_source(&given).await?;
            db.choose_identity(&registry_choice("acme", None, 1)).await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!hand.is_finished(), "the grant did not wait");
    fetch.commit().await.unwrap();
    hand.await.unwrap().unwrap();
    assert_eq!(holds(&db, &v).await, (true, true));
    tdb.cleanup().await;
}

/// A fetch of a version with no id waits for the install of it in flight,
/// and then records none: the version is installed. The install is a
/// transaction that locks the version's row, as the store's does.
/// Kills: the installation looked for in the statement that waits, which
/// reads what was committed before the wait and takes the version from the
/// grants the install gave.
#[tokio::test]
async fn a_fetch_records_no_id_on_a_version_an_install_in_flight_installs() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let v = from_repository("acme", V1, DEPLOY_FILE, None);
    db.put_version(&v).await.unwrap();
    db.trust_source(&sandbox("acme", DEPLOY_FILE, None, 1))
        .await
        .unwrap();
    let mut installing = tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM library_versions FOR NO KEY UPDATE")
        .execute(&mut *installing)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO library_installations (org, name, content_hash, installed_by, installed_at) \
         VALUES ('acme', 'acme::libs::deploy', $1, 'user:amy', 1)",
    )
    .bind(&v.content_hash)
    .execute(&mut *installing)
    .await
    .unwrap();
    let fetch = {
        let db = PostgresDb::with_pool(tdb.pool.clone());
        let fetched = from_repository("acme", V1, DEPLOY_FILE, Some(200));
        tokio::spawn(async move { db.put_version(&fetched).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!fetch.is_finished(), "the fetch did not wait");
    installing.commit().await.unwrap();
    let stored = fetch.await.unwrap().unwrap();
    assert_eq!(stored.repository_id, None);
    assert_eq!(holds(&db, &v).await, (true, false));
    tdb.cleanup().await;
}
