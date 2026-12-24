//! One store test suite for every implementation (ADR-0010, ADR-0020).
//!
//! Tests run against SQLite. When `ELLINDEN_TEST_POSTGRES_URL` names a Postgres
//! server that the tests may create databases on, they run against a fresh
//! Postgres database instead.

#![allow(dead_code)]

use std::sync::Arc;

use ellinden_store::{PostgresStore, SqliteStore, TokenSettings, compaction::CompactionStore};
use sqlx::Connection as _;

pub struct TestDatabase {
    kind: Kind,
}

enum Kind {
    Sqlite(tempfile::TempDir),
    Postgres {
        url: String,
        server: String,
        name: String,
    },
}

impl TestDatabase {
    pub async fn new() -> Self {
        let kind = match std::env::var("ELLINDEN_TEST_POSTGRES_URL")
            .ok()
            .filter(|url| !url.is_empty())
        {
            Some(server) => {
                let name = format!(
                    "ellinden_test_{}",
                    ulid::Ulid::new().to_string().to_ascii_lowercase()
                );
                let mut admin = sqlx::PgConnection::connect(&server).await.unwrap();
                sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
                    .execute(&mut admin)
                    .await
                    .unwrap();
                let mut url = url::Url::parse(&server).expect("a postgres:// URL");
                url.set_path(&format!("/{name}"));
                Kind::Postgres {
                    url: url.into(),
                    server,
                    name,
                }
            }
            None => {
                assert!(
                    std::env::var_os("ELLINDEN_TEST_REQUIRE_POSTGRES").is_none(),
                    "ELLINDEN_TEST_REQUIRE_POSTGRES is set but ELLINDEN_TEST_POSTGRES_URL is not"
                );
                Kind::Sqlite(tempfile::tempdir().unwrap())
            }
        };
        let database = Self { kind };
        if let Kind::Postgres { url, name, .. } = &database.kind {
            let connection = connect_postgres_test_database(url, name).await;
            connection.close().await.unwrap();
        }
        database
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self.kind, Kind::Postgres { .. })
    }

    pub async fn open(&self, settings: TokenSettings) -> Arc<dyn CompactionStore> {
        self.try_open(settings).await.unwrap()
    }

    pub async fn try_open(
        &self,
        settings: TokenSettings,
    ) -> ellinden_store::StoreResult<Arc<dyn CompactionStore>> {
        Ok(match &self.kind {
            Kind::Sqlite(directory) => Arc::new(
                SqliteStore::open(directory.path().join("metadata.sqlite"), settings).await?,
            ),
            Kind::Postgres { url, .. } => Arc::new(PostgresStore::open(url, settings).await?),
        })
    }

    /// Installs or removes a fault on the same database the store opened.
    pub async fn execute(&self, sqlite: &str, postgres: &str) {
        match &self.kind {
            Kind::Sqlite(directory) => {
                let mut connection = sqlx::SqliteConnection::connect_with(
                    &sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(directory.path().join("metadata.sqlite")),
                )
                .await
                .unwrap();
                sqlx::raw_sql(sqlx::AssertSqlSafe(sqlite.to_owned()))
                    .execute(&mut connection)
                    .await
                    .unwrap();
            }
            Kind::Postgres { url, .. } => {
                let mut connection = sqlx::PgConnection::connect(url).await.unwrap();
                sqlx::raw_sql(sqlx::AssertSqlSafe(postgres.to_owned()))
                    .execute(&mut connection)
                    .await
                    .unwrap();
            }
        }
    }

    /// Runs one statement on the same database and reports whether it failed.
    pub async fn try_execute(&self, sqlite: &str, postgres: &str) -> Result<(), String> {
        match &self.kind {
            Kind::Sqlite(directory) => {
                let mut connection = sqlx::SqliteConnection::connect_with(
                    &sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(directory.path().join("metadata.sqlite")),
                )
                .await
                .unwrap();
                sqlx::raw_sql(sqlx::AssertSqlSafe(sqlite.to_owned()))
                    .execute(&mut connection)
                    .await
                    .map(drop)
                    .map_err(|error| error.to_string())
            }
            Kind::Postgres { url, .. } => {
                let mut connection = sqlx::PgConnection::connect(url).await.unwrap();
                sqlx::raw_sql(sqlx::AssertSqlSafe(postgres.to_owned()))
                    .execute(&mut connection)
                    .await
                    .map(drop)
                    .map_err(|error| error.to_string())
            }
        }
    }

    /// Reads replay and copy-token counts from one snapshot, bypassing the store.
    pub async fn response_counts(&self) -> (i64, i64) {
        self.counts(
            "SELECT (SELECT count(*) FROM idempotency), (SELECT count(*) FROM internal_tokens)",
        )
        .await
    }

    /// Idempotency records, and those that still hold what the operation saved.
    pub async fn reservation_counts(&self) -> (i64, i64) {
        self.counts("SELECT count(*), count(reservation_json) FROM idempotency")
            .await
    }

    async fn counts(&self, query: &'static str) -> (i64, i64) {
        match &self.kind {
            Kind::Sqlite(directory) => {
                let mut connection = sqlx::SqliteConnection::connect_with(
                    &sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(directory.path().join("metadata.sqlite")),
                )
                .await
                .unwrap();
                sqlx::query_as(query)
                    .fetch_one(&mut connection)
                    .await
                    .unwrap()
            }
            Kind::Postgres { url, .. } => {
                let mut connection = sqlx::PgConnection::connect(url).await.unwrap();
                sqlx::query_as(query)
                    .fetch_one(&mut connection)
                    .await
                    .unwrap()
            }
        }
    }
}

/// Logs only values read from the disposable database itself.
pub async fn connect_postgres_test_database(url: &str, name: &str) -> sqlx::PgConnection {
    let mut connection = sqlx::PgConnection::connect(url).await.unwrap();
    let (version, current): (String, String) =
        sqlx::query_as("SELECT current_setting('server_version'), current_database()::text")
            .fetch_one(&mut connection)
            .await
            .unwrap();
    assert_eq!(current, name);
    eprintln!("Postgres store test: server_version={version} database={current}");
    connection
}

/// Drops the per-test Postgres database, closing any connection a test left open.
impl Drop for TestDatabase {
    fn drop(&mut self) {
        let Kind::Postgres { server, name, .. } = &self.kind else {
            return;
        };
        let (server, database) = (server.clone(), name.clone());
        // Drop runs inside the test's runtime, so use a separate thread and runtime.
        let dropped = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut admin = sqlx::PgConnection::connect(&server).await?;
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DROP DATABASE IF EXISTS {database} WITH (FORCE)"
                    )))
                    .execute(&mut admin)
                    .await
                    .map(|_| ())
                })
        })
        .join();
        if !matches!(dropped, Ok(Ok(()))) {
            eprintln!("could not drop test database {name}");
        }
    }
}
