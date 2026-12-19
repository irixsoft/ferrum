use crate::secrets::{self, Key};
use anyhow::Context;
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

#[derive(Clone)]
pub struct State {
    pub pool: SqlitePool,
    pub data_dir: std::path::PathBuf,
    pub key: Arc<Key>,
    pub events_tx: Option<tokio::sync::mpsc::UnboundedSender<crate::events::Event>>,
    /// Asks the host whether a port is already bound before Ferrum hands it to an app.
    pub port_taken: Arc<dyn Fn(u16) -> bool + Send + Sync>,
}

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

impl State {
    pub async fn open(data_dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("creating {}", data_dir.display()))?;
        std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o755))?;

        let db_path = data_dir.join("ferrum.db");
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&db_path)
            .with_context(|| format!("creating {}", db_path.display()))?;
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o600))?;

        let opts = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await?;
        tighten_sqlite_files(data_dir)?;

        MIGRATOR
            .run(&pool)
            .await
            .context("running schema migrations")?;
        tighten_sqlite_files(data_dir)?;
        let key = match Key::open(data_dir)? {
            Some(key) => key,
            None if secrets::any_encrypted(&pool).await? => anyhow::bail!(secrets::MISSING_KEY),
            None => Key::create(data_dir)?,
        };
        let state = Self {
            pool,
            data_dir: data_dir.to_path_buf(),
            key: Arc::new(key),
            events_tx: None,
            port_taken: Arc::new(|_| false),
        };
        let sealed = secrets::migrate(&state)
            .await
            .context("encrypting stored secrets")?;
        if sealed > 0 {
            tracing::info!(rows = sealed, "encrypted stored secrets");
        }
        Ok(state)
    }

    pub async fn get_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        let row = sqlx::query!("SELECT value FROM settings WHERE key = ?", key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(|r| r.value))
    }

    pub async fn set_setting(&self, key: &str, value: &str) -> anyhow::Result<()> {
        sqlx::query!(
            "INSERT INTO settings (key, value, updated_at) VALUES (?, ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            key,
            value
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_setting(&self, key: &str) -> anyhow::Result<()> {
        sqlx::query!("DELETE FROM settings WHERE key = ?", key)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

fn tighten_sqlite_files(data_dir: &Path) -> std::io::Result<()> {
    for name in ["ferrum.db", "ferrum.db-wal", "ferrum.db-shm"] {
        let path = data_dir.join(name);
        match std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
