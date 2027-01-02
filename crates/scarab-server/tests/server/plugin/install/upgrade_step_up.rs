//! Upgrades on the installed image against a server that enforces step-up
//! (flow audit B14): one that needs no passkey is written only over the
//! image and manifest it was judged against, one to the version installed
//! changes nothing but its recorded source, and recording a source in
//! another repository or file asks for a passkey, a narrower manifest's
//! included. Another commit of the recorded file asks for nothing.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_db_postgres::PostgresDb;
use scarab_identity::{Role, Scope};
use scarab_plugin::{InstallationState, PluginInstallation, PluginStore, RuntimeStatus};
use scarab_server::test_support::{manifest_sha256, StaticFetcher, ARGOCD_MANIFEST};

use crate::common::migrated_db;
use crate::plugin::install::upgrade::argocd_manifest_with;
use crate::step_up_harness::*;

const REPO: &str = "ghcr.io/thulasi-ram/scarab-plugin-argocd";
const URI: &str = "/v1/orgs/acme/plugins/argocd/upgrade";

fn digest(c: char) -> String {
    format!("{REPO}@sha256:{}", c.to_string().repeat(64))
}

/// The Argo CD manifest at `commit` (40 hex) of this repository.
fn argocd_at(commit: char) -> String {
    format!(
        "github.com/thulasi-ram/scarab-ci//crates/scarab-plugin-argocd/manifest.json@{}",
        commit.to_string().repeat(40)
    )
}

/// The Argo CD manifest at `commit` of another repository and file.
fn elsewhere(commit: char) -> String {
    format!(
        "github.com/thulasi-ram/scarab-plugins//argocd/manifest.json@{}",
        commit.to_string().repeat(40)
    )
}

/// The Argo CD installation at digest `a`, read from commit `e`, approved
/// by bob and running; a harness that reads the installed manifest at `e`
/// and at `f` and `d`, and a narrower one (the version rule removed) at `c`,
/// of this repository and of [`elsewhere`]; amy signed in with a passkey
/// and no window open.
struct World {
    tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    h: Harness,
    s: Sess,
    soft: scarab_webauthn::soft::SoftPasskey,
    installed: PluginInstallation,
    narrower: String,
}

impl World {
    async fn new() -> Option<Self> {
        let tdb = migrated_db().await?;
        let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
        pg.migrate().await.unwrap();
        let installed = PluginInstallation {
            id: "0000000001".into(),
            org: "acme".into(),
            name: "argocd".into(),
            plugin: "argocd".into(),
            image: digest('a'),
            manifest: serde_json::from_str(ARGOCD_MANIFEST).unwrap(),
            manifest_sha256: manifest_sha256(ARGOCD_MANIFEST),
            source: Some(argocd_at('e')),
            source_connection: None,
            config: Default::default(),
            state: InstallationState::Enabled,
            state_version: 0,
            runtime_status: RuntimeStatus::Pending,
            runtime_message: String::new(),
            probe_passed_at: None,
            approved_by: "bob".into(),
            approved_at: 1_000,
            killed_by: None,
            killed_at: None,
            storage: None,
        };
        pg.install(&installed).await.unwrap();
        pg.set_runtime_status(
            &installed.id,
            InstallationState::Enabled,
            0,
            RuntimeStatus::Running,
            "",
            Some(2_000),
        )
        .await
        .unwrap();
        let narrower = argocd_manifest_with(|m| {
            m["connections"][0]["read_rules"]
                .as_array_mut()
                .unwrap()
                .retain(|r| r["path"] != "/api/version")
        });
        let fetcher = Arc::new(StaticFetcher::new());
        for commit in ['e', 'f', 'd'] {
            fetcher.serve(&argocd_at(commit), ARGOCD_MANIFEST);
            fetcher.serve(&elsewhere(commit), ARGOCD_MANIFEST);
        }
        fetcher.serve(&argocd_at('c'), &narrower);
        fetcher.serve(&elsewhere('c'), &narrower);
        let (plugins, f) = (pg.clone(), fetcher.clone());
        let h = harness_with(move |st| {
            st.with_plugins(
                plugins,
                scarab_server::plugin::policy::PluginPolicy {
                    enabled: true,
                    namespace: "scarab-plugins".into(),
                    dev_allow_tag: false,
                    trusted_publishers: Vec::new(),
                },
            )
            .with_library_fetcher(f)
        });
        h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
        let s = h.browser_session(owner("amy")).await;
        let mut soft = passkey();
        h.enroll(&s, &mut soft, "Laptop").await;
        Some(Self {
            tdb,
            pg,
            h,
            s,
            soft,
            installed,
            narrower,
        })
    }

    /// The upgrade body for the manifest file `manifest` read at `commit`,
    /// on `image`, judged against the installed manifest.
    fn body(&self, commit: char, manifest: &str, image: String) -> Value {
        self.body_at(&argocd_at(commit), manifest, image)
    }

    /// [`World::body`] for the file at `source`.
    fn body_at(&self, source: &str, manifest: &str, image: String) -> Value {
        json!({
            "image": image,
            "source": source,
            "manifest_sha256": manifest_sha256(manifest),
            "expected_current_sha256": self.installed.manifest_sha256,
        })
    }

    async fn upgrade(&self, body: Value) -> (StatusCode, Value) {
        self.h.cookie("POST", URI, Some(body), &self.s).await
    }

    async fn stored(&self) -> PluginInstallation {
        self.pg
            .installation("acme", "argocd")
            .await
            .unwrap()
            .unwrap()
    }
}

/// An upgrade that needs no passkey, judged on image `a`, waits for the
/// installation's lock while another upgrade moves it to image `b` with the
/// same manifest. Written over the manifest hash alone it put image `a`
/// back with no passkey; written over the image too it is 409, and image
/// `b` stays. The test holds the lock and moves the image behind the API's
/// back, as that upgrade would.
#[tokio::test]
async fn an_upgrade_with_no_passkey_that_loses_a_race_is_409_and_keeps_the_newer_image() {
    let Some(w) = World::new().await else {
        return;
    };
    let mut holder = w.tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM plugin_installations WHERE id = '0000000001' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let upgrade = w.upgrade(w.body('c', &w.narrower, digest('a')));
    let race = async {
        // Until the upgrade waits for the lock: it has read the
        // installation and judged the upgrade by then.
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&w.tdb.pool)
            .await
            .unwrap();
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        sqlx::query("UPDATE plugin_installations SET image = $1 WHERE id = '0000000001'")
            .bind(digest('b'))
            .execute(&mut *holder)
            .await
            .unwrap();
        holder.commit().await.unwrap();
    };
    let ((st, b), ()) = tokio::join!(upgrade, race);
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("nothing was saved"), "{b}");
    let now = w.stored().await;
    assert_eq!(now.image, digest('b'));
    assert_eq!(now.manifest_sha256, w.installed.manifest_sha256);
    assert!(w
        .pg
        .installation_versions(&w.installed.id)
        .await
        .unwrap()
        .is_empty());
    w.tdb.cleanup().await;
}

/// An upgrade to the image and manifest installed, from the source they
/// were read from, needs no passkey and changes nothing: who approved the
/// installation stays, no version is recorded, and the running plugin is
/// not restarted. Sent again, the same.
#[tokio::test]
async fn an_upgrade_to_the_installed_version_changes_nothing() {
    let Some(w) = World::new().await else {
        return;
    };
    let before = w.stored().await;
    for _ in 0..2 {
        let (st, b) = w.upgrade(w.body('e', ARGOCD_MANIFEST, digest('a'))).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(b["approved_by"], json!("bob"), "{b}");
        assert_eq!(w.stored().await, before);
    }
    assert_eq!(before.runtime_status, RuntimeStatus::Running);
    assert!(w
        .pg
        .installation_versions(&w.installed.id)
        .await
        .unwrap()
        .is_empty());
    w.tdb.cleanup().await;
}

/// An upgrade to the image and manifest installed, read from another
/// repository and file, replaces nothing but would record another source:
/// the
/// installation's page says where it was read, and the next upgrade review
/// starts from it. The review says it needs a passkey, and the upgrade asks
/// for one (action), naming the source and
/// the one it replaces; refused, nothing is written. A confirmation for one
/// source does not stand for another. Confirmed, the source is recorded,
/// and who approved the installation, its versions and its running plugin
/// stay.
#[tokio::test]
async fn an_upgrade_to_the_installed_version_from_another_source_needs_a_passkey() {
    let Some(mut w) = World::new().await else {
        return;
    };
    let before = w.stored().await;
    // The review says so first: the installed manifest, elsewhere.
    let (st, review) =
        w.h.cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade-fetch",
            Some(json!({ "source": elsewhere('f') })),
            &w.s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{review}");
    assert_eq!(review["needs_step_up"], json!(true), "{review}");
    assert_eq!(
        review["step_up_reasons"],
        json!([
            format!("manifest_source = {}", elsewhere('f')),
            format!("was manifest_source = {}", argocd_at('e')),
        ]),
        "{review}"
    );
    let to_f = w.body_at(&elsewhere('f'), ARGOCD_MANIFEST, digest('a'));
    let (st, b) = w.upgrade(to_f.clone()).await;
    assert_step_up(st, &b, "action");
    assert_eq!(b["op"], "plugin.upgrade", "{b}");
    assert_eq!(
        b["summary"]["changes"],
        json!([
            format!("manifest_source = {}", elsewhere('f')),
            format!("was manifest_source = {}", argocd_at('e')),
        ]),
        "{b}"
    );
    assert_eq!(w.stored().await, before);

    let (st, conf) = w.h.answer(&w.s, &mut w.soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = w
        .upgrade(w.body_at(&elsewhere('d'), ARGOCD_MANIFEST, digest('a')))
        .await;
    assert_step_up(st, &b, "action");
    assert_eq!(w.stored().await, before);

    let (st, b) = w.upgrade(to_f).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["approved_by"], json!("bob"), "{b}");
    let now = w.stored().await;
    assert_eq!(now.source, Some(elsewhere('f')));
    assert_eq!(
        PluginInstallation {
            source: before.source.clone(),
            ..now
        },
        before
    );
    assert!(w
        .pg
        .installation_versions(&w.installed.id)
        .await
        .unwrap()
        .is_empty());
    w.tdb.cleanup().await;
}

/// A narrower manifest on the installed image, read from another
/// repository and file, replaces the manifest and records that source.
/// Recording a source from elsewhere asks for a passkey on every upgrade
/// path (flow audit B14), this one included: the review says so, and the
/// upgrade asks, naming the source and the one it replaces, and writes
/// nothing until it is confirmed. Confirmed, the narrower manifest and its
/// source are recorded, with the confirmation on the replaced version.
/// Kills: the narrower-manifest exemption writing `source` unasked.
#[tokio::test]
async fn a_narrower_manifest_from_another_repository_needs_a_passkey() {
    let Some(mut w) = World::new().await else {
        return;
    };
    let before = w.stored().await;
    let source_lines = json!([
        format!("manifest_source = {}", elsewhere('c')),
        format!("was manifest_source = {}", argocd_at('e')),
    ]);
    let (st, review) =
        w.h.cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade-fetch",
            Some(json!({ "source": elsewhere('c') })),
            &w.s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{review}");
    assert_eq!(review["needs_step_up"], json!(true), "{review}");
    assert_eq!(review["step_up_reasons"], source_lines, "{review}");

    let body = w.body_at(&elsewhere('c'), &w.narrower, digest('a'));
    let (st, b) = w.upgrade(body.clone()).await;
    assert_step_up(st, &b, "action");
    assert_eq!(b["summary"]["changes"], source_lines, "{b}");
    assert_eq!(w.stored().await, before);

    let (st, conf) = w.h.answer(&w.s, &mut w.soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = w.upgrade(body).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let now = w.stored().await;
    assert_eq!(now.source, Some(elsewhere('c')));
    assert_eq!(now.manifest_sha256, manifest_sha256(&w.narrower));
    assert_eq!(now.image, digest('a'));
    let history = w.pg.installation_versions(&w.installed.id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].step_up_ref.is_some(), "{history:?}");
    w.tdb.cleanup().await;
}

/// A narrower manifest on the installed image, read from the recorded file
/// at a newer commit through the recorded connection (none), asks for
/// nothing: the commit is not where a manifest comes from. The review says
/// so, the upgrade needs no passkey, and the newer commit is recorded.
/// Kills: comparing the whole source, commit included.
#[tokio::test]
async fn a_narrower_manifest_from_a_newer_commit_of_the_recorded_file_needs_no_passkey() {
    let Some(w) = World::new().await else {
        return;
    };
    let (st, review) =
        w.h.cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade-fetch",
            Some(json!({ "commit": "c".repeat(40) })),
            &w.s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{review}");
    assert_eq!(review["needs_step_up"], json!(false), "{review}");
    assert_eq!(review["step_up_reasons"], json!([]), "{review}");

    let (st, b) = w.upgrade(w.body('c', &w.narrower, digest('a'))).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let now = w.stored().await;
    assert_eq!(now.source, Some(argocd_at('c')));
    assert_eq!(now.manifest_sha256, manifest_sha256(&w.narrower));
    let history = w.pg.installation_versions(&w.installed.id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].step_up_ref, None);
    w.tdb.cleanup().await;
}
