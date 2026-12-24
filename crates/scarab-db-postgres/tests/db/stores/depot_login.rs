//! The rights the server gives the Data Depot's own login (git-bug 39b9c85).
//! That they are enough is proved by the Depot's tests, which run with them.

use scarab_db_postgres::PostgresDb;

use crate::common::fresh_db;

#[tokio::test]
async fn the_depots_login_gets_its_rights_and_no_way_to_more() {
    let Some(db) = fresh_db().await else { return };
    let server = PostgresDb::with_pool(db.pool.clone());
    server.migrate().await.expect("migrate");
    let (name, own): (String, String) =
        sqlx::query_as("SELECT current_database()::text, current_user::text")
            .fetch_one(&db.pool)
            .await
            .expect("a name of this test's own");
    // A capital and a dash: it has to be quoted.
    let (login, other) = (format!("{name}-Depot"), format!("{name}_other"));
    let sql = |statement: &str| {
        let statement = statement
            .replace("LOGIN_", &format!("\"{login}\""))
            .replace("OTHER_", &other)
            .replace("SERVER_", &format!("\"{own}\""))
            .replace("DB_", &name);
        let pool = db.pool.clone();
        async move {
            sqlx::raw_sql(&statement)
                .execute(&pool)
                .await
                .unwrap_or_else(|e| panic!("{statement}: {e}"));
        }
    };

    let missing = server.grant_depot_login(&login).await;
    let missing = missing.expect_err("no such login").to_string();
    assert!(missing.contains("does not exist"), "{missing}");

    // An earlier, wider grant goes, and a second start changes nothing. What
    // is not the Depot's business does not stop the server: an extension's
    // view that everybody may read, and a role with nothing in it.
    sql(
        "CREATE ROLE LOGIN_ LOGIN; CREATE ROLE OTHER_; GRANT OTHER_ TO LOGIN_; \
         GRANT ALL ON ALL TABLES IN SCHEMA public TO LOGIN_; \
         GRANT ALL ON ALL SEQUENCES IN SCHEMA public TO LOGIN_; \
         GRANT UPDATE (status) ON runs TO LOGIN_; \
         CREATE EXTENSION pg_stat_statements",
    )
    .await;
    // What every login may make without a grant: were it refused, a Depot that
    // is taken over could keep the server from starting.
    sql("SET ROLE LOGIN_; SELECT lo_create(0); \
         ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC; RESET ROLE")
    .await;
    for _ in 0..2 {
        server.grant_depot_login(&login).await.expect("the grant");
    }
    let rights: Vec<String> = sqlx::query_scalar(
        "SELECT table_name || ' ' || string_agg(privilege_type, ' ' ORDER BY privilege_type) \
         FROM information_schema.table_privileges WHERE grantee = $1 GROUP BY table_name \
         UNION ALL \
         SELECT table_name || '.' || column_name || ' ' || privilege_type \
         FROM information_schema.column_privileges WHERE grantee = $1 AND table_name = 'runs' \
         ORDER BY 1",
    )
    .bind(&login)
    .fetch_all(&db.pool)
    .await
    .expect("read the rights");
    assert_eq!(
        rights,
        [
            "depot_borrow_tracking_epoch SELECT",
            "depot_drain_records DELETE INSERT SELECT UPDATE",
            "depot_fence_borrows INSERT",
            "depot_fence_writes DELETE INSERT SELECT UPDATE",
            "depot_pack_members DELETE INSERT SELECT",
            "depot_packs DELETE INSERT SELECT UPDATE",
            "runs.id SELECT",
            "runs.tenant_org SELECT",
        ]
    );

    // Each way to more: how it comes about, what the refusal names, and how it
    // goes away again. `OTHER_` is a role the login has nothing of until it
    // says SET ROLE.
    sql("ALTER ROLE LOGIN_ NOINHERIT").await;
    for (gives, names, takes) in [
        (
            "ALTER ROLE LOGIN_ SUPERUSER",
            "server's own login",
            "ALTER ROLE LOGIN_ NOSUPERUSER",
        ),
        (
            "GRANT SERVER_ TO LOGIN_",
            "server's own login",
            "REVOKE SERVER_ FROM LOGIN_",
        ),
        (
            "ALTER ROLE LOGIN_ CREATEROLE",
            "CREATEROLE",
            "ALTER ROLE LOGIN_ NOCREATEROLE",
        ),
        (
            "ALTER ROLE OTHER_ CREATEROLE",
            "CREATEROLE",
            "ALTER ROLE OTHER_ NOCREATEROLE",
        ),
        (
            "ALTER ROLE LOGIN_ REPLICATION",
            "REPLICATION",
            "ALTER ROLE LOGIN_ NOREPLICATION",
        ),
        (
            "GRANT pg_execute_server_program TO LOGIN_",
            "beyond the tables",
            "REVOKE pg_execute_server_program FROM LOGIN_",
        ),
        (
            "GRANT CREATE ON SCHEMA public TO PUBLIC",
            "REVOKE CREATE ON SCHEMA public FROM PUBLIC",
            "REVOKE CREATE ON SCHEMA public FROM PUBLIC",
        ),
        (
            "GRANT CREATE ON DATABASE DB_ TO OTHER_",
            "create schemas",
            "REVOKE CREATE ON DATABASE DB_ FROM OTHER_",
        ),
        // Made while it could create, and still there afterwards.
        (
            "CREATE FUNCTION planted() RETURNS int LANGUAGE sql AS 'SELECT 1'; \
             ALTER FUNCTION planted() OWNER TO LOGIN_",
            "function planted()",
            "DROP FUNCTION planted()",
        ),
        (
            "ALTER TABLE principals OWNER TO OTHER_",
            "table principals",
            "ALTER TABLE principals OWNER TO SERVER_",
        ),
        (
            "GRANT pg_read_all_data TO LOGIN_",
            "SELECT on ",
            "REVOKE pg_read_all_data FROM LOGIN_",
        ),
        (
            "GRANT SELECT ON principals TO PUBLIC",
            "(SELECT on principals)",
            "REVOKE SELECT ON principals FROM PUBLIC",
        ),
        (
            "GRANT TRIGGER ON principals TO OTHER_",
            "(TRIGGER on principals)",
            "REVOKE TRIGGER ON principals FROM OTHER_",
        ),
        (
            "GRANT SELECT (status) ON runs TO PUBLIC",
            "(SELECT on runs)",
            "REVOKE SELECT (status) ON runs FROM PUBLIC",
        ),
        (
            "GRANT TRUNCATE ON depot_fence_borrows TO PUBLIC",
            "(TRUNCATE on depot_fence_borrows)",
            "REVOKE TRUNCATE ON depot_fence_borrows FROM PUBLIC",
        ),
        (
            "CREATE SEQUENCE counted; GRANT UPDATE ON SEQUENCE counted TO PUBLIC",
            "(UPDATE on counted)",
            "DROP SEQUENCE counted",
        ),
    ] {
        sql(gives).await;
        let refused = server.grant_depot_login(&login).await;
        let refused = refused.expect_err(gives).to_string();
        assert!(refused.contains(names), "{gives}: {refused}");
        sql(takes).await;
        let after = server.grant_depot_login(&login).await;
        after.unwrap_or_else(|e| panic!("after {takes}: {e}"));
    }

    // A second schema the server looks in, open to everybody; and tables in a
    // schema whose name has to be quoted.
    sql(
        "CREATE SCHEMA \"Second\"; GRANT CREATE ON SCHEMA \"Second\" TO PUBLIC; \
         ALTER DATABASE DB_ SET search_path = public, \"Second\"",
    )
    .await;
    let options = db.pool.connect_options().as_ref().clone();
    let again = PostgresDb::with_pool(sqlx::PgPool::connect_lazy_with(options.clone()));
    let second = again.grant_depot_login(&login).await;
    let second = second.expect_err("a second schema").to_string();
    assert!(second.contains("in the schema \"Second\""), "{second}");
    sql(
        "DROP SCHEMA \"Second\"; ALTER SCHEMA public RENAME TO \"First\"; \
         ALTER DATABASE DB_ SET search_path = \"First\"",
    )
    .await;
    let quoted = PostgresDb::with_pool(sqlx::PgPool::connect_lazy_with(options));
    quoted.grant_depot_login(&login).await.expect("the grant");

    sql("DROP OWNED BY LOGIN_; DROP ROLE LOGIN_; DROP OWNED BY OTHER_; DROP ROLE OTHER_").await;
    db.cleanup().await;
}
