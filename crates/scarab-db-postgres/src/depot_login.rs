//! The Data Depot's own Postgres login (git-bug 39b9c85).
//!
//! Every step Pod can reach the Depot over the network, so it should not hold
//! the server's login, which can change users, roles and approvals. The
//! operator creates a login and names it; the server, which owns the tables,
//! gives it [`GRANTS`] after its migrations and takes away the rest. So a
//! release that adds a table for the Depot adds a line here, and the operator
//! does nothing.
//!
//! What counts is what the login can come to: its own rights, and those of
//! every role it may `SET ROLE` to. [`excess`] compares them with the list.

use crate::{db_err, release_migrate_lock, take_migrate_lock, PostgresDb};
use scarab_engine::DbError;
use sqlx::{Connection, PgConnection};

/// What the Depot does with each table, and nothing more: the table, the
/// privileges, and the columns if not all. The Depot's tests run with a login
/// that has only these.
///
/// Add a right in the release that needs it. Take one away a release after the
/// last Depot that uses it: during a rollout both versions run.
const GRANTS: &[(&str, &[&str], &[&str])] = &[
    ("depot_packs", READ_AND_WRITE, &[]),
    ("depot_pack_members", &["SELECT", "INSERT", "DELETE"], &[]),
    ("depot_drain_records", READ_AND_WRITE, &[]),
    ("depot_fence_writes", READ_AND_WRITE, &[]),
    ("depot_fence_borrows", &["INSERT"], &[]),
    ("depot_borrow_tracking_epoch", &["SELECT"], &[]),
    // Which Org a Run belongs to.
    ("runs", &["SELECT"], &["id", "tenant_org"]),
];

const READ_AND_WRITE: &[&str] = &["SELECT", "INSERT", "UPDATE", "DELETE"];

/// How often to try again when another session changed a table's catalog row
/// at the same moment (`TRUNCATE`, for one), which Postgres answers with
/// `tuple concurrently updated`, code XX000.
const TRIES: u32 = 5;

impl PostgresDb {
    /// Give `login` the rights the Data Depot needs, and take away every other
    /// right it was given on a table or sequence of the schema. In one
    /// transaction, so a Depot that is running never sees less.
    ///
    /// Refuses a login that does not exist, and one that can come to more than
    /// the list by a way this server does not take away.
    ///
    /// Call it after the last migration of the start. It takes the same lock:
    /// two servers that change the rights of one table at once make one of
    /// them fail.
    pub async fn grant_depot_login(&self, login: &str) -> Result<(), DbError> {
        let mut conn = self.pool().acquire().await.map_err(db_err)?;
        take_migrate_lock(&mut conn).await?;
        let mut granted = grant(&mut conn, login).await;
        for _ in 1..TRIES {
            if !matches!(&granted, Err(Failed::Concurrently(_))) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            granted = grant(&mut conn, login).await;
        }
        let unlocked = release_migrate_lock(&mut conn).await;
        if granted.is_err() || unlocked.is_err() {
            conn.close_on_drop();
        }
        granted.map_err(|failed| {
            DbError::Other(format!(
                "the Data Depot's database login {login:?} (SCARAB_DEPOT_DATABASE_LOGIN) {}",
                match failed {
                    Failed::Refused(why) => why,
                    Failed::Concurrently(e) => format!(
                        "could not get its rights, perhaps because another session keeps \
                         changing the tables: {e}"
                    ),
                    Failed::Query(e) => format!("could not get its rights: {e}"),
                }
            ))
        })
    }
}

enum Failed {
    /// The login is not one to give the Depot, and why.
    Refused(String),
    Concurrently(sqlx::Error),
    Query(sqlx::Error),
}

impl From<sqlx::Error> for Failed {
    fn from(e: sqlx::Error) -> Self {
        match &e {
            // An internal error, which has no code of its own and is said in the
            // server's language.
            sqlx::Error::Database(d) if d.code().as_deref() == Some("XX000") => {
                Self::Concurrently(e)
            }
            _ => Self::Query(e),
        }
    }
}

async fn grant(conn: &mut PgConnection, login: &str) -> Result<(), Failed> {
    let found: Option<String> =
        sqlx::query_scalar("SELECT quote_ident(rolname) FROM pg_roles WHERE rolname = $1")
            .bind(login)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(quoted) = found else {
        return Err(Failed::Refused(
            "does not exist. Create it: CREATE ROLE ... LOGIN PASSWORD '...'".into(),
        ));
    };

    let mut tx = conn.begin().await?;
    // Only what it was given on something this server may take it from. A table
    // of somebody else in the schema is not ours to change; if the login can
    // reach it, `excess` says so.
    let given: Vec<String> = sqlx::query_scalar(
        "SELECT format('REVOKE ALL ON %s %s FROM %s', \
                       CASE c.relkind WHEN 'S' THEN 'SEQUENCE' ELSE 'TABLE' END, \
                       c.oid::regclass, $2) \
         FROM pg_class c \
         WHERE c.relnamespace = quote_ident(current_schema())::regnamespace \
           AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') \
           AND pg_has_role(c.relowner, 'USAGE') \
           AND (EXISTS (SELECT 1 FROM aclexplode(c.relacl) g \
                        WHERE g.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1)) \
                OR EXISTS (SELECT 1 FROM pg_attribute a, aclexplode(a.attacl) g \
                           WHERE a.attrelid = c.oid \
                             AND g.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1))) \
         ORDER BY c.relname",
    )
    .bind(login)
    .bind(&quoted)
    .fetch_all(&mut *tx)
    .await?;
    let ours = GRANTS.iter().map(|(table, rights, columns)| {
        let columns = match columns {
            [] => String::new(),
            some => format!(" ({})", some.join(", ")),
        };
        format!(
            "GRANT {}{columns} ON {table} TO {quoted}",
            rights.join(", ")
        )
    });
    for statement in given.into_iter().chain(ours) {
        sqlx::query(&statement).execute(&mut *tx).await?;
    }

    if let Some(why) = excess(&mut tx, login).await? {
        return Err(Failed::Refused(why));
    }
    let (connects, uses): (bool, bool) = sqlx::query_as(
        "SELECT has_database_privilege($1, current_database(), 'CONNECT'), \
                has_schema_privilege($1, current_schema(), 'USAGE')",
    )
    .bind(login)
    .fetch_one(&mut *tx)
    .await?;
    if !connects || !uses {
        return Err(Failed::Refused(format!(
            "may not use this database. Run GRANT CONNECT ON DATABASE ... and GRANT USAGE ON \
             SCHEMA ... TO {quoted}"
        )));
    }
    tx.commit().await?;
    Ok(())
}

/// The first way in which `login`, or a role it may become, can do more than
/// [`GRANTS`]; `None` when there is none.
///
/// Read as "a role it may become" and not "has the rights of": a member
/// without `INHERIT` has none of them until it says `SET ROLE`.
async fn excess(db: &mut PgConnection, login: &str) -> Result<Option<String>, sqlx::Error> {
    // A superuser may become every role, the server's included.
    let role: Option<String> = sqlx::query_scalar(
        "SELECT CASE \
             WHEN r.rolname = current_user THEN 'has the rights of the server''s own login' \
             WHEN r.rolsuper THEN format('is or may become the superuser %I', r.rolname) \
             WHEN r.rolcreaterole THEN format('may create roles (CREATEROLE, as %I)', r.rolname) \
             WHEN r.rolreplication THEN format('may read the whole database (REPLICATION, as %I)', r.rolname) \
             ELSE format('may become %I, which reaches beyond the tables of this database', r.rolname) \
         END \
         FROM pg_roles r \
         WHERE pg_has_role($1, r.oid, 'MEMBER') \
           AND (r.rolname = current_user OR r.rolsuper OR r.rolcreaterole OR r.rolreplication \
                OR r.rolname IN ('pg_execute_server_program', 'pg_read_server_files', \
                                 'pg_write_server_files', 'pg_signal_backend', \
                                 'rds_replication')) \
         ORDER BY r.rolname <> current_user, NOT r.rolsuper, r.rolname LIMIT 1",
    )
    .bind(login)
    .fetch_optional(&mut *db)
    .await?;
    if let Some(role) = role {
        return Ok(Some(format!("{role}. Give the Depot a login without that")));
    }

    // Whoever can create a function beside the server's tables can have the
    // server run it: Postgres prefers one whose arguments fit better to its
    // own. One made earlier stays when the right is taken away. That goes for
    // every schema the server looks in, not only the one of its tables.
    let creates: Option<String> = sqlx::query_scalar(
        "SELECT CASE \
             WHEN bool_or(has_schema_privilege(r.oid, s, 'CREATE')) THEN format( \
                 'may create objects in the schema %1$I, and the server could be made to run \
them. Before Postgres 15 everybody may. Run GRANT CREATE ON SCHEMA %1$I TO %2$I first, which the \
server needs, and then REVOKE CREATE ON SCHEMA %1$I FROM PUBLIC, both as the owner of the schema', \
                 min(s) FILTER (WHERE has_schema_privilege(r.oid, s, 'CREATE')), current_user) \
             WHEN bool_or(has_database_privilege(r.oid, current_database(), 'CREATE')) THEN \
                 'may create schemas in this database. Take CREATE on the database away from it' \
         END \
         FROM pg_roles r, unnest(current_schemas(false)) s WHERE pg_has_role($1, r.oid, 'MEMBER')",
    )
    .bind(login)
    .fetch_one(&mut *db)
    .await?;
    if creates.is_some() {
        return Ok(creates);
    }
    // Only what the server could come to use. Every login may make a temporary
    // table, a large object or default privileges, without a grant: were those
    // refused, whoever takes over the Depot could keep the server from
    // starting.
    let owned: Option<String> = sqlx::query_scalar(
        "SELECT pg_describe_object(d.classid, d.objid, d.objsubid) FROM pg_shdepend d \
         WHERE d.refclassid = 'pg_authid'::regclass AND d.deptype = 'o' \
           AND (d.classid IN ('pg_namespace'::regclass, 'pg_database'::regclass) \
                OR EXISTS (SELECT 1 FROM pg_namespace n WHERE n.nspname !~ '^pg_(toast_)?temp_' \
                           AND n.oid IN ( \
                    (SELECT relnamespace FROM pg_class WHERE d.classid = 'pg_class'::regclass AND oid = d.objid), \
                    (SELECT pronamespace FROM pg_proc WHERE d.classid = 'pg_proc'::regclass AND oid = d.objid), \
                    (SELECT typnamespace FROM pg_type WHERE d.classid = 'pg_type'::regclass AND oid = d.objid), \
                    (SELECT oprnamespace FROM pg_operator WHERE d.classid = 'pg_operator'::regclass AND oid = d.objid)))) \
           AND d.dbid IN (0, (SELECT oid FROM pg_database WHERE datname = current_database())) \
           AND pg_has_role($1, d.refobjid, 'MEMBER') \
         LIMIT 1",
    )
    .bind(login)
    .fetch_optional(&mut *db)
    .await?;
    if let Some(owned) = owned {
        return Ok(Some(format!(
            "owns the {owned}, or may become the role that does. Look at what it is, then drop it \
             or give it to another role"
        )));
    }

    let (mut tables, mut rights, mut columns) = (Vec::new(), Vec::new(), Vec::new());
    for (table, privileges, only) in GRANTS {
        for privilege in *privileges {
            for column in if only.is_empty() { &[""][..] } else { only } {
                tables.push(*table);
                rights.push(*privilege);
                columns.push(*column);
            }
        }
    }
    // Views and tables of an extension are the extension's to open or close
    // (`pg_stat_statements` lets everybody read its view), and those of
    // another application in the same schema are its owner's.
    let more: Vec<String> = sqlx::query_scalar(
        "WITH roles AS MATERIALIZED ( \
             SELECT oid FROM pg_roles WHERE pg_has_role($1, oid, 'MEMBER') \
         ), rels AS MATERIALIZED ( \
             SELECT c.oid, c.relname::text AS name, c.relkind FROM pg_class c \
             WHERE c.relnamespace = quote_ident(current_schema())::regnamespace \
               AND c.relkind IN ('r', 'p', 'v', 'm', 'f', 'S') \
               AND pg_has_role(c.relowner, 'USAGE') \
               AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass \
                               AND d.objid = c.oid AND d.deptype = 'e') \
         ), allowed AS (SELECT * FROM unnest($2::text[], $3::text[], $4::text[]) AS a(name, may, col)) \
         SELECT DISTINCT p || ' on ' || t.name FROM rels t, roles r, \
             unnest(ARRAY['DELETE', 'TRUNCATE', 'TRIGGER']) p \
         WHERE t.relkind <> 'S' AND has_table_privilege(r.oid, t.oid, p) \
           AND NOT EXISTS (SELECT 1 FROM allowed a WHERE a.name = t.name AND a.may = p) \
         UNION \
         SELECT p || ' on ' || t.name FROM rels t, roles r, pg_attribute c, \
             unnest(ARRAY['SELECT', 'INSERT', 'UPDATE', 'REFERENCES']) p \
         WHERE t.relkind <> 'S' AND c.attrelid = t.oid AND c.attnum > 0 AND NOT c.attisdropped \
           AND has_column_privilege(r.oid, t.oid, c.attnum, p) \
           AND NOT EXISTS (SELECT 1 FROM allowed a \
                           WHERE a.name = t.name AND a.may = p AND a.col IN ('', c.attname)) \
         UNION \
         SELECT p || ' on ' || t.name FROM rels t, roles r, \
             unnest(ARRAY['SELECT', 'USAGE', 'UPDATE']) p \
         WHERE t.relkind = 'S' AND has_sequence_privilege(r.oid, t.oid, p) \
         ORDER BY 1",
    )
    .bind(login)
    .bind(&tables)
    .bind(&rights)
    .bind(&columns)
    .fetch_all(&mut *db)
    .await?;
    if more.is_empty() {
        return Ok(None);
    }
    let shown = more.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
    Ok(Some(format!(
        "has {} rights the Depot has no use for ({shown}{}), through a role it may become or a \
         grant to it or to PUBLIC. Take them away",
        more.len(),
        if more.len() > 5 { ", ..." } else { "" }
    )))
}
