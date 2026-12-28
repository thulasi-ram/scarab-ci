//! A manifest this server cannot read: refused by version when it is
//! fetched, and when it is already stored (a newer server installed it,
//! before a rollback or during a rolling upgrade), a matter of that one
//! installation.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use scarab_db_postgres::PostgresDb;
use scarab_plugin::{InstallationState, PluginStore, SCARAB_VERSION};
use scarab_plugin_k8s::{
    BrokerPeer, K8sPluginRuntime, PluginRuntimeConfig, LABEL_INSTALLATION, LABEL_OWNER,
    PSA_ENFORCE_LABEL, PSA_RESTRICTED,
};
use scarab_server::plugin::runtime::PluginRuntimeLoop;
use scarab_server::test_support::{argocd_fetcher, ARGOCD_MANIFEST};
use scarab_testkit::FakeClock;

use crate::plugin::install::upgrade::{argocd_manifest_with, upgrade, upgrade_fetch};
use crate::plugin::install::{
    apps, apps_with, argocd, call, fetch, image, install, installed, migrated, whoami, with,
    CLOCK_START_MS, NAMESPACE,
};

const NEEDS: &str = "999.0.0";

/// `manifest` for a Scarab after this one: it says so, and has a field this
/// one does not know.
fn newer(manifest: &str) -> String {
    let mut m: Value = serde_json::from_str(manifest).unwrap();
    m["minimum_scarab_version"] = json!(NEEDS);
    m["a_later_field"] = json!({"of": "a later Scarab"});
    m.to_string()
}

fn refusal(plugin: &str) -> String {
    format!("plugin `{plugin}` needs Scarab {NEEDS} or later; this server is {SCARAB_VERSION}")
}

/// Leave the installation named `name` as a newer server stored it.
async fn stored_by_a_newer_server(pool: &sqlx::PgPool, name: &str) {
    let updated = sqlx::query("UPDATE plugin_installations SET manifest = $2 WHERE name = $1")
        .bind(name)
        .bind(serde_json::from_str::<Value>(&newer(ARGOCD_MANIFEST)).unwrap())
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(updated.rows_affected(), 1);
}

/// Each way a manifest is read (the review, the install, the upgrade's
/// review, the upgrade), as JSON and as YAML, and a value that is no
/// version. One this server meets is reviewed with its version, which
/// asks for no step-up.
///
/// Kills: the version read after the manifest is deserialized (the answer
/// names `a_later_field`); a door that skips it; `0.27` taken for a version;
/// a changed minimum counted as asking for more.
#[tokio::test]
async fn a_manifest_for_a_newer_scarab_is_refused_by_version_at_every_door() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let at = |path: &str, commit: char| {
        format!(
            "github.com/acme/plugins//{path}@{}",
            commit.to_string().repeat(40)
        )
    };
    let (json_file, yaml_file) = (at("newer.json", 'a'), at("newer.yaml", 'a'));
    let bad = at("bad.yaml", 'a');
    let met = at("met.json", 'a');
    let fetcher = Arc::new(argocd_fetcher());
    fetcher.serve(&json_file, &newer(ARGOCD_MANIFEST));
    // JSON is YAML.
    fetcher.serve(&yaml_file, &newer(ARGOCD_MANIFEST));
    let unquoted = ARGOCD_MANIFEST.trim_end().strip_suffix('}').unwrap();
    fetcher.serve(
        &bad,
        &format!("{unquoted}, \"minimum_scarab_version\": 0.27}}"),
    );
    fetcher.serve(
        &met,
        &argocd_manifest_with(|m| m["minimum_scarab_version"] = json!(SCARAB_VERSION)),
    );
    let apps = apps_with(pg.clone(), fetcher);
    install(&apps.public, "acme", "argocd").await;
    let sha = "0".repeat(64);
    let current = pg.installation("acme", "argocd").await.unwrap().unwrap();

    for source in [&json_file, &yaml_file] {
        let new = with(
            with(argocd("second"), "source", json!(source)),
            "manifest_sha256",
            json!(sha),
        );
        let over = json!({
            "source": source,
            "image": image(),
            "manifest_sha256": sha,
            "expected_current_sha256": current.manifest_sha256,
        });
        for (status, body) in [
            fetch(&apps.public, "acme", source).await,
            call(
                &apps.public,
                "POST",
                "/v1/orgs/acme/plugins",
                None,
                Some(new),
            )
            .await,
            upgrade_fetch(&apps.public, "argocd", json!({ "source": source })).await,
            upgrade(&apps.public, "argocd", over).await,
        ] {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(body.to_string().contains(&refusal("argocd")), "{body}");
        }
    }
    let (status, body) = fetch(&apps.public, "acme", &bad).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.to_string()
            .contains("minimum_scarab_version must be a version of three numbers"),
        "{body}"
    );
    assert_eq!(installed(&apps.public, "acme").await, ["argocd"]);

    let review = json!({ "source": met, "image": image() });
    let (status, review) = upgrade_fetch(&apps.public, "argocd", review).await;
    assert_eq!(status, StatusCode::OK, "{review}");
    assert_eq!(
        review["manifest"]["minimum_scarab_version"],
        json!(SCARAB_VERSION)
    );
    assert_eq!(
        review["diff"]["minimum_scarab_version"]["added"],
        json!([SCARAB_VERSION])
    );
    // The source alone asks: it is another repository than the recorded one.
    for reason in review["step_up_reasons"].as_array().unwrap() {
        assert!(reason.as_str().unwrap().contains("manifest_"), "{review}");
    }
    tdb.cleanup().await;
}

/// One installation a newer server stored, beside a readable one of another
/// org and one of its own org: the list has all of the org's, its calls are
/// refused and the others' are not, and an admin can kill it and uninstall
/// it, and not enable it.
///
/// Kills: one unreadable row failing the list; an unreadable row left out of
/// it; a kill or an uninstall that needs the manifest; an enable that skips
/// the check of what the manifest asks for.
#[tokio::test]
async fn an_unreadable_installation_is_listed_killed_and_uninstalled_beside_others() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg.clone());
    let theirs = install(&apps.public, "acme", "argocd").await;
    let ours = install(&apps.public, "acme", "argocd-us").await;
    stored_by_a_newer_server(&tdb.pool, "argocd").await;

    let list = |app: axum::Router| async move {
        let (status, list) = call(&app, "GET", "/v1/orgs/acme/plugins", None, None).await;
        assert_eq!(status, StatusCode::OK, "{list}");
        list
    };
    let listed = list(apps.public.clone()).await;
    assert_eq!(listed[0]["name"], json!("argocd"));
    assert_eq!(listed[0]["manifest"], Value::Null);
    assert_eq!(
        listed[0]["unreadable"],
        json!({
            "reason": refusal("argocd"),
            "minimum_scarab_version": NEEDS,
            "detail": format!("manifest: {}", refusal("argocd")),
        })
    );
    assert_eq!(listed[1]["name"], json!("argocd-us"));
    assert_eq!(listed[1]["manifest"]["plugin"], json!("argocd"));
    assert_eq!(listed[1].get("unreadable"), None);

    let (status, body) = whoami(&apps, Some(&theirs)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["message"], json!(refusal("argocd")));
    assert_eq!(whoami(&apps, Some(&ours)).await.0, StatusCode::OK);

    let one = "/v1/orgs/acme/plugins/argocd";
    let (status, killed) = call(&apps.public, "POST", &format!("{one}/kill"), None, None).await;
    assert_eq!(status, StatusCode::OK, "{killed}");
    assert_eq!(killed["state"], json!("killed"));
    let (status, body) = call(&apps.public, "POST", &format!("{one}/enable"), None, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(
        list(apps.public.clone()).await[0]["state"],
        json!("killed"),
        "a refused enable changes nothing"
    );
    let (status, body) = call(&apps.public, "DELETE", one, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(installed(&apps.public, "acme").await, ["argocd-us"]);
    tdb.cleanup().await;
}

/// The Kubernetes API as far as the plugin runtime uses it: the namespace,
/// and the objects in it, by path. It is the true external.
#[derive(Clone, Default)]
struct FakeKube {
    objects: Arc<Mutex<BTreeMap<String, Value>>>,
    /// Each write to a Deployment or a ServiceAccount: `<method> <path>`.
    writes: Arc<Mutex<Vec<String>>>,
}

const DEPLOYMENTS: &str = "/apis/apps/v1/namespaces/scarab-plugins/deployments";
const SERVICE_ACCOUNTS: &str = "/api/v1/namespaces/scarab-plugins/serviceaccounts";
const POLICIES: &str = "/apis/networking.k8s.io/v1/namespaces/scarab-plugins/networkpolicies";
const RELEASE: &str = "scarab.test";

impl FakeKube {
    /// Installation `id` runs: a Deployment with a replica, and its
    /// ServiceAccount.
    fn runs(&self, id: &str) {
        let object = |name: String, spec: Value| {
            json!({
                "metadata": {
                    "name": name,
                    "labels": { LABEL_INSTALLATION: id, LABEL_OWNER: RELEASE },
                },
                "spec": spec,
            })
        };
        let spec = json!({
            "replicas": 1,
            "selector": {},
            "template": {},
        });
        let mut objects = self.objects.lock().unwrap();
        objects.insert(
            format!("{DEPLOYMENTS}/run-{id}"),
            object(format!("run-{id}"), spec),
        );
        let mut account = object(format!("plugin-{id}"), Value::Null);
        account.as_object_mut().unwrap().remove("spec");
        objects.insert(format!("{SERVICE_ACCOUNTS}/plugin-{id}"), account);
    }

    /// The replicas of installation `id`'s Deployment, and whether its
    /// ServiceAccount exists.
    fn state(&self, id: &str) -> (Option<i64>, bool) {
        let objects = self.objects.lock().unwrap();
        (
            objects
                .get(&format!("{DEPLOYMENTS}/run-{id}"))
                .and_then(|d| d["spec"]["replicas"].as_i64()),
            objects.contains_key(&format!("{SERVICE_ACCOUNTS}/plugin-{id}")),
        )
    }

    async fn answer(State(kube): State<Self>, request: Request) -> Response {
        let (method, path) = (request.method().clone(), request.uri().path().to_string());
        let query = request.uri().query().unwrap_or_default().to_string();
        let body = axum::body::to_bytes(request.into_body(), usize::MAX)
            .await
            .unwrap();
        let mut objects = kube.objects.lock().unwrap();
        if method != Method::GET && !path.starts_with(POLICIES) {
            kube.writes.lock().unwrap().push(format!("{method} {path}"));
        }
        let not_found = || {
            let status = json!({
                "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
                "message": "not found", "reason": "NotFound", "code": 404
            });
            (StatusCode::NOT_FOUND, Json(status)).into_response()
        };
        match method {
            Method::GET if path == format!("/api/v1/namespaces/{NAMESPACE}") => Json(json!({
                "metadata": {
                    "name": NAMESPACE,
                    "labels": { PSA_ENFORCE_LABEL: PSA_RESTRICTED, LABEL_OWNER: RELEASE },
                }
            }))
            .into_response(),
            Method::GET if [DEPLOYMENTS, SERVICE_ACCOUNTS, POLICIES].contains(&path.as_str()) => {
                let id = query
                    .rsplit_once("plugin-installation%3D")
                    .map(|(_, id)| id.split('&').next().unwrap_or_default().to_string());
                let items: Vec<&Value> = objects
                    .iter()
                    .filter(|(at, _)| at.starts_with(&format!("{path}/")))
                    .map(|(_, object)| object)
                    .filter(|o| {
                        id.as_ref().is_none_or(|id| {
                            o["metadata"]["labels"][LABEL_INSTALLATION] == json!(id)
                        })
                    })
                    .collect();
                Json(json!({ "metadata": {}, "items": items })).into_response()
            }
            Method::GET => match objects.get(&path) {
                Some(object) => Json(object).into_response(),
                None => not_found(),
            },
            Method::DELETE => match objects.remove(&path) {
                Some(object) => Json(object).into_response(),
                None => not_found(),
            },
            // The runtime applies its policies and scales Deployments.
            Method::PATCH if path.starts_with(POLICIES) => {
                let object: Value = serde_json::from_slice(&body).unwrap();
                objects.insert(path, object.clone());
                Json(object).into_response()
            }
            Method::PATCH => match objects.get_mut(&path) {
                Some(object) => {
                    let patch: Value = serde_json::from_slice(&body).unwrap();
                    object["spec"]["replicas"] = patch["spec"]["replicas"].clone();
                    Json(object.clone()).into_response()
                }
                None => not_found(),
            },
            other => panic!("the runtime does not {other} {path}"),
        }
    }

    /// The runtime loop of a server that holds the lease, against it.
    async fn runtime(&self, pg: &Arc<PostgresDb>) -> PluginRuntimeLoop {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let app = axum::Router::new()
            .fallback(Self::answer)
            .with_state(self.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = kube::Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
        let runtime = K8sPluginRuntime::new(
            client,
            PluginRuntimeConfig {
                namespace: NAMESPACE.into(),
                broker_url: "http://10.96.0.20:8090".into(),
                broker_peer: Some(BrokerPeer::parse("cidr:10.96.0.20/32").unwrap()),
                broker_port: 8090,
                probe_image: "probe".into(),
                placement: Default::default(),
                owner: Some(RELEASE.into()),
            },
        );
        PluginRuntimeLoop::new(
            pg.clone(),
            pg.clone(),
            Arc::new(runtime),
            Arc::new(FakeClock::new(CLOCK_START_MS)),
            "old-replica".into(),
        )
    }
}

/// A pass of an old replica that holds the lease while a newer one has
/// stored a plugin: that plugin's workload and token stay as they are, while
/// the pass does its work for the others (it stops a killed one, and removes
/// an uninstalled one's workload). Killed, the unreadable one is stopped too;
/// uninstalled, its workload goes.
///
/// Kills: the unreadable installation left out of the ones that exist, so
/// its workload is deleted as an orphan; one unreadable row ending the pass
/// for every org; a kill that waits for a server that can read it.
#[tokio::test]
async fn the_runtime_leaves_the_workload_of_an_unreadable_installation_alone() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg.clone());
    let id = |token: String| token.strip_prefix("tok-").unwrap().to_string();
    let newer = id(install(&apps.public, "acme", "argocd-new").await);
    let killed = id(install(&apps.public, "globex", "argocd").await);
    let kill = |org: &'static str, name: &'static str| {
        let pg = pg.clone();
        async move {
            pg.set_installation_state(org, name, InstallationState::Killed, "amy", 1, None)
                .await
                .unwrap()
                .expect("installed")
        }
    };
    kill("globex", "argocd").await;
    stored_by_a_newer_server(&tdb.pool, "argocd-new").await;
    let kube = FakeKube::default();
    let gone = "00000000ff";
    for id in [&newer, &killed, gone] {
        kube.runs(id);
    }
    let mut runtime = kube.runtime(&pg).await;

    runtime.reconcile_once().await.unwrap();
    assert_eq!(kube.state(&newer), (Some(1), true), "left as it is");
    assert_eq!(kube.state(&killed), (Some(0), false));
    assert_eq!(kube.state(gone), (None, false));
    let writes = std::mem::take(&mut *kube.writes.lock().unwrap());
    assert!(writes.iter().all(|w| !w.contains(&newer)), "{writes:?}");

    kill("acme", "argocd-new").await;
    runtime.reconcile_once().await.unwrap();
    assert_eq!(kube.state(&newer), (Some(0), false), "an admin killed it");

    pg.uninstall("acme", "argocd-new", "amy", 2, None)
        .await
        .unwrap()
        .expect("installed");
    runtime.reconcile_once().await.unwrap();
    assert_eq!(kube.state(&newer), (None, false));
    tdb.cleanup().await;
}
