//! Disposable metadata databases for server tests (ADR-0010, ADR-0020).
//!
//! Tests use SQLite by default. When `CAMBIUM_TEST_POSTGRES_URL` names a
//! Postgres server where the tests may create databases, each test gets a fresh
//! database instead. `CAMBIUM_TEST_REQUIRE_POSTGRES` turns a silent fallback to
//! SQLite into a failure.

#![allow(dead_code)]

use sqlx::Connection as _;

pub struct TestPostgres {
    server: String,
    pub name: String,
    pub url: String,
}

impl TestPostgres {
    /// Returns a fresh database, or `None` when the tests should use SQLite.
    pub async fn from_env() -> Option<Self> {
        let Some(server) = std::env::var("CAMBIUM_TEST_POSTGRES_URL")
            .ok()
            .filter(|url| !url.is_empty())
        else {
            assert!(
                std::env::var_os("CAMBIUM_TEST_REQUIRE_POSTGRES").is_none(),
                "CAMBIUM_TEST_REQUIRE_POSTGRES is set but CAMBIUM_TEST_POSTGRES_URL is not"
            );
            return None;
        };
        Some(Self::create(server).await)
    }

    async fn create(server: String) -> Self {
        let mut suffix = [0; 10];
        getrandom::fill(&mut suffix).unwrap();
        let name = format!(
            "cambium_server_test_{}",
            data_encoding::HEXLOWER.encode(&suffix)
        );
        let mut admin = sqlx::PgConnection::connect(&server).await.unwrap();
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&mut admin)
            .await
            .unwrap();
        admin.close().await.unwrap();
        let mut url = url::Url::parse(&server).expect("a postgres:// URL");
        url.set_path(&format!("/{name}"));
        let database = Self {
            server,
            name,
            url: url.into(),
        };
        // Log only values read from the disposable database itself.
        let mut connection = sqlx::PgConnection::connect(&database.url).await.unwrap();
        let (version, current): (String, String) =
            sqlx::query_as("SELECT current_setting('server_version'), current_database()::text")
                .fetch_one(&mut connection)
                .await
                .unwrap();
        assert_eq!(current, database.name);
        eprintln!("Postgres server test: server_version={version} database={current}");
        connection.close().await.unwrap();
        database
    }

    /// Another fresh database on the same server.
    pub async fn sibling(&self) -> Self {
        Self::create(self.server.clone()).await
    }
}

/// Drops the database, closing any connection a test left open.
impl Drop for TestPostgres {
    fn drop(&mut self) {
        let (server, name) = (self.server.clone(), self.name.clone());
        // Drop can run inside a test's runtime, so use a separate thread and runtime.
        let dropped = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let mut admin = sqlx::PgConnection::connect(&server).await?;
                    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
                        .execute(&mut admin)
                        .await
                        .map(|_| ())
                })
        })
        .join();
        if !matches!(dropped, Ok(Ok(()))) {
            eprintln!("could not drop test database {}", self.name);
        }
    }
}
