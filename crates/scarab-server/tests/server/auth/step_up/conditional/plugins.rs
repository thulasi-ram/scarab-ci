//! Plugin storage (ADR-0074 §7) and Plugin upgrades (ADR-0072 §10): when
//! each needs a step-up.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_webauthn::soft::SoftPasskey;

use crate::step_up_harness::*;

use super::{assert_ok, signed_in_admin};

// ---------------------------------------------------------------------------
// Plugin storage (ADR-0074 §7)
// ---------------------------------------------------------------------------

pub(super) fn plugin_installation() -> scarab_plugin::PluginInstallation {
    scarab_plugin::PluginInstallation {
        id: "0000000001".into(),
        org: "acme".into(),
        name: "argocd".into(),
        plugin: "argocd".into(),
        image: format!("ghcr.io/acme/argocd@sha256:{}", "a".repeat(64)),
        manifest: scarab_plugin::PluginManifest {
            plugin: "argocd".into(),
            image: None,
            capabilities: vec![scarab_plugin::PluginCapability::UseConnection],
            connections: vec![scarab_plugin::ConnectionSlot {
                name: "argocd".into(),
                auth_schemes: vec!["bearer".into()],
                read_rules: vec![scarab_plugin::RequestRule {
                    method: "GET".into(),
                    path: "/api/version".into(),
                    query: vec![],
                }],
                multiple: false,
            }],
            config_keys: vec![],
            gates: Default::default(),
            extensions: Vec::new(),
            ui: Vec::new(),
            links: Default::default(),
            minimum_scarab_version: None,
        },
        manifest_sha256: "0".repeat(64),
        source: None,
        source_connection: None,
        config: Default::default(),
        state: scarab_plugin::InstallationState::Enabled,
        state_version: 0,
        runtime_status: scarab_plugin::RuntimeStatus::Pending,
        runtime_message: String::new(),
        probe_passed_at: None,
        approved_by: "amy".into(),
        approved_at: 0,
        killed_by: None,
        killed_at: None,
        storage: None,
    }
}

/// An enforcing harness on Postgres with [`plugin_installation`] installed
/// (no storage), and amy signed in from a browser with a passkey.
struct StorageWorld {
    tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    h: Harness,
    s: Sess,
    soft: SoftPasskey,
}

const STORAGE: &str = "/v1/orgs/acme/plugins/argocd/storage";

impl StorageWorld {
    async fn new() -> Option<Self> {
        let tdb = migrated_db().await?;
        let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
        pg.migrate().await.unwrap();
        use scarab_plugin::PluginStore;
        pg.install(&plugin_installation()).await.unwrap();
        let plugins = pg.clone();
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
        });
        let (s, soft) = signed_in_admin(&h).await;
        Some(Self {
            tdb,
            pg,
            h,
            s,
            soft,
        })
    }

    async fn put(&self, body: Value) -> (StatusCode, Value) {
        self.h.cookie("PUT", STORAGE, Some(body), &self.s).await
    }

    /// The PUT of `body` is refused with the always-ask step-up answer whose
    /// change is `change`, an open window does not stand for it, and nothing
    /// is stored; then confirmed with amy's passkey and sent again: 200.
    async fn put_confirmed(&mut self, body: Value, change: &str) {
        let before = self.stored().await;
        let (st, b) = self.put(body.clone()).await;
        assert_step_up(st, &b, "action");
        assert_eq!(b["op"], "plugin.storage.put", "{b}");
        assert_eq!(b["summary"]["changes"], json!([change]), "{b}");
        self.h.open_window(&self.s, &mut self.soft).await;
        let (st, b) = self.put(body.clone()).await;
        assert_step_up(st, &b, "action");
        assert_eq!(
            self.stored().await,
            before,
            "a refused change stores nothing"
        );
        let (st, conf) = self
            .h
            .answer(&self.s, &mut self.soft, &b["challenge"])
            .await;
        assert_eq!(st, StatusCode::OK, "{conf}");
        let (st, b) = self.put(body).await;
        assert_ok(st, &b);
    }

    async fn stored(&self) -> Option<(String, String)> {
        use scarab_plugin::PluginStore;
        self.pg
            .installation("acme", "argocd")
            .await
            .unwrap()
            .unwrap()
            .storage
            .map(|s| (s.claim, s.mount_path))
    }
}

fn at(claim: &str, path: &str) -> Option<(String, String)> {
    Some((claim.to_string(), path.to_string()))
}

/// Setting storage on an installation that never had any, saving the same
/// storage again, and removing it need no step-up. Any other claim or mount
/// path needs one of its own (action): an open window does not stand for
/// it, and the human confirms the move. A removal keeps the last storage, so
/// setting another after it is a move too; setting the last one again is
/// not.
#[tokio::test]
async fn moving_plugin_storage_needs_a_passkey_each_time_even_after_a_removal() {
    let Some(mut w) = StorageWorld::new().await else {
        return;
    };

    // Never had storage: no passkey; the same body again is unchanged.
    for _ in 0..2 {
        let (st, b) = w.put(json!({ "claim": "state-a" })).await;
        assert_ok(st, &b);
    }
    assert_eq!(w.stored().await, at("state-a", "/data"));

    // Another claim, or only another mount path: a passkey each time.
    w.put_confirmed(
        json!({ "claim": "state-b" }),
        "storage moves from claim `state-a` at `/data` to claim `state-b` at `/data`",
    )
    .await;
    assert_eq!(w.stored().await, at("state-b", "/data"));
    w.put_confirmed(
        json!({ "claim": "state-b", "mount_path": "/srv" }),
        "storage moves from claim `state-b` at `/data` to claim `state-b` at `/srv`",
    )
    .await;
    assert_eq!(w.stored().await, at("state-b", "/srv"));

    // Removed: no passkey. Added back as it was: no passkey.
    let (st, b) = w.h.cookie("DELETE", STORAGE, None, &w.s).await;
    assert_ok(st, &b);
    assert_eq!(w.stored().await, None);
    let (st, b) = w
        .put(json!({ "claim": "state-b", "mount_path": "/srv/" }))
        .await;
    assert_ok(st, &b);
    assert_eq!(w.stored().await, at("state-b", "/srv"));

    // Removed, then added to another claim, or the same claim at another
    // path: a move like any other.
    let (st, b) = w.h.cookie("DELETE", STORAGE, None, &w.s).await;
    assert_ok(st, &b);
    w.put_confirmed(
        json!({ "claim": "state-c", "mount_path": "/srv" }),
        "storage moves from claim `state-b` at `/srv` (removed) to claim `state-c` at `/srv`",
    )
    .await;
    assert_eq!(w.stored().await, at("state-c", "/srv"));
    let (st, b) = w.h.cookie("DELETE", STORAGE, None, &w.s).await;
    assert_ok(st, &b);
    w.put_confirmed(
        json!({ "claim": "state-c" }),
        "storage moves from claim `state-c` at `/srv` (removed) to claim `state-c` at `/data`",
    )
    .await;
    assert_eq!(w.stored().await, at("state-c", "/data"));
    w.tdb.cleanup().await;
}

/// Storage set and removed by someone else between the server's check and
/// its write is answered 409 and nothing is saved. The PUT reads the
/// installation as never having had storage (no passkey), then waits for the
/// installation's lock, which the test holds while it leaves a last storage
/// behind the API's back, as a set and a removal would.
#[tokio::test]
async fn a_storage_set_that_loses_a_race_is_409_and_saves_nothing() {
    let Some(w) = StorageWorld::new().await else {
        return;
    };
    let mut holder = w.tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM plugin_installations WHERE id = '0000000001' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let put = w.put(json!({ "claim": "mine" }));
    let race = async {
        // Until the PUT waits for the lock: it has read the storage by then.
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
        sqlx::query(
            "INSERT INTO plugin_last_storages (installation_id, claim, mount_path)
             VALUES ('0000000001', 'theirs', '/data')",
        )
        .execute(&mut *holder)
        .await
        .unwrap();
        holder.commit().await.unwrap();
    };
    let ((st, b), ()) = tokio::join!(put, race);
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("nothing was saved"), "{b}");
    assert_eq!(w.stored().await, None);
    w.tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// Plugin upgrade (ADR-0072 §10)
// ---------------------------------------------------------------------------

/// The Argo CD manifest at `commit` (40 hex) of this repository.
fn argocd_at(commit: char) -> String {
    format!(
        "github.com/thulasi-ram/scarab-ci//crates/scarab-plugin-argocd/manifest.json@{}",
        commit.to_string().repeat(40)
    )
}

fn argocd_manifest_with(edit: impl FnOnce(&mut Value)) -> String {
    let mut m: Value = serde_json::from_str(scarab_server::test_support::ARGOCD_MANIFEST).unwrap();
    edit(&mut m);
    m.to_string()
}

/// The Argo CD installation at digest `a`, and a harness that reads the
/// installed manifest at commit `e`, a narrower one (the version rule
/// removed) at `c` and a wider one (a read rule added) at `d`.
struct Upgrades {
    tdb: crate::common::TestDb,
    pg: Arc<PostgresDb>,
    h: Harness,
    s: Sess,
    soft: SoftPasskey,
    installed: scarab_plugin::PluginInstallation,
    narrower: String,
    wider: String,
}

const ARGOCD_REPO: &str = "ghcr.io/thulasi-ram/scarab-plugin-argocd";

fn digest(c: char) -> String {
    format!("{ARGOCD_REPO}@sha256:{}", c.to_string().repeat(64))
}

async fn upgrades() -> Option<Upgrades> {
    use scarab_plugin::PluginStore;
    use scarab_server::test_support::{manifest_sha256, StaticFetcher, ARGOCD_MANIFEST};

    let tdb = migrated_db().await?;
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let mut installed = plugin_installation();
    installed.manifest = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    installed.manifest_sha256 = manifest_sha256(ARGOCD_MANIFEST);
    installed.image = digest('a');
    pg.install(&installed).await.unwrap();
    let narrower = argocd_manifest_with(|m| {
        m["connections"][0]["read_rules"]
            .as_array_mut()
            .unwrap()
            .retain(|r| r["path"] != "/api/version")
    });
    let wider = argocd_manifest_with(|m| {
        m["connections"][0]["read_rules"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "method": "GET", "path": "/api/v1/account" }))
    });
    let fetcher = Arc::new(StaticFetcher::new());
    fetcher.serve(&argocd_at('e'), ARGOCD_MANIFEST);
    fetcher.serve(&argocd_at('c'), &narrower);
    fetcher.serve(&argocd_at('d'), &wider);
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
    let (s, soft) = signed_in_admin(&h).await;
    Some(Upgrades {
        tdb,
        pg,
        h,
        s,
        soft,
        installed,
        narrower,
        wider,
    })
}

impl Upgrades {
    const URI: &'static str = "/v1/orgs/acme/plugins/argocd/upgrade";

    /// The upgrade body for the manifest read at `commit` (`manifest`, the
    /// file), compared against the installed manifest, with `image`.
    fn body(&self, commit: char, manifest: &str, image: String) -> Value {
        use scarab_server::test_support::manifest_sha256;
        json!({
            "image": image,
            "source": argocd_at(commit),
            "manifest_sha256": manifest_sha256(manifest),
            "expected_current_sha256": self.installed.manifest_sha256,
        })
    }

    async fn stored(&self) -> scarab_plugin::PluginInstallation {
        use scarab_plugin::PluginStore;
        self.pg
            .installation("acme", "argocd")
            .await
            .unwrap()
            .unwrap()
    }
}

/// A narrower manifest on the installed image digest asks for nothing it
/// narrows, only for the source it records (flow audit B14): the
/// installation has none recorded, so the step-up names that alone.
/// Confirmed, it goes through and the replaced version records the
/// confirmation.
#[tokio::test]
async fn a_narrower_manifest_on_the_same_image_digest_asks_only_for_its_source() {
    use scarab_plugin::PluginStore;
    let Some(mut u) = upgrades().await else {
        return;
    };
    let body = u.body('c', &u.narrower, digest('a'));
    let (st, b) =
        u.h.cookie("POST", Upgrades::URI, Some(body.clone()), &u.s)
            .await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        b["summary"]["changes"],
        json!([
            format!("manifest_source = {}", argocd_at('c')),
            "was manifest_source = (none recorded)",
        ]),
        "{b}"
    );
    assert_eq!(
        u.stored().await.manifest_sha256,
        u.installed.manifest_sha256
    );
    let (st, conf) = u.h.answer(&u.s, &mut u.soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(body), &u.s).await;
    assert_ok(st, &b);
    let now = u.stored().await;
    assert_eq!(
        now.manifest_sha256,
        scarab_server::test_support::manifest_sha256(&u.narrower)
    );
    assert_eq!(now.image, digest('a'));
    let history = u.pg.installation_versions(&u.installed.id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].step_up_ref.is_some(), "{history:?}");
    u.tdb.cleanup().await;
}

/// A new image digest is new code (ADR-0072 §10): it asks for a step-up
/// every time, with the same manifest or a narrower one, and the human
/// confirms the new image. The server decides from the stored installation;
/// a client's claim is no part of the request. A refused upgrade writes
/// nothing; once confirmed, it goes through and the replaced version records
/// the confirmation.
#[tokio::test]
async fn a_new_image_digest_needs_a_step_up_whatever_the_manifest() {
    use scarab_plugin::PluginStore;
    use scarab_server::test_support::ARGOCD_MANIFEST;
    let Some(mut u) = upgrades().await else {
        return;
    };
    let new_code = format!(
        "runs new code: image `{}` instead of `{}`",
        digest('b'),
        digest('a')
    );
    for (what, body) in [
        ("same manifest", u.body('e', ARGOCD_MANIFEST, digest('b'))),
        ("narrower manifest", u.body('c', &u.narrower, digest('b'))),
    ] {
        let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(body), &u.s).await;
        assert_step_up(st, &b, "action");
        assert_eq!(b["op"], "plugin.upgrade", "{what}: {b}");
        let changes = b["summary"]["changes"].to_string();
        assert!(changes.contains(&new_code), "{what}: {changes}");
        assert_eq!(u.stored().await.image, digest('a'), "{what}");
    }

    // A client's claim that it needs none is no part of the request.
    let mut claimed = u.body('c', &u.narrower, digest('b'));
    claimed["needs_step_up"] = json!(false);
    let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(claimed), &u.s).await;
    assert!(st.is_client_error(), "{st} {b}");
    assert_eq!(u.stored().await.image, digest('a'));

    // An image of another repository: the Argo CD manifest names its
    // repository, so the move is refused outright, before any step-up (the
    // next test moves a plugin whose manifest names none).
    let moved = u.body(
        'c',
        &u.narrower,
        format!("ghcr.io/thulasi-ram/other@sha256:{}", "c".repeat(64)),
    );
    let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(moved), &u.s).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    // Confirmed, the new digest with the narrower manifest goes through.
    let body = u.body('c', &u.narrower, digest('b'));
    let (st, b) =
        u.h.cookie("POST", Upgrades::URI, Some(body.clone()), &u.s)
            .await;
    assert_step_up(st, &b, "action");
    let (st, conf) = u.h.answer(&u.s, &mut u.soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = u.h.cookie("POST", Upgrades::URI, Some(body), &u.s).await;
    assert_ok(st, &b);
    assert_eq!(u.stored().await.image, digest('b'));
    let history = u.pg.installation_versions(&u.installed.id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].step_up_ref.is_some(), "{history:?}");
    u.tdb.cleanup().await;
}

/// A wider manifest asks for a step-up even on the installed image digest,
/// and the human confirms what it adds.
#[tokio::test]
async fn a_wider_manifest_on_the_same_image_digest_needs_a_step_up() {
    let Some(u) = upgrades().await else { return };
    let (st, b) =
        u.h.cookie(
            "POST",
            Upgrades::URI,
            Some(u.body('d', &u.wider, digest('a'))),
            &u.s,
        )
        .await;
    assert_step_up(st, &b, "action");
    let changes = b["summary"]["changes"].to_string();
    assert!(
        changes.contains("adds read rule `argocd: GET /api/v1/account`"),
        "{changes}"
    );
    assert!(!changes.contains("runs new code"), "{changes}");
    assert_eq!(
        u.stored().await.manifest_sha256,
        u.installed.manifest_sha256
    );
    u.tdb.cleanup().await;
}

/// A manifest that names no image: the same manifest under an image of
/// another repository is new code from elsewhere, so it asks for a step-up.
#[tokio::test]
async fn moving_a_plugin_to_another_image_repository_needs_a_step_up() {
    use scarab_plugin::PluginStore;
    use scarab_server::test_support::StaticFetcher;

    let Some(tdb) = migrated_db().await else {
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let installed = plugin_installation();
    pg.install(&installed).await.unwrap();
    let source = format!("github.com/acme/argocd//manifest.json@{}", "1".repeat(40));
    let file = serde_json::to_string(&installed.manifest).unwrap();
    let fetcher = Arc::new(StaticFetcher::new());
    fetcher.serve(&source, &file);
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
    let (s, mut soft) = signed_in_admin(&h).await;
    let sha = scarab_server::plugin::admin::manifest_sha256(&installed.manifest);
    // The fixture's stored hash is a placeholder: compare against it.
    let body = |image: String| {
        json!({
            "image": image,
            "source": source,
            "manifest_sha256": sha,
            "expected_current_sha256": installed.manifest_sha256,
        })
    };
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade-fetch",
            Some(json!({ "source": source, "image": format!("ghcr.io/elsewhere/argocd@sha256:{}", "c".repeat(64)) })),
            &s,
        )
        .await;
    assert_ok(st, &b);
    assert_eq!(b["needs_step_up"], json!(true), "{b}");
    // The fixture records no source, so the source it moves to is named
    // beside the image (flow audit 0.14.0 L34).
    assert_eq!(
        b["step_up_reasons"],
        json!([
            "moves the image from `ghcr.io/acme/argocd` to `ghcr.io/elsewhere/argocd`",
            format!("manifest_source = {source}"),
            "was manifest_source = (none recorded)",
        ])
    );
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade",
            Some(body(format!(
                "ghcr.io/elsewhere/argocd@sha256:{}",
                "c".repeat(64)
            ))),
            &s,
        )
        .await;
    assert_step_up(st, &b, "action");
    assert!(
        b["summary"]["changes"]
            .to_string()
            .contains("moves the image"),
        "{b}"
    );
    assert_eq!(
        pg.installation("acme", "argocd")
            .await
            .unwrap()
            .unwrap()
            .image,
        installed.image
    );
    // The installed image with the same manifest asks only for the source
    // it records, which an installation from before sources were recorded
    // lacks (flow audit B14).
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade",
            Some(body(installed.image.clone())),
            &s,
        )
        .await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        b["summary"]["changes"],
        json!([
            format!("manifest_source = {source}"),
            "was manifest_source = (none recorded)",
        ]),
        "{b}"
    );
    let (st, conf) = h.answer(&s, &mut soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/plugins/argocd/upgrade",
            Some(body(installed.image.clone())),
            &s,
        )
        .await;
    assert_ok(st, &b);
    assert_eq!(b["source"], json!(source));
    tdb.cleanup().await;
}
