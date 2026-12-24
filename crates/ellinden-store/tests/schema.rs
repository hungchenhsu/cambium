use ellinden_store::{SqliteStore, Store as _, StoreError, TokenSettings};
use sqlx::{Connection, Row, SqliteConnection, sqlite::SqliteConnectOptions};

mod common;

#[tokio::test]
async fn every_tenant_table_and_unique_index_has_a_tenant_prefix() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("metadata.sqlite");
    let store = SqliteStore::open(&path, TokenSettings::default())
        .await
        .unwrap();
    let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    let deployment_tables = ["tenants", "_sqlx_migrations"];
    for table in tables {
        if deployment_tables.contains(&table.as_str()) {
            continue;
        }
        let columns = sqlx::query("SELECT name, \"notnull\" FROM pragma_table_info(?)")
            .bind(&table)
            .fetch_all(&mut db)
            .await
            .unwrap();
        assert!(
            columns
                .iter()
                .any(|c| c.get::<String, _>("name") == "tenant_id" && c.get::<bool, _>("notnull")),
            "{table}"
        );
        let indexes: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_index_list(?) WHERE \"unique\" = 1")
                .bind(&table)
                .fetch_all(&mut db)
                .await
                .unwrap();
        for index in indexes {
            let first: String =
                sqlx::query_scalar("SELECT name FROM pragma_index_info(?) WHERE seqno = 0")
                    .bind(&index)
                    .fetch_one(&mut db)
                    .await
                    .unwrap();
            assert_eq!(first, "tenant_id", "{table}.{index}");
        }
        for actor_column in ["created_by", "created_by_kind"] {
            assert!(
                columns
                    .iter()
                    .any(|c| c.get::<String, _>("name") == actor_column),
                "{table}.{actor_column}"
            );
        }
    }
    assert_eq!(
        sqlx::query_scalar::<_, String>("PRAGMA journal_mode")
            .fetch_one(&mut db)
            .await
            .unwrap(),
        "wal"
    );
    store.close().await;
}

#[tokio::test]
async fn a_binary_refuses_unknown_or_modified_migrations() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("metadata.sqlite");
    let store = SqliteStore::open(&path, TokenSettings::default())
        .await
        .unwrap();
    store.close().await;
    let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    sqlx::query("INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time) VALUES (9999, 'future', CURRENT_TIMESTAMP, 1, X'00', 1)").execute(&mut db).await.unwrap();
    assert!(matches!(
        SqliteStore::open(&path, TokenSettings::default()).await,
        Err(StoreError::Migration(_))
    ));
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 9999")
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query("UPDATE _sqlx_migrations SET checksum = X'00' WHERE version = 1")
        .execute(&mut db)
        .await
        .unwrap();
    assert!(matches!(
        SqliteStore::open(&path, TokenSettings::default()).await,
        Err(StoreError::Migration(_))
    ));
}

/// The Postgres schema follows the same tenant rules and migration refusal.
/// Runs only when ELLINDEN_TEST_POSTGRES_URL names a test server.
#[tokio::test]
async fn postgres_schema_has_tenant_prefixes_and_refuses_unknown_migrations() {
    let Some(server) = std::env::var("ELLINDEN_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("skipped: ELLINDEN_TEST_POSTGRES_URL is not set");
        return;
    };
    let name = format!(
        "ellinden_schema_{}",
        ulid::Ulid::new().to_string().to_ascii_lowercase()
    );
    let mut admin = sqlx::PgConnection::connect(&server).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut admin)
        .await
        .unwrap();
    let mut url = url::Url::parse(&server).unwrap();
    url.set_path(&format!("/{name}"));
    let url = url.to_string();
    let mut db = common::connect_postgres_test_database(&url, &name).await;
    let store = ellinden_store::PostgresStore::open(&url, TokenSettings::default())
        .await
        .unwrap();
    // A second writer is refused at once while the first holds the advisory lock.
    let started = std::time::Instant::now();
    match ellinden_store::PostgresStore::open(&url, TokenSettings::default()).await {
        Err(StoreError::Request(error)) => {
            assert_eq!(error.code, ellinden_protocol::ErrorCode::InvalidRequest);
            assert_eq!(error.details["field"], "database_url");
        }
        Err(other) => panic!("unexpected error: {other:?}"),
        Ok(_) => panic!("a second writer opened the store"),
    }
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    assert_eq!(tables.len(), 12, "{tables:?}");
    for table in tables {
        if ["tenants", "_sqlx_migrations"].contains(&table.as_str()) {
            continue;
        }
        let nullable: String = sqlx::query_scalar("SELECT is_nullable::text FROM information_schema.columns WHERE table_schema = 'public' AND table_name = $1 AND column_name = 'tenant_id'")
            .bind(&table)
            .fetch_one(&mut db)
            .await
            .unwrap_or_else(|_| panic!("{table} has no tenant_id"));
        assert_eq!(nullable, "NO", "{table}");
        for actor_column in ["created_by", "created_by_kind"] {
            let present: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema = 'public' AND table_name = $1 AND column_name = $2)")
                .bind(&table)
                .bind(actor_column)
                .fetch_one(&mut db)
                .await
                .unwrap();
            assert!(present, "{table}.{actor_column}");
        }
        let firsts: Vec<(String, String)> = sqlx::query_as("SELECT i.relname::text, a.attname::text FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid JOIN pg_class t ON t.oid = x.indrelid JOIN pg_namespace n ON n.oid = t.relnamespace JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = x.indkey[0] WHERE n.nspname = 'public' AND t.relname = $1 AND x.indisunique")
            .bind(&table)
            .fetch_all(&mut db)
            .await
            .unwrap();
        assert!(!firsts.is_empty(), "{table}");
        for (index, first) in firsts {
            assert_eq!(first, "tenant_id", "{table}.{index}");
        }
    }
    let branch_constraint: String = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(oid) FROM pg_constraint
         WHERE conrelid = 'public.branches'::regclass AND contype = 'x'
           AND conname = 'active_branch_name'",
    )
    .fetch_one(&mut db)
    .await
    .expect("branches must have the active_branch_name exclusion constraint");
    const BRANCH_KEY: &str = "ARRAY[tenant_id, repository_id, name]";
    assert!(
        branch_constraint
            .split(" WHERE ")
            .next()
            .unwrap()
            .contains(BRANCH_KEY),
        "{branch_constraint}"
    );

    // Inspect equality keys separately from the predicate: a WHERE clause
    // mentioning tenant_id cannot scope a conflict between two rows.
    let exclusions: Vec<(String, Vec<String>)> = sqlx::query_as(
        "SELECT i.indexrelid::regclass::text,
                ARRAY(SELECT pg_get_indexdef(i.indexrelid, k.position::integer, false)
                      FROM unnest(c.conexclop) WITH ORDINALITY AS k(operator_oid, position)
                      WHERE k.operator_oid IN ('=(text,text)'::regoperator,
                                               '=(anyarray,anyarray)'::regoperator))
         FROM pg_index i JOIN pg_class t ON t.oid = i.indrelid
         LEFT JOIN pg_constraint c ON c.conindid = i.indexrelid AND c.contype = 'x'
         WHERE t.relnamespace = 'public'::regnamespace AND i.indisexclusion",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    assert!(!exclusions.is_empty());
    for (index, equality_keys) in exclusions {
        assert!(
            equality_keys
                .iter()
                .any(|key| matches!(key.trim_matches(['(', ')']), "tenant_id" | BRANCH_KEY)),
            "{index} lacks a tenant-scoped equality key: {equality_keys:?}"
        );
    }
    store.close().await;
    sqlx::query("INSERT INTO _sqlx_migrations (version, description, installed_on, success, checksum, execution_time) VALUES (9999, 'future', now(), true, '\\x00', 1)")
        .execute(&mut db)
        .await
        .unwrap();
    assert!(matches!(
        ellinden_store::PostgresStore::open(&url, TokenSettings::default()).await,
        Err(StoreError::Migration(_))
    ));
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 9999")
        .execute(&mut db)
        .await
        .unwrap();
    sqlx::query("UPDATE _sqlx_migrations SET checksum = '\\x00' WHERE version = 1")
        .execute(&mut db)
        .await
        .unwrap();
    assert!(matches!(
        ellinden_store::PostgresStore::open(&url, TokenSettings::default()).await,
        Err(StoreError::Migration(_))
    ));
    db.close().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&mut admin)
    .await
    .unwrap();
}

/// ADR-0026: upgrading a deployment records every existing generation on the
/// single instance named default.
#[tokio::test]
async fn upgrading_records_existing_generations_on_the_default_instance() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("metadata.sqlite");
    let mut db = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    let mut before = sqlx::migrate!("./migrations/sqlite");
    let migrations = before.migrations.to_vec();
    let previous: Vec<_> = migrations
        .iter()
        .filter(|m| m.version < 7)
        .cloned()
        .collect();
    assert_eq!(previous.len(), 6, "migrations before the instance column");
    before.migrations = previous.into();
    before.run(&mut db).await.unwrap();
    let actor = "'idn_00000000000000000000000000', 'system'";
    for statement in [
        "INSERT INTO tenants (id, slug, created_at_ms) VALUES ('ten_00000000000000000000000001', 'old', 1)".to_owned(),
        format!("INSERT INTO repositories (tenant_id, id, name, default_branch, state, created_at_ms, created_by, created_by_kind, updated_at_ms, updated_by, updated_by_kind) VALUES ('ten_00000000000000000000000001', 'rep_00000000000000000000000001', 'old', 'refs/heads/main', 'ready', 1, {actor}, 1, {actor})"),
        format!("INSERT INTO branches (tenant_id, id, repository_id, name, expires_at_ms, state, created_at_ms, created_by, created_by_kind, updated_at_ms, updated_by, updated_by_kind) VALUES ('ten_00000000000000000000000001', 'brn_00000000000000000000000001', 'rep_00000000000000000000000001', 'refs/heads/work', 1000, 'active', 1, {actor}, 1, {actor})"),
        format!("INSERT INTO generations (tenant_id, repository_id, number, backend_id, state, created_at_ms, created_by, created_by_kind, updated_at_ms, updated_by, updated_by_kind) VALUES ('ten_00000000000000000000000001', 'rep_00000000000000000000000001', 1, 'ten_00000000000000000000000001/rep_00000000000000000000000001/g1', 'active', 1, {actor}, 1, {actor})"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement)).execute(&mut db).await.unwrap();
    }
    db.close().await.unwrap();
    let store = SqliteStore::open(&path, TokenSettings::default())
        .await
        .unwrap();
    assert_eq!(
        store
            .generation_instance(
                &"ten_00000000000000000000000001".parse().unwrap(),
                &"rep_00000000000000000000000001".parse().unwrap(),
                1
            )
            .await
            .unwrap(),
        "default"
    );
    let mut db = SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    let backup_of: Option<String> = sqlx::query_scalar("SELECT backup_of FROM branches")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(backup_of, None);
    store.close().await;
}

/// The same upgrade on Postgres, where the column also uses the "C" collation
/// like every other text column. Runs only when ELLINDEN_TEST_POSTGRES_URL is set.
#[tokio::test]
async fn postgres_upgrade_records_existing_generations_on_the_default_instance() {
    let Some(server) = std::env::var("ELLINDEN_TEST_POSTGRES_URL")
        .ok()
        .filter(|url| !url.is_empty())
    else {
        eprintln!("skipped: ELLINDEN_TEST_POSTGRES_URL is not set");
        return;
    };
    let name = format!(
        "ellinden_upgrade_{}",
        ulid::Ulid::new().to_string().to_ascii_lowercase()
    );
    let mut admin = sqlx::PgConnection::connect(&server).await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&mut admin)
        .await
        .unwrap();
    let mut url = url::Url::parse(&server).unwrap();
    url.set_path(&format!("/{name}"));
    let url = url.to_string();
    let mut db = common::connect_postgres_test_database(&url, &name).await;
    let mut before = sqlx::migrate!("./migrations/postgres");
    let previous: Vec<_> = before
        .migrations
        .iter()
        .filter(|m| m.version < 7)
        .cloned()
        .collect();
    assert_eq!(previous.len(), 6, "migrations before the instance column");
    before.migrations = previous.into();
    before.run(&mut db).await.unwrap();
    let actor = "'idn_00000000000000000000000000', 'system'";
    for statement in [
        "INSERT INTO tenants (id, slug, created_at_ms) VALUES ('ten_00000000000000000000000001', 'old', 1)".to_owned(),
        format!("INSERT INTO repositories (tenant_id, id, name, default_branch, state, created_at_ms, created_by, created_by_kind, updated_at_ms, updated_by, updated_by_kind) VALUES ('ten_00000000000000000000000001', 'rep_00000000000000000000000001', 'old', 'refs/heads/main', 'ready', 1, {actor}, 1, {actor})"),
        format!("INSERT INTO branches (tenant_id, id, repository_id, name, expires_at_ms, state, created_at_ms, created_by, created_by_kind, updated_at_ms, updated_by, updated_by_kind) VALUES ('ten_00000000000000000000000001', 'brn_00000000000000000000000001', 'rep_00000000000000000000000001', 'refs/heads/work', 1000, 'active', 1, {actor}, 1, {actor})"),
        format!("INSERT INTO generations (tenant_id, repository_id, number, backend_id, state, created_at_ms, created_by, created_by_kind, updated_at_ms, updated_by, updated_by_kind) VALUES ('ten_00000000000000000000000001', 'rep_00000000000000000000000001', 1, 'ten_00000000000000000000000001/rep_00000000000000000000000001/g1', 'active', 1, {actor}, 1, {actor})"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement)).execute(&mut db).await.unwrap();
    }
    let store = ellinden_store::PostgresStore::open(&url, TokenSettings::default())
        .await
        .unwrap();
    assert_eq!(
        store
            .generation_instance(
                &"ten_00000000000000000000000001".parse().unwrap(),
                &"rep_00000000000000000000000001".parse().unwrap(),
                1
            )
            .await
            .unwrap(),
        "default"
    );
    let backup_of: Option<String> = sqlx::query_scalar("SELECT backup_of FROM branches")
        .fetch_one(&mut db)
        .await
        .unwrap();
    assert_eq!(backup_of, None);
    let collation: Option<String> = sqlx::query_scalar(
        "SELECT collation_name::text FROM information_schema.columns WHERE table_schema = 'public' AND table_name = 'generations' AND column_name = 'instance'",
    )
    .fetch_one(&mut db)
    .await
    .unwrap();
    assert_eq!(collation.as_deref(), Some("C"));
    store.close().await;
    db.close().await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {name} WITH (FORCE)"
    )))
    .execute(&mut admin)
    .await
    .unwrap();
}
