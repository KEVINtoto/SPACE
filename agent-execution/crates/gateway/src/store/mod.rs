//! SQLite owns all gateway records. External I/O runs outside transactions.

use std::{
    fs::{File, OpenOptions},
    path::Path,
    time::Duration,
};

use serde::{Serialize, de::DeserializeOwned};
use sqlx::{
    ConnectOptions, SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};

macro_rules! sql {
    ($statement:literal) => {
        concat!("/*", module_path!(), ":", line!(), "*/ ", $statement)
    };
}

mod browser;
mod calls;
mod workspaces;

pub(crate) use calls::CallRow;
pub(crate) use workspaces::{SandboxRow, WorkspaceRow};

#[derive(Clone)]
pub(crate) struct Store {
    pool: SqlitePool,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("the gateway data directory is already in use")]
    Busy,
    #[error("unable to access the gateway data directory")]
    Io(#[from] std::io::Error),
    #[error("unable to apply gateway migrations")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("gateway SQL operation failed")]
    Database(#[from] sqlx::Error),
    #[error("gateway state could not be decoded")]
    Decode(#[from] serde_json::Error),
    #[error("the gateway task stopped before completing a storage operation")]
    Task(#[from] tokio::task::JoinError),
    #[error("gateway state changed concurrently")]
    Stale,
}

impl Store {
    pub(crate) async fn open(path: &Path) -> Result<(Self, File), StoreError> {
        let path = path.to_owned();
        let (path, lock) = tokio::task::spawn_blocking(move || {
            make_private_dir(&path)?;
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path.join("gateway.lock"))?;
            lock.try_lock().map_err(|error| match error {
                std::fs::TryLockError::WouldBlock => StoreError::Busy,
                std::fs::TryLockError::Error(error) => StoreError::Io(error),
            })?;
            Ok::<_, StoreError>((path, lock))
        })
        .await??;
        let options = SqliteConnectOptions::new()
            .filename(path.join("gateway.sqlite3"))
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Full)
            .busy_timeout(Duration::from_secs(5))
            .disable_statement_logging();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        // Phase 3 validates the exact base migration history on open. Keep the
        // additive UI schema in a separate history so Phase 3 can still open
        // this database and serve its existing tools during a rollback.
        sqlx::migrate!("./migrations/browser")
            .dangerous_set_table_name("_gateway_browser_migrations")
            .run(&pool)
            .await?;
        Ok((Self { pool }, lock))
    }

    pub(crate) async fn ping(&self) -> Result<(), StoreError> {
        sqlx::query(sql!("SELECT 1")).execute(&self.pool).await?;
        Ok(())
    }
}

pub(crate) fn make_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

pub(super) fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

pub(super) fn enum_value<T: Serialize>(value: T) -> Result<String, StoreError> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(value) => Ok(value),
        _ => Err(StoreError::Stale),
    }
}

pub(super) fn parse_enum<T: DeserializeOwned>(value: &str) -> Result<T, StoreError> {
    Ok(serde_json::from_value(serde_json::Value::String(
        value.to_owned(),
    ))?)
}

impl Store {
    pub(crate) async fn insert_artifact(
        &self,
        tenant: &str,
        artifact: &agent_sandbox_protocol::ArtifactRef,
    ) -> Result<(), StoreError> {
        sqlx::query(sql!(
            "INSERT INTO artifacts (id, tenant_id, sha256, mime_type, size_bytes, created_at)
            VALUES (?, ?, ?, ?, ?, ?)"
        ))
        .bind(&artifact.artifact_id)
        .bind(tenant)
        .bind(&artifact.sha256)
        .bind(&artifact.mime_type)
        .bind(i64::try_from(artifact.size_bytes).map_err(|_| StoreError::Stale)?)
        .bind(now())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn artifact(
        &self,
        tenant: &str,
        id: &str,
    ) -> Result<Option<agent_sandbox_protocol::ArtifactRef>, StoreError> {
        let raw: Option<(String, String, String, i64)> = sqlx::query_as(sql!(
            "SELECT id, sha256, mime_type, size_bytes
            FROM artifacts WHERE tenant_id = ? AND id = ?"
        ))
        .bind(tenant)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        raw.map(|(artifact_id, sha256, mime_type, size)| {
            Ok(agent_sandbox_protocol::ArtifactRef {
                artifact_id,
                sha256,
                mime_type,
                size_bytes: u64::try_from(size).map_err(|_| StoreError::Stale)?,
            })
        })
        .transpose()
    }
}
