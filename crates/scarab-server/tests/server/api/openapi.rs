//! OpenAPI export acceptance (ADR-0012, 0028): the generated document carries
//! the /v1 paths + IR-subset schemas, and `scarab-server --emit-openapi` writes
//! it to a file for client codegen / CI spec checks.

#[test]
fn openapi_document_has_v1_paths_and_ir_schemas() {
    let doc: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();

    let paths = &doc["paths"];
    for p in [
        "/v1/runs",
        "/v1/runs/{id}",
        "/v1/runs/{id}/events",
        "/v1/runs/{id}/logs",
        "/v1/runs/{id}/steps/{step}/rerun",
        "/v1/runs/{id}/gates/{step}/approve",
    ] {
        assert!(paths.get(p).is_some(), "missing path {p}");
    }

    let schemas = &doc["components"]["schemas"];
    for s in [
        "CreateRunRequest",
        "PipelineDto",
        "StepDto",
        "CreateRunResponse",
        "RunStatusResponse",
    ] {
        assert!(schemas.get(s).is_some(), "missing schema {s}");
    }
}

/// ADR-0074 removed the Deployment record: its read API and schemas are off
/// the documented surface. The repo-scoped legacy approval history read that
/// shared the word is gone too.
#[test]
fn openapi_document_has_no_deployment_record() {
    let doc: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();

    let paths = doc["paths"].as_object().unwrap();
    for p in [
        "/v1/orgs/{org}/board",
        "/v1/orgs/{org}/environments/{env}/deployments",
        "/v1/orgs/{org}/environments/{env}/deployments/{id}",
        "/v1/orgs/{org}/environments/{env}/deployment-targets",
        "/v1/orgs/{org}/plugins/{name}/unmapped-groupings",
        "/v1/repos/{org}/{repo}/environments/{name}/deployments",
    ] {
        assert!(!paths.contains_key(p), "{p} is still documented");
    }
    let schemas = doc["components"]["schemas"].as_object().unwrap();
    for s in [
        "DeploymentDto",
        "DeploymentStatusDto",
        "DeploymentGateDto",
        "EnvironmentBoardRowDto",
        "UnmappedGroupingDto",
        "DeploymentSourceTargetDto",
    ] {
        assert!(!schemas.contains_key(s), "schema {s} is still documented");
    }
    assert!(
        doc["tags"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["name"] != "Deployments"),
        "no Deployments tag group"
    );
}

/// Org-level Environments (ADR-0071) are on the documented surface with typed
/// bodies, grouped with Environments.
#[test]
fn openapi_document_has_org_environments() {
    let doc: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();

    let paths = &doc["paths"];
    for (p, method) in [
        ("/v1/orgs/{org}/environments", "get"),
        ("/v1/orgs/{org}/environments/{env}", "get"),
        ("/v1/orgs/{org}/environments/{env}", "put"),
        ("/v1/orgs/{org}/environments/{env}", "delete"),
    ] {
        let op = &paths[p][method];
        assert!(op.is_object(), "missing {method} {p}");
        assert_eq!(
            op["tags"],
            serde_json::json!(["Environments"]),
            "{method} {p}"
        );
    }
    assert_eq!(
        paths["/v1/orgs/{org}/environments/{env}"]["put"]["requestBody"]["content"]
            ["application/json"]["schema"]["$ref"],
        serde_json::json!("#/components/schemas/PutOrgEnvironmentRequest")
    );

    let schemas = &doc["components"]["schemas"];
    for s in ["OrgEnvironmentDto", "PutOrgEnvironmentRequest"] {
        assert!(schemas.get(s).is_some(), "missing schema {s}");
    }
    // ADR-0074: the Deployment record's fields and schemas are gone.
    assert!(schemas.get("EnvironmentDeploymentSourceDto").is_none());
    for field in ["deployment_sources", "deployment_deadline_ms"] {
        assert!(
            schemas["OrgEnvironmentDto"]["properties"]
                .get(field)
                .is_none(),
            "OrgEnvironmentDto still has `{field}`"
        );
    }
}

/// What the CI job `openapi-drift` checks, where a route or a DTO changes and
/// not a push later.
#[test]
fn the_committed_openapi_json_is_the_generated_one() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../openapi.json");
    let committed = std::fs::read_to_string(path).expect("read openapi.json");
    assert!(
        committed == scarab_server::openapi_json(),
        "openapi.json is stale; write it again and commit it: \
         cargo run -p scarab-server -- --emit-openapi openapi.json"
    );
}

#[test]
fn cli_emits_openapi_json_file() {
    let dir = std::env::temp_dir().join(format!("scarab-openapi-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("openapi.json");

    let status = std::process::Command::new(env!("CARGO_BIN_EXE_scarab-server"))
        .arg("--emit-openapi")
        .arg(&path)
        .status()
        .expect("run scarab-server");
    assert!(status.success());

    let content = std::fs::read_to_string(&path).expect("openapi.json written");
    let doc: serde_json::Value = serde_json::from_str(&content).expect("valid JSON");
    assert!(doc["paths"].get("/v1/runs").is_some());
    assert_eq!(
        doc["openapi"].as_str().map(|s| s.starts_with("3.")),
        Some(true)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The plugin admin API (ADR-0072) is on the documented surface under its
/// own group, with typed bodies; the broker's plugin-facing routes are not —
/// they live on a separate listener, never the public API.
#[test]
fn openapi_document_has_the_plugin_admin_api_but_not_the_broker() {
    let doc: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();

    let paths = &doc["paths"];
    for (p, method) in [
        ("/v1/orgs/{org}/plugin-fetch", "post"),
        ("/v1/orgs/{org}/plugins", "get"),
        ("/v1/orgs/{org}/plugins", "post"),
        ("/v1/orgs/{org}/plugins/{name}", "get"),
        ("/v1/orgs/{org}/plugins/{name}", "delete"),
        ("/v1/orgs/{org}/plugins/{name}/kill", "post"),
        ("/v1/orgs/{org}/plugins/{name}/enable", "post"),
        ("/v1/orgs/{org}/plugins/{name}/connections", "get"),
        ("/v1/orgs/{org}/plugins/{name}/broker-journal", "get"),
        ("/v1/orgs/{org}/plugins/{name}/connections/{slot}", "put"),
        ("/v1/orgs/{org}/plugins/{name}/connections/{slot}", "delete"),
        (
            "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}",
            "put",
        ),
        (
            "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}",
            "delete",
        ),
    ] {
        let op = &paths[p][method];
        assert!(op.is_object(), "missing {method} {p}");
        assert_eq!(op["tags"], serde_json::json!(["Plugins"]), "{method} {p}");
    }
    assert!(
        paths
            .as_object()
            .unwrap()
            .keys()
            .all(|p| !p.starts_with("/_scarab/")),
        "the broker is not part of the public API"
    );
    // There is no catalog of Scarab's own plugins, and no defaults retry.
    assert!(paths.get("/v1/orgs/{org}/plugin-catalog").is_none());
    assert!(paths.get("/v1/orgs/{org}/library-defaults/retry").is_none());

    let schemas = &doc["components"]["schemas"];
    for s in [
        "PluginInstallationDto",
        "InstallPluginRequest",
        "FetchPluginManifestRequest",
        "FetchedPluginManifestDto",
        "PluginManifestDto",
        "PluginCapabilityDto",
        "UninstalledPluginDto",
        "PluginConnectionDto",
        "PutPluginConnectionRequest",
    ] {
        assert!(schemas.get(s).is_some(), "missing schema {s}");
    }
    // A connection's credential is write-only (ADR-0072 §5): the request
    // carries it, no response shape can — nor its secret key.
    let request = &schemas["PutPluginConnectionRequest"]["properties"];
    assert!(request.get("credential").is_some());
    let dto = schemas["PluginConnectionDto"]["properties"]
        .as_object()
        .unwrap();
    assert!(dto.contains_key("credential_set"));
    for secret in ["credential", "credential_ref", "token"] {
        assert!(
            !dto.contains_key(secret),
            "PluginConnectionDto exposes `{secret}`"
        );
    }
    assert_eq!(
        schemas["PluginCapabilityDto"]["enum"],
        serde_json::json!([
            "report_deployments",
            "subscribe_events",
            "offer_actions",
            "use_connection",
            "contribute_ui",
            "approve_gates",
            "resolve_gates",
            "provide_step_credentials"
        ])
    );
}

/// Every handler that reads a body names it in the document, and one that
/// answers 422 says so. Read from the source, as neither can be seen in the
/// document: `axum::Json` and `axum::Form` answer 422 to a body that does not
/// fit its type, and `StrictJson` answers 400.
/// Kills: an operation whose generated client has no type for its body; and
/// one that answers a status it does not document.
#[test]
fn every_body_and_query_a_handler_reads_is_documented() {
    fn sources(dir: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(std::fs::read_to_string(path).unwrap());
            }
        }
    }
    let mut files = Vec::new();
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/src/api");
    sources(std::path::Path::new(src), &mut files);
    let (mut wrong, mut reading) = (Vec::new(), 0);
    for file in &files {
        for handler in file.split("#[utoipa::path(").skip(1) {
            let (document, rest) = handler.split_once("async fn ").unwrap();
            let (name, rest) = rest.split_once('(').unwrap();
            let arguments = rest.split(") -> ").next().unwrap();
            let reads = |kind: &str| arguments.contains(&format!(": {kind}"));
            if arguments.contains("Query<") && !document.contains("params(") {
                wrong.push(format!("{name} reads a query and has no `params`"));
            }
            let or_422 = reads("Json<") || reads("Option<Json<") || reads("Form<");
            let bytes = reads("Bytes") || reads("axum::body::Bytes") || reads("Body");
            if !(or_422 || bytes || reads("StrictJson<")) {
                continue;
            }
            reading += 1;
            let takes_none = document.contains("the route takes none");
            if !document.contains("request_body") && !takes_none {
                wrong.push(format!("{name} reads a body and has no `request_body`"));
            }
            if or_422 != document.contains("status = 422") {
                wrong.push(format!("{name}: 422 is documented, or answered, alone"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(reading > 70, "only {reading} handlers read a body");
}

/// Every error names what its body is, and every operation that needs a
/// credential says how it refuses one.
/// Kills: an operation a generated client cannot call, as it does not declare a
/// name in its path; one it cannot tell a sign-in or a role refusal from a bug
/// on; and a 403 of a crown jewel that says JSON only,
/// although a missing role answers text.
#[test]
fn every_operation_documents_its_refusals_and_their_bodies() {
    let doc: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();
    let mut wrong = Vec::new();
    let mut with_credential = 0;
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            let Some(responses) = op["responses"].as_object() else {
                continue;
            };
            let has = |status: &str| responses.contains_key(status);
            let mut miss = |what: &str| wrong.push(format!("{method} {path}: {what}"));
            if op["security"].as_array().is_some_and(|s| !s.is_empty()) {
                with_credential += 1;
                if !has("401") || !has("403") {
                    miss("needs a credential and lacks 401 or 403");
                }
            }
            let json_body = &op["requestBody"]["content"]["application/json"];
            if json_body.is_object() && !(has("400") && has("413") && has("415")) {
                miss("reads JSON and lacks 400, 413 or 415");
            }
            if path.contains('{') && !has("404") {
                miss("names something in its path and lacks 404");
            }
            let parameters = op["parameters"].as_array().map_or(&[][..], Vec::as_slice);
            if !(has("400") && has("414")) {
                miss("has a URL, which can hold a NUL or be too long, and lacks 400 or 414");
            }
            for name in path.split('{').skip(1) {
                let name = name.split('}').next().unwrap();
                let named = |p: &&serde_json::Value| p["in"] == "path" && p["name"] == name;
                if !parameters.iter().any(|p| named(&p)) {
                    miss(&format!("does not declare `{name}` of its path"));
                }
            }
            if has("500") {
                miss("documents 500, which is always a bug");
            }
            if path.starts_with("/oauth/") {
                continue;
            }
            for (status, response) in responses {
                // Written once, for every operation that can answer it.
                let shared = response["$ref"].as_str().map(|r| &r[1..]);
                let response = shared.map_or(response, |at| doc.pointer(at).unwrap());
                // The HTTP library answers a 414, and with no body.
                if status == "414" {
                    continue;
                }
                if status.starts_with(['4', '5']) && !response["content"]["text/plain"].is_object()
                {
                    miss(&format!("{status} names no text body"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(with_credential > 200, "only {with_credential} operations");
    assert_eq!(
        doc["paths"]["/v1/secrets"]["post"]["responses"]["403"]["content"]["application/json"]
            ["schema"]["anyOf"][0]["$ref"],
        "#/components/schemas/StepUpRefusal"
    );
}

/// What `just test api` does with each operation.
const API_TEST_PLAN: &str = include_str!("../../../../../deploy/kind/api-test/operations.txt");

/// Every operation has one line in the plan, with a class and marks that
/// exist.
/// Kills: a new route that nobody decided how to test, and one that takes the
/// seed's data away in the middle of a run; a renamed or a removed operation
/// that stays in the plan; a misspelt mark, which would do nothing; and a route
/// the document calls public because of where its path starts, which nothing
/// would then call without a credential.
#[test]
fn every_operation_has_a_class_in_the_api_test_plan() {
    let mut planned: std::collections::BTreeMap<&str, bool> = Default::default();
    let mut wrong = Vec::new();
    for line in API_TEST_PLAN.lines() {
        let line = line.split('#').next().unwrap().trim();
        if line.is_empty() {
            continue;
        }
        let Some((id, plan)) = line.split_once(' ') else {
            wrong.push(format!("`{line}` names no class"));
            continue;
        };
        let (class, marks) = plan.split_once(',').unwrap_or((plan, ""));
        let public = marks.split(',').any(|mark| mark == "public");
        if planned.insert(id, public).is_some() {
            wrong.push(format!("{id} has two lines"));
        }
        if !["all", "last", "sweep"].contains(&class) {
            wrong.push(format!("{id}: no class `{class}`"));
        }
        for mark in marks.split(',').filter(|m| !m.is_empty()) {
            if !["must", "public", "admin", "owner", "own", "404", "410"].contains(&mark) {
                wrong.push(format!("{id}: no mark `{mark}`"));
            }
        }
    }
    let doc: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();
    for item in doc["paths"].as_object().unwrap().values() {
        for op in item.as_object().unwrap().values() {
            let Some(id) = op["operationId"].as_str() else {
                continue;
            };
            let public = op["security"].as_array().is_none_or(Vec::is_empty);
            match planned.remove(id) {
                Some(said) if said == public => {}
                Some(_) => wrong.push(format!(
                    "{id}: the document and the mark `public` do not agree"
                )),
                None => wrong.push(format!("{id} has no line: give it a class")),
            }
        }
    }
    wrong.extend(planned.keys().map(|id| format!("{id} is no operation")));
    assert!(
        wrong.is_empty(),
        "deploy/kind/api-test/operations.txt: {wrong:#?}"
    );
}

/// The summary is the title of the operation's page in the API reference, and
/// of its result in the docs search. A doc comment without a short first
/// paragraph becomes one whole; the rest belongs in the description.
#[test]
fn every_operation_has_a_short_title() {
    let doc: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();
    let mut long = Vec::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (method, operation) in item.as_object().unwrap() {
            if operation.get("responses").is_none() {
                continue;
            }
            let title = operation["summary"].as_str().unwrap_or_default();
            if title.is_empty() || title.chars().count() > 80 {
                long.push(format!("{method} {path}: {title:?}"));
            }
        }
    }
    assert!(
        long.is_empty(),
        "start the handler's doc comment with a title of at most 80 characters, then a blank line:\n{}",
        long.join("\n")
    );
}
