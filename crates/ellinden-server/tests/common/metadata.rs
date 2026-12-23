//! Disposable metadata databases for server tests (ADR-0010, ADR-0020).
//!
//! Tests use SQLite by default. When `ELLINDEN_TEST_POSTGRES_URL` names a
//! Postgres server where the tests may create databases, each test gets a fresh
//! database instead. `ELLINDEN_TEST_REQUIRE_POSTGRES` turns a silent fallback to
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
        let Some(server) = std::env::var("ELLINDEN_TEST_POSTGRES_URL")
            .ok()
            .filter(|url| !url.is_empty())
        else {
            assert!(
                std::env::var_os("ELLINDEN_TEST_REQUIRE_POSTGRES").is_none(),
                "ELLINDEN_TEST_REQUIRE_POSTGRES is set but ELLINDEN_TEST_POSTGRES_URL is not"
            );
            return None;
        };
        Some(Self::create(server).await)
    }

    async fn create(server: String) -> Self {
        let mut suffix = [0; 10];
        getrandom::fill(&mut suffix).unwrap();
        let name = format!(
            "ellinden_server_test_{}",
            data_encoding::HEXLOWER.encode(&suffix)
        );
        let mut admin = sqlx::PgConnection::connect(&server).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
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

    /// A new database with this one's contents. No connection may be open to it.
    pub async fn copy(&self) -> Self {
        let mut suffix = [0; 10];
        getrandom::fill(&mut suffix).unwrap();
        let name = format!(
            "ellinden_server_test_{}",
            data_encoding::HEXLOWER.encode(&suffix)
        );
        let mut admin = sqlx::PgConnection::connect(&self.server).await.unwrap();
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE {name} TEMPLATE {}",
            self.name
        )))
        .execute(&mut admin)
        .await
        .unwrap();
        admin.close().await.unwrap();
        let mut url = url::Url::parse(&self.server).unwrap();
        url.set_path(&format!("/{name}"));
        Self {
            server: self.server.clone(),
            name,
            url: url.into(),
        }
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
                    sqlx::query(sqlx::AssertSqlSafe(format!(
                        "DROP DATABASE IF EXISTS {name} WITH (FORCE)"
                    )))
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

/// The metadata store for an Enroute integration test.
///
/// A reopen after simulated process loss opens a fresh SQLite connection. With
/// Postgres it returns the open store, because a second writer is refused while
/// the first holds the lock (ADR-0020); the store keeps no state in memory, and the
/// process loss being simulated is the `App`'s.
pub struct TestMetadata {
    kind: Kind,
    open: std::sync::Mutex<Vec<Opened>>,
}

enum Kind {
    /// The database file, and the temporary directory that owns it, if any.
    Sqlite(std::path::PathBuf, Option<tempfile::TempDir>),
    Postgres(TestPostgres),
}

#[derive(Clone)]
enum Opened {
    Sqlite(std::sync::Arc<ellinden_store::SqliteStore>),
    Postgres(std::sync::Arc<ellinden_store::PostgresStore>),
}

impl TestMetadata {
    pub async fn new() -> Self {
        let kind = match TestPostgres::from_env().await {
            Some(database) => Kind::Postgres(database),
            None => {
                let directory = tempfile::tempdir().unwrap();
                Kind::Sqlite(directory.path().join("metadata.sqlite"), Some(directory))
            }
        };
        Self {
            kind,
            open: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The metadata of a deployment directory that `ellinden init` created:
    /// its SQLite file, or the Postgres database it was initialized with.
    pub fn deployment(directory: &std::path::Path, postgres: Option<TestPostgres>) -> Self {
        let kind = match postgres {
            Some(database) => Kind::Postgres(database),
            None => Kind::Sqlite(directory.join("metadata.sqlite"), None),
        };
        Self {
            kind,
            open: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn postgres(&self) -> Option<&TestPostgres> {
        match &self.kind {
            Kind::Postgres(database) => Some(database),
            Kind::Sqlite(..) => None,
        }
    }

    pub fn sqlite_path(&self) -> Option<std::path::PathBuf> {
        match &self.kind {
            Kind::Sqlite(path, _) => Some(path.clone()),
            Kind::Postgres(_) => None,
        }
    }

    pub async fn open(&self) -> std::sync::Arc<dyn ellinden_store::compaction::CompactionStore> {
        let existing = self.open.lock().unwrap().last().cloned();
        let opened = match (&self.kind, existing) {
            (Kind::Postgres(_), Some(Opened::Postgres(store))) => Opened::Postgres(store),
            (Kind::Postgres(database), _) => Opened::Postgres(std::sync::Arc::new(
                ellinden_store::PostgresStore::open(
                    &database.url,
                    ellinden_store::TokenSettings::default(),
                )
                .await
                .unwrap(),
            )),
            (Kind::Sqlite(path, _), _) => Opened::Sqlite(std::sync::Arc::new(
                ellinden_store::SqliteStore::open(path, ellinden_store::TokenSettings::default())
                    .await
                    .unwrap(),
            )),
        };
        self.open.lock().unwrap().push(opened.clone());
        match opened {
            Opened::Sqlite(store) => store,
            Opened::Postgres(store) => store,
        }
    }

    /// Closes every store this fixture opened, as a clean process exit would.
    pub async fn close(&self) {
        let opened = std::mem::take(&mut *self.open.lock().unwrap());
        for store in opened {
            match store {
                Opened::Sqlite(store) => store.close().await,
                Opened::Postgres(store) => store.close().await,
            }
        }
    }

    /// Runs fault-injection SQL on the same database, outside the store.
    pub async fn execute(&self, sqlite: &str, postgres: &str) {
        match &self.kind {
            Kind::Sqlite(path, _) => {
                let mut connection = sqlx::SqliteConnection::connect_with(
                    &sqlx::sqlite::SqliteConnectOptions::new().filename(path),
                )
                .await
                .unwrap();
                sqlx::raw_sql(sqlx::AssertSqlSafe(sqlite.to_owned()))
                    .execute(&mut connection)
                    .await
                    .unwrap();
                connection.close().await.unwrap();
            }
            Kind::Postgres(database) => {
                let mut connection = sqlx::PgConnection::connect(&database.url).await.unwrap();
                sqlx::raw_sql(sqlx::AssertSqlSafe(postgres.to_owned()))
                    .execute(&mut connection)
                    .await
                    .unwrap();
                connection.close().await.unwrap();
            }
        }
    }

    /// Everything the database stores, for checks that secrets never reach it.
    /// Close the stores first so SQLite has checkpointed its WAL. SQLite returns
    /// the whole file, including freed pages; Postgres returns only current
    /// rows, so it cannot catch a secret that was written and later removed.
    pub async fn stored_bytes(&self) -> Vec<u8> {
        match &self.kind {
            Kind::Sqlite(path, _) => std::fs::read(path).unwrap(),
            Kind::Postgres(database) => {
                let mut connection = sqlx::PgConnection::connect(&database.url).await.unwrap();
                let tables: Vec<String> = sqlx::query_scalar(
                    "SELECT quote_ident(table_schema) || '.' || quote_ident(table_name)
                     FROM information_schema.tables
                     WHERE table_schema = current_schema() AND table_type = 'BASE TABLE'",
                )
                .fetch_all(&mut connection)
                .await
                .unwrap();
                assert!(tables.len() > 5, "expected the Ellinden schema: {tables:?}");
                let mut bytes = Vec::new();
                for table in tables {
                    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                        "SELECT t::text FROM {table} t"
                    )))
                    .fetch_all(&mut connection)
                    .await
                    .unwrap();
                    for row in rows {
                        bytes.extend_from_slice(row.as_bytes());
                        bytes.push(b'\n');
                    }
                }
                connection.close().await.unwrap();
                bytes
            }
        }
    }

    /// A cold copy of the database, taken while every store is closed.
    pub async fn cold_copy(&self) -> Self {
        assert!(
            self.open.lock().unwrap().is_empty(),
            "close the stores first"
        );
        let kind = match &self.kind {
            Kind::Sqlite(path, _) => {
                let copy = tempfile::tempdir().unwrap();
                for entry in std::fs::read_dir(path.parent().unwrap()).unwrap() {
                    let entry = entry.unwrap();
                    std::fs::copy(entry.path(), copy.path().join(entry.file_name())).unwrap();
                }
                Kind::Sqlite(copy.path().join(path.file_name().unwrap()), Some(copy))
            }
            Kind::Postgres(database) => Kind::Postgres(database.copy().await),
        };
        Self {
            kind,
            open: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl TestMetadata {
    /// Waits until no session holds the writer lock. A killed server's lock
    /// lasts until Postgres notices the lost connection; SQLite has no such lock.
    pub async fn wait_for_writer_release(&self) {
        let Kind::Postgres(database) = &self.kind else {
            return;
        };
        let mut connection = sqlx::PgConnection::connect(&database.url).await.unwrap();
        for _ in 0..200 {
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_database d ON d.oid = l.database
                 WHERE l.locktype = 'advisory' AND d.datname = current_database())",
            )
            .fetch_one(&mut connection)
            .await
            .unwrap();
            if !held {
                connection.close().await.unwrap();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the killed server's writer lock was never released");
    }

    /// Makes every provenance insert fail with `message`.
    pub async fn fail_provenance(&self, message: &str) {
        self.execute(
            &format!("CREATE TRIGGER fail_provenance BEFORE INSERT ON commit_provenance BEGIN SELECT RAISE(ABORT, '{message}'); END"),
            &format!("CREATE FUNCTION fail_provenance() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION '{message}'; END $$; CREATE TRIGGER fail_provenance BEFORE INSERT ON commit_provenance FOR EACH ROW EXECUTE FUNCTION fail_provenance();"),
        )
        .await;
    }

    pub async fn restore_provenance(&self) {
        self.execute(
            "DROP TRIGGER fail_provenance",
            "DROP TRIGGER fail_provenance ON commit_provenance; DROP FUNCTION fail_provenance();",
        )
        .await;
    }
}

impl TestMetadata {
    /// Reads one text value outside the store; `$1` and `?` bind `value`.
    pub async fn text(&self, sqlite: &str, postgres: &str, value: &str) -> Option<String> {
        match &self.kind {
            Kind::Sqlite(path, _) => {
                let mut connection = sqlx::SqliteConnection::connect_with(
                    &sqlx::sqlite::SqliteConnectOptions::new().filename(path),
                )
                .await
                .unwrap();
                let result = sqlx::query_scalar(sqlx::AssertSqlSafe(sqlite.to_owned()))
                    .bind(value)
                    .fetch_optional(&mut connection)
                    .await
                    .unwrap();
                connection.close().await.unwrap();
                result
            }
            Kind::Postgres(database) => {
                let mut connection = sqlx::PgConnection::connect(&database.url).await.unwrap();
                let result = sqlx::query_scalar(sqlx::AssertSqlSafe(postgres.to_owned()))
                    .bind(value)
                    .fetch_optional(&mut connection)
                    .await
                    .unwrap();
                connection.close().await.unwrap();
                result
            }
        }
    }
}
