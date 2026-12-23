//! `scarab-server config check` (ADR-0101 §5): what a start with this
//! configuration would do to the Environments, Policies and forge
//! connections the configuration owns, and what would refuse it. The Helm
//! chart runs it before an upgrade, while the old servers still run.

use std::time::Duration;

use scarab_db_postgres::PostgresDb;
use scarab_engine::Clock;
use scarab_forge::{DeclaredConnection, DeclaredConnectionStore, DeclaredPlan};
use scarab_org_settings::{Comparison, OrgSettings};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::base::clock::SystemClock;
use crate::base::config::{
    connections_without_credentials, org_settings_from_env, Cli, ConfigError,
};
use crate::base::forge::connections_config::declared_connection;
use crate::serve::boot::without_settings;

/// How long the database is tried: a short restart is waited out. The
/// chart's Job allows more.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

/// What a check found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Checked {
    /// What would happen, one line each.
    pub notes: Vec<String>,
    /// Why the check fails, one line each; empty when it passes.
    pub failures: Vec<String>,
}

/// Run the check, print it, and return the exit code: 0 when it passes, 1
/// when it fails.
pub async fn run(cli: &Cli) -> i32 {
    let env = |k: &str| std::env::var(k).ok();
    let now_ms = SystemClock.now().await.0;
    let checked = check(&env, cli.database_url.as_deref(), CONNECT_TIMEOUT, now_ms).await;
    for line in &checked.notes {
        println!("{line}");
    }
    for line in &checked.failures {
        println!("REFUSED: {line}");
    }
    if checked.failures.is_empty() {
        println!("The configuration passes.");
        return 0;
    }
    println!(
        "The configuration is refused ({} above). Nothing was changed.",
        checked.failures.len()
    );
    1
}

/// Compare the configuration in `env` with the database at `database_url`.
/// Writes nothing, never migrates, and takes no lock a server waits for.
/// `reach` is how long a database that refuses connections is tried again.
pub async fn check(
    env: &impl Fn(&str) -> Option<String>,
    database_url: Option<&str>,
    reach: Duration,
    now_ms: i64,
) -> Checked {
    let mut out = Checked::default();
    let settings = out.read(org_settings_from_env(env));
    let connections = out.read(connections_without_credentials(env));
    let (Some(settings), Some(connections)) = (settings, connections) else {
        return out;
    };
    let connections: Vec<DeclaredConnection> =
        connections.iter().map(declared_connection).collect();
    let connected = count(connections.len(), "forge connection", "forge connections");
    out.notes.push(match &settings {
        Some(settings) => format!(
            "The configuration has {}, {} and {connected}.",
            count(settings.environments.len(), "Environment", "Environments"),
            count(settings.policies.len(), "Policy", "Policies"),
        ),
        None => format!("The configuration has no org settings, and {connected}."),
    });
    match open(database_url, reach).await {
        Err(Unopened::NotCompared(why)) => out.not_compared(&why),
        Err(Unopened::Refused(why)) => out.failures.push(why),
        Ok(db) => {
            if let Err(why) = out
                .compare(&db, settings.as_ref(), &connections, now_ms)
                .await
            {
                out.failures.push(format!(
                    "the database could not be read: {}",
                    one_line(&why)
                ));
            }
        }
    }
    out
}

/// Why there is no database to compare with.
enum Unopened {
    NotCompared(String),
    /// A server would not start with it either.
    Refused(String),
}

async fn open(url: Option<&str>, reach: Duration) -> Result<PostgresDb, Unopened> {
    let Some(url) = url.filter(|u| !u.trim().is_empty()) else {
        return Err(Unopened::NotCompared("there is no database URL".into()));
    };
    let options: PgConnectOptions = url
        .parse()
        .map_err(|e| Unopened::Refused(format!("SCARAB_DATABASE_URL cannot be read: {e}")))?;
    PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(reach)
        .connect_with(options)
        .await
        .map(PostgresDb::with_pool)
        .map_err(|e| {
            let why = one_line(&e.to_string());
            Unopened::NotCompared(format!("the database cannot be reached ({why})"))
        })
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl Checked {
    /// What was read, or its error as a failure: the text without the start
    /// refusal around it.
    fn read<T>(&mut self, read: Result<T, ConfigError>) -> Option<T> {
        match read {
            Ok(value) => Some(value),
            Err(ConfigError::InvalidOrgSettings(why) | ConfigError::InvalidConnections(why)) => {
                self.failures.push(one_line(&why));
                None
            }
            Err(e) => {
                self.failures.push(one_line(&e.to_string()));
                None
            }
        }
    }

    fn not_compared(&mut self, why: &str) {
        self.notes.push(format!(
            "NOT COMPARED: {why}. Only the configuration was read, so a server can still refuse \
             to start because of what its database holds."
        ));
    }

    async fn compare(
        &mut self,
        db: &PostgresDb,
        settings: Option<&OrgSettings>,
        connections: &[DeclaredConnection],
        now_ms: i64,
    ) -> Result<(), String> {
        let nothing = OrgSettings::default();
        let Some(items) = db
            .plan_chart_items(settings.unwrap_or(&nothing), connections, now_ms)
            .await
            .map_err(|e| e.to_string())?
        else {
            self.not_compared(
                "the database has no Scarab tables, or those of a version too old to compare with",
            );
            return Ok(());
        };
        let plan = db
            .plan_declared(connections)
            .await
            .map_err(|e| e.to_string())?;
        self.connections(&plan);
        match settings {
            Some(_) => self.items(&items),
            None => self.notes.extend(without_settings(&items)),
        }
        Ok(())
    }

    fn connections(&mut self, plan: &DeclaredPlan) {
        self.failures
            .extend(plan.refused.iter().map(ToString::to_string));
        for (what, ids) in [
            ("is created", &plan.created),
            (
                "moves to another host: its webhook secret is replaced and its webhooks are \
                 registered there",
                &plan.rehosted,
            ),
            (
                "is no longer in the configuration: it stays, and can be edited in Settings",
                &plan.released,
            ),
        ] {
            for id in ids {
                self.notes.push(format!("Forge connection `{id}` {what}."));
            }
        }
    }

    fn items(&mut self, items: &Comparison) {
        self.failures.extend(items.check_failures());
        for (what, changes) in [
            ("is created", &items.created),
            ("is taken over from the UI", &items.taken_over),
            ("changes", &items.changed),
        ] {
            for c in changes {
                self.notes.push(format!("{} {what}.", c.key));
            }
        }
        for (key, _) in &items.released {
            self.notes.push(format!(
                "{key} is no longer in the configuration: it keeps its settings, and can be \
                 edited in the UI."
            ));
        }
        self.notes.extend(items.left_waiting());
        for e in items.edited_outside.iter().filter(|e| e.accepted) {
            self.notes.push(e.to_string());
        }
        for w in &items.waiting {
            self.notes.push(format!(
                "{}: the approver `{}` ({}) of Environment `{}` is not known in the org yet, so \
                 nobody can approve through it.",
                w.org,
                w.approver.name,
                w.approver.kind.as_str().replace('_', " "),
                w.environment,
            ));
        }
        for line in &items.missing {
            self.notes.push(format!("{line}."));
        }
        if items.is_empty() {
            self.notes
                .push("The Environments and Policies are as the configuration says.".into());
        }
    }
}
