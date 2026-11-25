//! SQLite access and schema migrations.
//!
//! [`Database`] owns one connection behind a mutex. Calls are short and synchronous;
//! async callers wrap them in `tokio::task::spawn_blocking`. Migrations live in
//! `crates/gleaner-core/migrations/V<N>__<name>.sql` and are embedded at build time.

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::{Error, Result};

mod embedded {
    refinery::embed_migrations!("migrations");
}

/// Shared handle to the application database. Cloning is cheap.
#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database").finish_non_exhaustive()
    }
}

impl Database {
    /// Opens (creating if needed) the database file and applies pending migrations.
    pub fn open(path: &Path) -> Result<Self> {
        let existed = path.exists();
        let conn = Connection::open(path)?;
        if !existed {
            restrict_permissions(path)?;
        }
        let journal_mode: String =
            conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        tracing::debug!(%journal_mode, "database opened");
        Self::init(conn)
    }

    /// Opens a private in-memory database with all migrations applied (for tests).
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA synchronous = NORMAL;",
        )?;
        embedded::migrations::runner().run(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Runs `f` with exclusive access to the connection.
    pub fn with_conn<T>(&self, f: impl FnOnce(&mut Connection) -> Result<T>) -> Result<T> {
        let mut guard = self.conn.lock().map_err(|_| Error::LockPoisoned)?;
        f(&mut guard)
    }

    /// Highest applied migration version.
    pub fn schema_version(&self) -> Result<u32> {
        self.with_conn(|conn| {
            let version: Option<u32> = conn
                .query_row(
                    "SELECT MAX(version) FROM refinery_schema_history",
                    [],
                    |row| row.get(0),
                )
                .optional()?
                .flatten();
            Ok(version.unwrap_or(0))
        })
    }

    /// Reads a value from the `settings` table.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                    row.get(0)
                })
                .optional()?)
        })
    }

    /// Inserts or replaces a value in the `settings` table.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.with_conn(|conn| {
            conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET
                     value = excluded.value,
                     updated_at = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')",
                params![key, value],
            )?;
            Ok(())
        })
    }
}

/// The database holds mail content, so keep it private to the owner where the OS supports it.
#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| Error::io(path, e))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Number of embedded migrations, which is the version of a freshly opened database.
    fn latest_version() -> u32 {
        embedded::migrations::runner().get_migrations().len() as u32
    }

    /// An in-memory database migrated only up to `version`, so a rollback script can be
    /// tested against the schema it was written for.
    fn open_at_version(version: i32) -> Database {
        let mut conn = Connection::open_in_memory().expect("open");
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .expect("pragma");
        embedded::migrations::runner()
            .set_target(refinery::Target::Version(version))
            .run(&mut conn)
            .expect("migrate");
        Database {
            conn: Arc::new(Mutex::new(conn)),
        }
    }

    fn table_exists(db: &Database, name: &str) -> bool {
        db.with_conn(|conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [name],
                |row| row.get(0),
            )?;
            Ok(count == 1)
        })
        .expect("query")
    }

    #[test]
    fn migration_is_applied_to_a_temporary_file_database() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("gleaner.sqlite");

        let db = Database::open(&path).expect("open");
        assert_eq!(db.schema_version().expect("version"), latest_version());
        assert!(table_exists(&db, "settings"));
        drop(db);

        // Reopening is idempotent and keeps data.
        let db = Database::open(&path).expect("reopen");
        assert_eq!(db.schema_version().expect("version"), latest_version());
    }

    #[test]
    fn settings_round_trip_and_overwrite() {
        let db = Database::open_in_memory().expect("open");
        assert_eq!(db.get_setting("interest_profile").expect("get"), None);

        db.set_setting("interest_profile", "rust, databases")
            .expect("set");
        db.set_setting("interest_profile", "rust, security")
            .expect("overwrite");
        assert_eq!(
            db.get_setting("interest_profile").expect("get").as_deref(),
            Some("rust, security")
        );
    }

    #[test]
    fn rollback_script_reverses_the_migration() {
        let db = open_at_version(1);
        let down = include_str!("../migrations-down/V1__core.down.sql");

        db.with_conn(|conn| Ok(conn.execute_batch(down)?))
            .expect("rollback");

        assert!(!table_exists(&db, "settings"));
        assert_eq!(db.schema_version().expect("version"), 0);
    }

    #[test]
    fn feeds_rollback_script_reverses_the_migration() {
        let db = open_at_version(2);
        for table in ["feeds", "feed_items", "feed_feedback"] {
            assert!(table_exists(&db, table), "{table}");
        }
        db.set_setting("feeds.interest_profile", "rust")
            .expect("set");
        db.set_setting("theme", "dark").expect("set");
        let down = include_str!("../migrations-down/V2__feeds.down.sql");

        db.with_conn(|conn| Ok(conn.execute_batch(down)?))
            .expect("rollback");

        for table in ["feeds", "feed_items", "feed_feedback"] {
            assert!(!table_exists(&db, table), "{table}");
        }
        assert!(table_exists(&db, "settings"));
        assert_eq!(db.get_setting("feeds.interest_profile").expect("get"), None);
        assert_eq!(
            db.get_setting("theme").expect("get").as_deref(),
            Some("dark")
        );
        assert_eq!(db.schema_version().expect("version"), 1);
    }

    #[test]
    fn foreign_keys_are_enforced() {
        let db = Database::open_in_memory().expect("open");
        let enabled: i64 = db
            .with_conn(|conn| Ok(conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?))
            .expect("pragma");
        assert_eq!(enabled, 1);
    }
}
