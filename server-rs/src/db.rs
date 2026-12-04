//! Postgres, configured with the standard libpq variables (PGHOST, PGPORT,
//! PGDATABASE, PGUSER, PGPASSWORD, PGSSLMODE). Optional: without PGHOST the
//! server runs with no accounts.
//!
//! Migrations: numbered SQL files in server-rs/migrations, built into the
//! binary, applied in name order, each in its own transaction and recorded in
//! schema_migrations. An advisory lock makes it safe for several servers to start
//! at once.

use deadpool_postgres::{Config, ManagerConfig, Pool, RecyclingMethod, Runtime};
use tokio_postgres::NoTls;

pub use deadpool_postgres::Pool as DbPool;

/// Every migration, in the order they apply (names as recorded in schema_migrations).
pub const MIGRATIONS: &[(&str, &str)] = &[
    ("001_auth.sql", include_str!("../migrations/001_auth.sql")),
    ("002_loadtest.sql", include_str!("../migrations/002_loadtest.sql")),
];

/// Any constant; identifies Daystar's migration lock among other advisory locks ("DYST").
const LOCK_KEY: i64 = 0x44_59_53_54;

pub type Error = Box<dyn std::error::Error + Send + Sync>;

fn env(name: &str) -> Option<String> {
    crate::dotenv::var(name)
}

pub fn configured() -> bool {
    env("PGHOST").is_some()
}

/// A connection pool from the environment, or None when no database is
/// configured. `search_path` puts every connection in one schema (tests).
pub fn pool_from_env(max: usize, search_path: Option<&str>) -> Result<Option<Pool>, Error> {
    let Some(host) = env("PGHOST") else { return Ok(None) };
    let ssl = env("PGSSLMODE").unwrap_or_else(|| "prefer".into());
    if matches!(ssl.as_str(), "require" | "verify-ca" | "verify-full") {
        return Err(format!("PGSSLMODE={ssl} is not supported; the server connects without TLS (disable or prefer)").into());
    }
    let mut cfg = Config::new();
    cfg.host = Some(host);
    cfg.port = env("PGPORT").and_then(|p| p.parse().ok());
    cfg.dbname = env("PGDATABASE");
    cfg.user = env("PGUSER");
    cfg.password = env("PGPASSWORD");
    cfg.connect_timeout = Some(std::time::Duration::from_secs(10));
    cfg.options = search_path.map(|s| format!("-c search_path={s}"));
    cfg.manager = Some(ManagerConfig { recycling_method: RecyclingMethod::Fast });
    cfg.pool = Some(deadpool_postgres::PoolConfig::new(max));
    Ok(Some(cfg.create_pool(Some(Runtime::Tokio1), NoTls)?))
}

/// Applies the migrations not applied yet; returns their names.
pub async fn migrate(pool: &Pool) -> Result<Vec<&'static str>, Error> {
    let mut client = pool.get().await?;
    // Under the lock too: two servers running CREATE TABLE IF NOT EXISTS at once can still collide.
    let tx = client.transaction().await?;
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK_KEY]).await?;
    tx.batch_execute(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version text PRIMARY KEY, applied_at timestamptz NOT NULL DEFAULT now())",
    )
    .await?;
    tx.commit().await?;
    let mut applied = Vec::new();
    for &(name, body) in MIGRATIONS {
        let tx = client.transaction().await?;
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK_KEY]).await?;
        if tx.query_opt("SELECT 1 FROM schema_migrations WHERE version = $1", &[&name]).await?.is_some() {
            continue;
        }
        tx.batch_execute(body).await?;
        tx.execute("INSERT INTO schema_migrations (version) VALUES ($1)", &[&name]).await?;
        tx.commit().await?;
        applied.push(name);
    }
    Ok(applied)
}

/// Tests against the database in the environment, each in a throwaway schema
/// dropped at the end, so they never touch the tables in use.
pub struct TestDb {
    pub schema: String,
    pub pool: Pool,
}

impl TestDb {
    /// None without PGHOST (the test is then skipped).
    pub async fn create(migrated: bool) -> Option<TestDb> {
        if !configured() {
            eprintln!("PGHOST is not set: skipping a database test");
            return None;
        }
        let schema = format!("test_{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff);
        let admin = pool_from_env(1, None).expect("database config").expect("PGHOST");
        admin.get().await.expect("database").batch_execute(&format!("CREATE SCHEMA {schema}")).await.expect("create schema");
        let pool = pool_from_env(4, Some(&schema)).expect("database config").expect("PGHOST");
        if migrated {
            migrate(&pool).await.expect("migrations");
        }
        Some(TestDb { schema, pool })
    }

    pub async fn drop(self) {
        self.pool.close();
        let admin = pool_from_env(1, None).expect("database config").expect("PGHOST");
        let client = admin.get().await.expect("database");
        client.batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema)).await.expect("drop schema");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn migrations_apply_once() {
        let Some(db) = TestDb::create(false).await else { return };
        let first = migrate(&db.pool).await.unwrap();
        assert_eq!(first, MIGRATIONS.iter().map(|m| m.0).collect::<Vec<_>>());
        assert!(migrate(&db.pool).await.unwrap().is_empty());
        let client = db.pool.get().await.unwrap();
        let n: i64 = client.query_one("SELECT count(*) FROM users", &[]).await.unwrap().get(0);
        assert_eq!(n, 0);
        drop(client);
        db.drop().await;
    }

    #[test]
    fn migration_files_are_numbered_and_in_order() {
        let names: Vec<_> = MIGRATIONS.iter().map(|m| m.0).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        for n in names {
            assert!(n.len() > 8 && n[..3].bytes().all(|b| b.is_ascii_digit()) && &n[3..4] == "_" && n.ends_with(".sql"), "{n}");
        }
        let on_disk = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations")).unwrap().count();
        assert_eq!(on_disk, MIGRATIONS.len(), "every file in migrations/ is listed in MIGRATIONS");
    }
}
