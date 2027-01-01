//! `scarab config export <org>`: an org's settings as YAML, to keep in git
//! and compare over time (git-bug 6eab080).
//!
//! It reads the endpoints the web UI reads, as the caller, so it shows what
//! the caller may see and no more. Nothing reads the file back: the format
//! says what a setting is, not how to apply it.
//!
//! Two rules decide the output. It never looks complete when it is not:
//! `complete` and `not_read` open the file, a kind that could not be read has
//! no key (an empty one is `[]`), and a partial export exits 3. And two
//! exports of the same settings are the same bytes: no times, no people who
//! made a change, no runtime state, and every list in its own order.

mod chart;
mod shape;

use std::collections::BTreeMap;

use clap::{Args, Subcommand};
use scarab_pipeline::url_path_segment;
use serde_json::Value;

use crate::security::{print_server_file, sanitize, Api, Conn, GetFailure};
use shape::{Node, Printer, Shape};

/// The exit code when something was not read and the rest was printed.
const PARTIAL: i32 = 3;

const HEADER: &str = "\
# A snapshot for reading and comparing. Scarab has no command that reads this file.
# Each part is read with its own request, so a change made during the export can
# show in one part and not in another. `withheld: true` stands for a value that
# is there and is not printed.
";

/// What an org has beside the parts below, and where it is instead.
const NOT_EXPORTED: &[&str] = &[
    "members, roles and API tokens",
    "environment maintainers",
    "passkeys and step-up settings",
    "forge connections, GitHub Apps and the list of repositories",
    "the values of secrets, and secrets that only a repository sets",
    "settings of the server, which its Helm values hold",
];

const SIGNED_OUT: &str = "the server no longer accepts the credential";

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print an org's settings as YAML, for reading and comparing.
    ///
    /// Reads what you may read: an org admin gets every part. A part that
    /// could not be read is listed under `not_read`, and the exit code is
    /// then 3. Secrets are printed by name only. With `--chart`, prints the
    /// Environments and Policies as Helm values instead.
    Export(ExportArgs),
    /// Print what the repositories of an org set differently from it, as CSV.
    ///
    /// For whoever reads the org; the names of secrets and cloud identities
    /// are in it for an org admin only. The server records each file as a
    /// security event.
    Differences(DifferencesArgs),
}

#[derive(Debug, Args)]
pub struct DifferencesArgs {
    /// The org.
    org: String,
    /// Only this repository.
    #[arg(long)]
    repository: Option<String>,
    #[command(flatten)]
    conn: Conn,
}

async fn differences(args: DifferencesArgs) -> i32 {
    let mut path = format!(
        "/v1/orgs/{}/repository-differences?format=csv",
        url_path_segment(&args.org)
    );
    if let Some(repository) = &args.repository {
        path.push_str(&format!("&repository={}", url_path_segment(repository)));
    }
    print_server_file(&args.conn, &path, Some("end_of_differences")).await
}

#[derive(Debug, Args)]
pub struct ExportArgs {
    /// The org.
    org: String,
    /// Print the values of plugins' `config`. Without it, only the keys:
    /// nothing checks that they hold no secret.
    #[arg(long)]
    include_plugin_config: bool,
    /// Print the other values an admin writes freely: cloud identities'
    /// settings, Environments' descriptions, the reasons of library yanks,
    /// and the paths of plugins' base URLs. Nothing checks that they hold no
    /// secret.
    #[arg(long)]
    include_free_form: bool,
    /// Export an org with nothing set. Without it that is an error, since a
    /// server answers the same for an org that does not exist.
    #[arg(long)]
    allow_empty: bool,
    /// Print the org's Environments and Policies as Helm values, under
    /// `scarab.orgSettings`, each with `take_over: true`: with them in the
    /// values the chart owns those items. Descriptions are printed. Prints
    /// nothing when a part of them cannot be read.
    #[arg(long, conflicts_with_all = ["include_plugin_config", "include_free_form"])]
    chart: bool,
    #[command(flatten)]
    conn: Conn,
}

pub async fn run(cmd: ConfigCommand) -> i32 {
    match cmd {
        ConfigCommand::Export(args) if args.chart => {
            Export::new(&args).print_for_chart(args.allow_empty).await
        }
        ConfigCommand::Export(args) => Export::new(&args).print_snapshot(args.allow_empty).await,
        ConfigCommand::Differences(args) => differences(args).await,
    }
}

/// Why a part has no key in the file, or is not all there.
#[derive(Debug, Clone)]
enum NotRead {
    Forbidden,
    /// The server has no such setting, so nothing is missing from the file.
    NotConfigured,
    Failed(String),
    UnknownFields(Vec<String>),
    /// The credential is refused, with the server's answer.
    NotSignedIn(String),
}

impl NotRead {
    fn node(&self, part: &str) -> Node {
        let (reason, detail) = match self {
            NotRead::Forbidden => ("forbidden", None),
            NotRead::NotConfigured => ("not_configured", None),
            NotRead::Failed(why) => ("failed", Some(Node::text(why))),
            NotRead::NotSignedIn(_) => ("failed", Some(Node::text(SIGNED_OUT))),
            NotRead::UnknownFields(fields) => (
                "unknown_fields",
                Some(Node::List(fields.iter().map(Node::text).collect())),
            ),
        };
        let mut out = vec![
            ("part".to_string(), Node::text(part)),
            ("reason".to_string(), Node::text(reason)),
        ];
        out.extend(detail.map(|d| ("detail".to_string(), d)));
        Node::Map(out)
    }

    fn is_missing(&self) -> bool {
        !matches!(self, NotRead::NotConfigured)
    }

    /// The reason as a message says it.
    fn said(&self) -> String {
        match self {
            NotRead::Forbidden => "you may not read it".to_string(),
            NotRead::NotConfigured => "the server does not have it".to_string(),
            NotRead::UnknownFields(fields) => format!(
                "the server sent fields this version of the CLI does not know: {}",
                fields.join(", ")
            ),
            NotRead::Failed(why) => why.clone(),
            NotRead::NotSignedIn(_) => SIGNED_OUT.to_string(),
        }
    }
}

type Read<T> = Result<T, NotRead>;

/// Whether a 404 with this body is the server's: a handler's `not found`, or
/// the JSON it answers for a path it has no route for (an older server). Any
/// other one, such as a proxy's page, says nothing about the setting.
fn is_the_servers_not_found(body: &str) -> bool {
    body == "not found"
        || serde_json::from_str::<Value>(body)
            .is_ok_and(|v| v["code"] == "not_found" && v["message"].is_string())
}

fn rows(answer: Value) -> Read<Vec<Value>> {
    match answer {
        Value::Array(rows) => Ok(rows),
        _ => Err(NotRead::Failed("the answer is not a list".into())),
    }
}

struct Export {
    api: Api,
    /// `/v1/orgs/<org>`.
    base: String,
    org: String,
    print: Printer,
    parts: Vec<(&'static str, Node)>,
    not_read: Vec<(&'static str, NotRead)>,
}

impl Export {
    fn new(args: &ExportArgs) -> Self {
        Self {
            api: Api::new(&args.conn.server, &args.conn.token),
            base: format!("/v1/orgs/{}", url_path_segment(&args.org)),
            org: args.org.clone(),
            print: Printer::new(args.include_plugin_config, args.include_free_form),
            parts: Vec::new(),
            not_read: Vec::new(),
        }
    }

    async fn get(&self, path: &str) -> Read<Value> {
        self.api.try_get_json(path).await.map_err(|f| match f {
            GetFailure::Status(401, body) => NotRead::NotSignedIn(body),
            GetFailure::Status(403, _) => NotRead::Forbidden,
            GetFailure::Status(404, body) if is_the_servers_not_found(&body) => {
                NotRead::NotConfigured
            }
            GetFailure::Status(404, _) => NotRead::Failed(
                "a 404 that is not Scarab's own: something in front of the server may have \
                 answered"
                    .into(),
            ),
            // The status only: an answer can carry anything.
            GetFailure::Status(status, _) => {
                NotRead::Failed(format!("the server answered {status}"))
            }
            // The reason names the server's address, so it is not for the file.
            GetFailure::Transport(why) => {
                eprintln!("warning: {}", sanitize(&why));
                NotRead::Failed("no answer that could be read".into())
            }
        })
    }

    /// A read for one thing another answer named. Not found then means that
    /// it was deleted meanwhile, not that the server has no such setting.
    async fn get_named(&self, name: &str, path: &str) -> Read<Value> {
        self.org_get(path).await.map_err(|why| match why {
            NotRead::NotConfigured => NotRead::Failed(format!(
                "`{name}` was not found: it was deleted during the export"
            )),
            why => why,
        })
    }

    async fn org_get(&self, path: &str) -> Read<Value> {
        self.get(&format!("{}{path}", self.base)).await
    }

    /// A list the org has at `path`.
    async fn org_list(&self, path: &str) -> Read<Vec<Value>> {
        rows(self.org_get(path).await?)
    }

    /// Put `part` in the file, or say why it is not there. One value that
    /// does not read back from the YAML costs its part, not the file.
    fn add(&mut self, part: &'static str, read: Read<Node>) {
        let unknown = self.print.take_unknown();
        let read = read.and_then(|node| match node.to_yaml() {
            Ok(_) => Ok(node),
            Err(_) => Err(NotRead::Failed("a value cannot be written as YAML".into())),
        });
        match read {
            Ok(node) => {
                self.parts.push((part, node));
                if !unknown.is_empty() {
                    self.not_read
                        .push((part, NotRead::UnknownFields(unknown.into_iter().collect())));
                }
            }
            Err(why) => self.not_read.push((part, why)),
        }
    }

    async fn list(&mut self, part: &'static str, path: &str, shape: &Shape) -> Read<Vec<Value>> {
        let read = self.org_list(path).await;
        let node = read
            .clone()
            .map(|items| self.print.each(shape, &Value::Array(items)));
        self.add(part, node);
        read
    }

    async fn one(&mut self, part: &'static str, path: &str, shape: &Shape) {
        let node = self
            .org_get(path)
            .await
            .map(|v| self.print.object(shape, &v));
        self.add(part, node);
    }

    /// One read for each item of `of` at `path(name)`, printed as
    /// `{<label>: <name>, <printed>: [...]}`. An item with nothing to print
    /// is left out; one that cannot be read costs the part.
    async fn per_item(
        &mut self,
        of: &Read<Vec<Value>>,
        (label, printed): (&str, &str),
        shape: &Shape,
        path: impl Fn(&str) -> String,
        keep: impl Fn(&Value) -> bool,
    ) -> Read<Node> {
        let items = of.clone()?;
        let mut out = Vec::new();
        for item in &items {
            let name = item["name"].as_str().unwrap_or_default();
            let mut rows = rows(self.get_named(name, &path(&url_path_segment(name))).await?)?;
            rows.retain(&keep);
            if rows.is_empty() {
                continue;
            }
            let rows = self.print.each(shape, &Value::Array(rows));
            out.push(Node::Map(vec![
                (label.to_string(), Node::text(name)),
                (printed.to_string(), rows),
            ]));
        }
        Ok(Node::sorted(out))
    }

    async fn environments(&mut self) {
        let environments = self
            .list("environments", "/environments", &shape::ENVIRONMENT)
            .await;
        let read = self
            .per_item(
                &environments,
                ("environment", "projects"),
                &shape::ENVIRONMENT_PROJECT,
                |env| format!("/environments/{env}/projects"),
                |row| !row["overlay"].is_null() || !row["privilege_grant"].is_null(),
            )
            .await;
        self.add("environment_projects", read);
    }

    async fn policies(&mut self) {
        let _ = self.list("policies", "/policies", &shape::POLICY).await;
        let read = self.project_policies().await.map(|policies| {
            let mut projects: BTreeMap<String, Vec<Value>> = BTreeMap::new();
            for p in policies {
                let project = p["project"].as_str().unwrap_or_default().to_string();
                projects.entry(project).or_default().push(p);
            }
            let projects = projects.into_iter().map(|(project, policies)| {
                Node::Map(vec![
                    ("project".to_string(), Node::text(project)),
                    (
                        "policies".to_string(),
                        self.print.each(&shape::POLICY, &Value::Array(policies)),
                    ),
                ])
            });
            Node::List(projects.collect())
        });
        self.add("project_policies", read);
    }

    /// The Policies of every Project, those of a repository that is no
    /// longer connected included. The server lists them since 0.28.0; an
    /// older one has them and not the list, so they are missing then.
    async fn project_policies(&self) -> Read<Vec<Value>> {
        self.org_list("/project-policies")
            .await
            .map_err(|why| match why {
                NotRead::NotConfigured => {
                    NotRead::Failed("the server is older than 0.28.0 and cannot list them".into())
                }
                why => why,
            })
    }

    /// What `--chart` prints, all of it or why not. A field this version
    /// does not know could be a setting the values would miss.
    async fn chart_items(&mut self) -> Result<chart::Items, (&'static str, NotRead)> {
        let mut items = chart::Items::default();
        let at = |part: &'static str| move |why: NotRead| (part, why);
        let environments = self
            .org_list("/environments")
            .await
            .map_err(at("environments"))?;
        for env in environments {
            let name = env["name"].as_str().unwrap_or_default();
            let path = format!("/environments/{}/projects", url_path_segment(name));
            let projects = match self.get_named(name, &path).await {
                Ok(answer) => rows(answer),
                Err(why) => Err(why),
            }
            .map_err(at("environment_projects"))?;
            self.print.object(&shape::ENVIRONMENT, &env);
            for project in &projects {
                self.print.object(&shape::ENVIRONMENT_PROJECT, project);
            }
            items.environments.push((env, projects));
        }
        items.policies = self.org_list("/policies").await.map_err(at("policies"))?;
        items.project_policies = self
            .project_policies()
            .await
            .map_err(at("project_policies"))?;
        for policy in items.policies.iter().chain(&items.project_policies) {
            self.print.object(&shape::POLICY, policy);
        }
        let unknown = self.print.take_unknown();
        if unknown.is_empty() {
            Ok(items)
        } else {
            let fields = unknown.into_iter().collect();
            Err(("the org's settings", NotRead::UnknownFields(fields)))
        }
    }

    async fn libraries(&mut self) {
        let libraries = self.org_get("/libraries").await;
        let node = libraries
            .clone()
            .map(|v| self.print.object(&shape::LIBRARIES, &v));
        self.add("libraries", node);
        let read = match libraries {
            Ok(v) => self.library_permissions(&v["installations"]).await,
            Err(why) => Err(why),
        };
        self.add("library_permissions", read);
    }

    /// What each installed library asks for and what the org gave it, which
    /// only the answer for one installation has.
    async fn library_permissions(&mut self, installations: &Value) -> Read<Node> {
        let mut out = Vec::new();
        for library in installations.as_array().into_iter().flatten() {
            let name = library["name"].as_str().unwrap_or_default();
            let id = url_path_segment(library["id"].as_str().unwrap_or_default());
            let one = self
                .get_named(name, &format!("/library-installations/{id}"))
                .await?;
            let permissions = &one["permissions"];
            if permissions.is_null() {
                return Err(NotRead::Failed(format!(
                    "the server cannot read the installed file of `{name}`"
                )));
            }
            out.push(Node::Map(vec![
                ("library".into(), Node::text(name)),
                (
                    "permissions".into(),
                    self.print.object(&shape::LIBRARY_PERMISSIONS, permissions),
                ),
            ]));
        }
        Ok(Node::sorted(out))
    }

    async fn plugins(&mut self) {
        let mut plugins = self.org_list("/plugins").await;
        let mut unreadable = Vec::new();
        for plugin in plugins.iter_mut().flatten() {
            if !plugin["unreadable"].is_null() {
                unreadable.push(plugin["name"].as_str().unwrap_or_default().to_string());
                // Sent empty, which it may not be.
                if let Some(fields) = plugin.as_object_mut() {
                    fields.remove("config");
                }
            }
        }
        let node = plugins
            .clone()
            .map(|p| self.print.each(&shape::PLUGIN, &Value::Array(p)));
        self.add("plugins", node);
        if !unreadable.is_empty() {
            unreadable.sort_unstable();
            let why = format!(
                "the server cannot read the config of: {}",
                unreadable.join(", ")
            );
            self.not_read.push(("plugins", NotRead::Failed(why)));
        }

        let read = self
            .per_item(
                &plugins,
                ("plugin", "slots"),
                &shape::PLUGIN_CONNECTION_SLOT,
                |plugin| format!("/plugins/{plugin}/connections"),
                |slot| {
                    slot["connections"]
                        .as_array()
                        .is_some_and(|c| !c.is_empty())
                },
            )
            .await;
        self.add("plugin_connections", read);
        let bound = |v: &Value| !v["binding"].is_null();
        let read = self
            .per_item(
                &plugins,
                ("plugin", "slots"),
                &shape::PLUGIN_LINK,
                |plugin| format!("/plugins/{plugin}/links"),
                |slot| {
                    bound(slot)
                        || slot["connections"]
                            .as_array()
                            .is_some_and(|c| c.iter().any(bound))
                },
            )
            .await;
        self.add("plugin_links", read);
    }

    async fn secrets(&mut self) {
        let read = self
            .org_get("/secrets/matrix")
            .await
            .map(|matrix| secrets(&mut self.print, &matrix));
        self.add("secrets", read);
    }

    fn signed_out(&self) -> Option<&str> {
        self.not_read.iter().find_map(|(_, why)| match why {
            NotRead::NotSignedIn(body) => Some(body.as_str()),
            _ => None,
        })
    }

    /// Whether nothing that was read holds anything an admin made.
    fn nothing_set(&self) -> bool {
        const LISTS: &[&str] = &[
            "environments",
            "policies",
            "groups",
            "forge_groups",
            "cloud_identities",
            "plugins",
            "secrets",
        ];
        self.parts.iter().all(|(part, node)| match *part {
            "libraries" => matches!(node, Node::Map(lists)
                if lists.iter().all(|(_, list)| list.is_empty_list())),
            part if LISTS.contains(&part) => node.is_empty_list(),
            _ => true,
        })
    }

    fn document(self) -> Vec<(String, Node)> {
        let complete = !self.not_read.iter().any(|(_, why)| why.is_missing());
        let mut out = vec![
            ("format".into(), Node::text("scarab-config-snapshot/1")),
            ("org".into(), Node::text(&self.org)),
            ("complete".into(), Node::Json(Value::Bool(complete))),
            (
                "not_read".into(),
                Node::List(
                    self.not_read
                        .iter()
                        .map(|(part, why)| why.node(part))
                        .collect(),
                ),
            ),
            (
                "not_exported".into(),
                Node::List(NOT_EXPORTED.iter().copied().map(Node::text).collect()),
            ),
        ];
        out.extend(self.parts.into_iter().map(|(k, v)| (k.to_string(), v)));
        out
    }
}

/// The org's secrets by name: where each has a value, and which repositories
/// set one of their own in front of it. A name with no value anywhere is
/// left out.
fn secrets(print: &mut Printer, matrix: &Value) -> Node {
    // Names the fields this does not know; prints nothing.
    print.object(&shape::SECRET_MATRIX, matrix);
    let mut out = Vec::new();
    for row in matrix["keys"].as_array().into_iter().flatten() {
        let Node::Map(mut fields) = print.object(&shape::SECRET_ROW, row) else {
            continue;
        };
        let mut org_default = false;
        let mut environments = Vec::new();
        let status: BTreeMap<String, Value> = object(&row["status"]);
        for (column, status) in status {
            match status.as_str() {
                Some("set") if column.is_empty() => org_default = true,
                Some("set") => environments.push(Node::text(column)),
                Some("inherited" | "unset") => {}
                _ => print.note_unknown("OrgSecretMatrixRow.status".into()),
            }
        }
        let mut own = Vec::new();
        for (column, repositories) in object(&row["repos_with_own"]) {
            let mut names: Vec<&str> = repositories
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if names.is_empty() {
                continue;
            }
            names.sort_unstable();
            let mut entry = Vec::new();
            if !column.is_empty() {
                entry.push(("environment".to_string(), Node::text(column)));
            }
            entry.push((
                "repositories".to_string(),
                Node::List(names.into_iter().map(Node::text).collect()),
            ));
            own.push(Node::Map(entry));
        }
        if !org_default && environments.is_empty() && own.is_empty() {
            continue;
        }
        fields.extend([
            ("org_default".into(), Node::Json(Value::Bool(org_default))),
            ("environments".into(), Node::List(environments)),
            ("set_by_repositories".into(), Node::List(own)),
        ]);
        out.push(Node::Map(fields));
    }
    Node::sorted(out)
}

/// The entries of an object, by key; none for any other value.
fn object(v: &Value) -> BTreeMap<String, Value> {
    v.as_object()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

const CHART_HEADER: &str = "\
# Environments and Policies of one org as Helm values. In your values, each org
# has one entry under scarab.orgSettings. `take_over: true` hands an item that
# exists in the UI to the chart.
";

impl Export {
    /// The whole of the command without `--chart`; the exit code.
    async fn print_snapshot(mut self, allow_empty: bool) -> i32 {
        self.environments().await;
        if let Some(body) = self.signed_out() {
            crate::security::print_failure("config export", self.api.base(), 401, body);
            return 1;
        }
        self.policies().await;
        self.one(
            "fork_run_approval",
            "/security/fork-run-approval",
            &shape::FORK_RUN_APPROVAL,
        )
        .await;
        let _ = self.list("groups", "/groups", &shape::GROUP).await;
        let _ = self
            .list("forge_groups", "/forge-groups", &shape::FORGE_GROUP)
            .await;
        self.libraries().await;
        let _ = self
            .list(
                "cloud_identities",
                "/cloud-identities",
                &shape::CLOUD_IDENTITY,
            )
            .await;
        self.plugins().await;
        let _ = self
            .list(
                "oauth_client_metadata_hosts",
                "/oauth/client-metadata-hosts",
                &shape::METADATA_HOST,
            )
            .await;
        self.one(
            "oauth_loopback_redirects",
            "/oauth/loopback-redirects",
            &shape::LOOPBACK,
        )
        .await;
        self.one(
            "leak_check_limits",
            "/security/leak-checks",
            &shape::LEAK_CHECKS,
        )
        .await;
        self.secrets().await;

        let org = sanitize(&self.org);
        for (part, why) in self.not_read.iter().filter(|(_, why)| why.is_missing()) {
            eprintln!("warning: {part} is not complete: {}", sanitize(&why.said()));
        }
        if self.parts.is_empty() {
            eprintln!("error: nothing of the org `{org}` could be read");
            return 1;
        }
        if self.nothing_set() && !allow_empty {
            eprintln!(
            "error: nothing is set in an org `{org}`: check the name, or pass --allow-empty to \
             export it as it is"
        );
            return 1;
        }
        let missing = self.not_read.iter().any(|(_, why)| why.is_missing());
        let text = match Node::Map(self.document()).to_yaml() {
            Ok(text) => text,
            Err(why) => {
                eprintln!("error: the snapshot cannot be written as YAML: {why}");
                return 1;
            }
        };
        match print_file(HEADER, &text) {
            0 if missing => PARTIAL,
            code => code,
        }
    }

    /// The whole of `--chart`; the exit code.
    async fn print_for_chart(mut self, allow_empty: bool) -> i32 {
        let items = match self.chart_items().await {
            Ok(items) => items,
            Err((_, NotRead::NotSignedIn(body))) => {
                crate::security::print_failure("config export", self.api.base(), 401, &body);
                return 1;
            }
            Err((part, why)) => {
                eprintln!(
                    "error: nothing is printed, because {part} could not be read whole: {}",
                    sanitize(&why.said())
                );
                return 1;
            }
        };
        if items.is_empty() && !allow_empty {
            eprintln!(
                "error: an org `{}` has no Environment and no Policy: check the name, or pass \
             --allow-empty to print its empty entry",
                sanitize(&self.org)
            );
            return 1;
        }
        for lost in items.lost_groups() {
            eprintln!(
                "warning: an approver of the Environment {} is a group that no longer exists, so \
             nobody can approve through it; name another in the values",
                sanitize(&lost)
            );
        }
        match items.values(&self.org) {
            Ok(text) => print_file(CHART_HEADER, &text),
            Err(why) => {
                eprintln!(
                    "error: the settings cannot be written as values the server accepts: {}",
                    sanitize(&why)
                );
                1
            }
        }
    }
}

/// The exit code: 0, or 1 when stdout did not take it all.
fn print_file(header: &str, text: &str) -> i32 {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    match out
        .write_all(header.as_bytes())
        .and_then(|()| out.write_all(text.as_bytes()))
        .and_then(|()| out.flush())
    {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("error: writing the export to stdout: {why}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the server's own 404 means that it lacks the setting. Mutation
    /// killed: any 404 read as `not_configured`, which keeps `complete: true`.
    #[test]
    fn only_the_servers_own_404_is_not_configured() {
        for body in [
            "not found",
            r#"{"code":"not_found","message":"no API route for GET /v1/orgs/acme/groups"}"#,
        ] {
            assert!(is_the_servers_not_found(body), "{body}");
        }
        for body in [
            "",
            "404 page not found\n",
            "default backend - 404",
            "<html><head><title>404 Not Found</title></head></html>",
            r#"{"message":"no Route matched with those values"}"#,
        ] {
            assert!(!is_the_servers_not_found(body), "{body}");
        }
    }
}
