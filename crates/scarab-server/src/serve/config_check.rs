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
    connections_without_credentials, org_settings_from_env, Cli, ConfigError, DepotExpiry,
};
use crate::base::forge::connections_config::{declared_connection, without_connections};
use crate::serve::boot::without_settings;

/// How long the database is tried: a short restart is waited out. The
/// chart's Job allows more.
const REACH: Duration = Duration::from_secs(30);

/// How long one try may take, and the wait before the next.
const ONE_TRY: Duration = Duration::from_secs(5);
const BETWEEN_TRIES: Duration = Duration::from_secs(1);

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
pub async fn run(cli: &Cli, must_compare: bool) -> i32 {
    let env = |k: &str| std::env::var(k).ok();
    let now_ms = SystemClock.now().await.0;
    let database = Database {
        url: cli.database_url.as_deref(),
        reach: REACH,
        must_compare,
    };
    let checked = check(&env, &database, now_ms).await;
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

/// The database a check compares with.
pub struct Database<'a> {
    pub url: Option<&'a str>,
    /// How long one that cannot be reached is tried again.
    pub reach: Duration,
    /// Whether the check fails when there is nothing it can compare with.
    pub must_compare: bool,
}

/// Compare the configuration in `env` with `database`. Writes nothing, never
/// migrates, and takes no lock a server waits for.
pub async fn check(
    env: &impl Fn(&str) -> Option<String>,
    database: &Database<'_>,
    now_ms: i64,
) -> Checked {
    let mut out = Checked::default();
    out.read(DepotExpiry::from_env(env));
    let settings = out.read(org_settings_from_env(env));
    let connections = out.read(connections_without_credentials(env));
    let (Some(settings), Some(connections)) = (settings, connections) else {
        return out;
    };
    let connections: Option<Vec<DeclaredConnection>> =
        connections.map(|specs| specs.iter().map(declared_connection).collect());
    let connected = match &connections {
        Some(declared) => count(declared.len(), "forge connection", "forge connections"),
        None => "no list of forge connections".to_string(),
    };
    out.notes.push(match &settings {
        Some(settings) => format!(
            "The configuration has {}, {} and {connected}.",
            count(settings.environments.len(), "Environment", "Environments"),
            count(settings.policies.len(), "Policy", "Policies"),
        ),
        None => format!("The configuration has no org settings, and {connected}."),
    });
    let compared = match open(database.url, database.reach).await {
        Err(why) => Err(why),
        Ok(db) => {
            out.compare(&db, settings.as_ref(), connections.as_deref(), now_ms)
                .await
        }
    };
    match compared {
        Ok(()) => {}
        Err(NoAnswer::Refused(why)) => out.failures.push(why),
        Err(NoAnswer::NotCompared { why, act }) if database.must_compare => out
            .failures
            .push(format!("nothing was compared: {why}. {act}")),
        Err(NoAnswer::NotCompared { why, .. }) => out.notes.push(format!(
            "NOT COMPARED: {why}. Only the configuration was read, so a server can still refuse \
             to start because of what its database holds."
        )),
    }
    out
}

/// Why nothing was compared.
enum NoAnswer {
    /// The configuration may be right: what stood in the way, and what to
    /// do about it when a comparison is needed.
    NotCompared { why: String, act: &'static str },
    /// A server would not start with it either.
    Refused(String),
}

impl NoAnswer {
    fn unreadable(why: impl ToString) -> Self {
        Self::Refused(format!(
            "the database could not be read: {}",
            one_line(&why.to_string())
        ))
    }
}

const NO_URL: &str = "Give the check the server's database URL: it reads `secrets.databaseUrl`, \
                      `secrets.existingSecret` and `scarab.extraEnv`. If the server gets it in \
                      another way, set `configCheck.enabled: false`";
const LOGIN_REFUSED: &str = "Correct the user, the password or the database name in the URL, or \
                             set `configCheck.enabled: false` to upgrade without the check";
const NO_CONNECTION: &str = "If the server that runs now reaches it, a NetworkPolicy may keep the \
                             check's Pod out: admit the Pods with the label \
                             `app.kubernetes.io/name: scarab-config-check` (its first part is \
                             `nameOverride`, if you set one), or set \
                             `configCheck.enabled: false` to upgrade without the check";
const TOO_OLD: &str = "Upgrade without `scarab.orgSettings` first, and add it in the next upgrade";

/// Connect, and try again until `reach` is over. A login that is refused is
/// not tried again.
async fn open(url: Option<&str>, reach: Duration) -> Result<PostgresDb, NoAnswer> {
    let Some(url) = url.filter(|u| !u.trim().is_empty()) else {
        return Err(NoAnswer::NotCompared {
            why: "there is no database URL".into(),
            act: NO_URL,
        });
    };
    let options: PgConnectOptions = url
        .parse()
        .map_err(|e| NoAnswer::Refused(format!("SCARAB_DATABASE_URL cannot be read: {e}")))?;
    let until = tokio::time::Instant::now() + reach;
    loop {
        let tried = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(ONE_TRY.min(reach))
            .connect_with(options.clone())
            .await;
        let e = match tried {
            Ok(pool) => return Ok(PostgresDb::with_pool(pool)),
            Err(e) => e,
        };
        if refuses_login(&e) {
            return Err(NoAnswer::NotCompared {
                why: format!(
                    "the database refuses the login ({})",
                    one_line(&e.to_string())
                ),
                act: LOGIN_REFUSED,
            });
        }
        if tokio::time::Instant::now() + BETWEEN_TRIES >= until {
            let why = match e {
                sqlx::Error::PoolTimedOut => "no answer in time".to_string(),
                e => one_line(&e.to_string()),
            };
            return Err(NoAnswer::NotCompared {
                why: format!("the database cannot be reached ({why})"),
                act: NO_CONNECTION,
            });
        }
        tokio::time::sleep(BETWEEN_TRIES).await;
    }
}

/// A wrong user or password (class 28), or a database that is not there.
fn refuses_login(e: &sqlx::Error) -> bool {
    let code = e.as_database_error().and_then(|e| e.code());
    code.is_some_and(|c| c.starts_with("28") || c == "3D000")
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

    async fn compare(
        &mut self,
        db: &PostgresDb,
        settings: Option<&OrgSettings>,
        connections: Option<&[DeclaredConnection]>,
        now_ms: i64,
    ) -> Result<(), NoAnswer> {
        let schema = db.schema_version().await.map_err(NoAnswer::unreadable)?;
        if schema.is_none() {
            self.notes.push(
                "The database has no Scarab tables yet: the server makes them, and nothing is in \
                 the way."
                    .into(),
            );
            return Ok(());
        }
        if let Some(newer) = db.newer_schema().await.map_err(NoAnswer::unreadable)? {
            return Err(NoAnswer::Refused(format!(
                "a newer Scarab has used this database (its migration {newer} is not in this \
                 image), and this one does not start on it. Upgrade to that version or a later \
                 one, or follow its \"To roll back\" steps in the changelog first."
            )));
        }
        let nothing = OrgSettings::default();
        let declared = connections.unwrap_or_default();
        let items = db
            .plan_chart_items(settings.unwrap_or(&nothing), declared, now_ms)
            .await
            .map_err(NoAnswer::unreadable)?
            .ok_or_else(|| NoAnswer::NotCompared {
                why: "the database is of a Scarab too old to compare with".into(),
                act: TOO_OLD,
            })?;
        let plan = db
            .plan_declared(declared)
            .await
            .map_err(NoAnswer::unreadable)?;
        match connections {
            Some(_) => self.connections(&plan),
            // What an empty list would release is what the configuration owns.
            None => self.notes.extend(without_connections(&plan.released)),
        }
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
