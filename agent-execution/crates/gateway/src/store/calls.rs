use agent_sandbox_protocol::ToolCallState;
use sqlx::{FromRow, SqliteConnection};
use uuid::Uuid;

use crate::audit::AuditEvent;

use super::{Store, StoreError, enum_value, now, parse_enum};

#[derive(Debug, Clone, FromRow)]
pub(crate) struct CallRow {
    pub call_id: String,
    pub session_id: String,
    pub workspace_id: String,
    pub request_fingerprint: Vec<u8>,
    state: String,
    pub sandbox_id: Option<String>,
    pub process_id: Option<String>,
    pub script_path: Option<String>,
    pub dispatched_at: Option<i64>,
    pub replay_json: Option<String>,
    pub encrypted_payload: Option<Vec<u8>>,
    pub encrypted_expires_at: Option<i64>,
}

impl CallRow {
    pub fn state(&self) -> Result<ToolCallState, StoreError> {
        parse_enum(&self.state)
    }
}

#[derive(Debug, FromRow)]
pub(crate) struct ScriptCleanup {
    pub call_id: String,
    pub sandbox_id: String,
    pub process_id: Option<String>,
    pub script_path: String,
    pub completed_at: i64,
}

impl Store {
    pub(crate) async fn call(&self, tenant: &str, id: &str) -> Result<Option<CallRow>, StoreError> {
        let mut connection = self.pool.acquire().await?;
        read_call(&mut connection, tenant, id).await
    }

    pub(crate) async fn admit(
        &self,
        tenant: &str,
        id: &str,
        workspace: &str,
        tool: &str,
        fingerprint: &[u8; 32],
    ) -> Result<CallRow, StoreError> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(sql!(
            "INSERT INTO tool_calls
            (call_id, workspace_id, tool, request_fingerprint, state, created_at)
            VALUES (?, ?, ?, ?, 'admitted', ?) ON CONFLICT(call_id) DO NOTHING"
        ))
        .bind(id)
        .bind(workspace)
        .bind(tool)
        .bind(fingerprint.as_slice())
        .bind(now())
        .execute(&mut *tx)
        .await?;
        let row = read_call(&mut tx, tenant, id)
            .await?
            .ok_or(StoreError::Stale)?;
        tx.commit().await?;
        Ok(row)
    }

    pub(crate) async fn dispatch(
        &self,
        id: &str,
        sandbox: &str,
        script: Option<&str>,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(sql!(
            "UPDATE tool_calls SET state = 'dispatched',
            sandbox_id = ?, script_path = ?, dispatched_at = ?
            WHERE call_id = ? AND state = 'admitted'"
        ))
        .bind(sandbox)
        .bind(script)
        .bind(now())
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn record_process(&self, id: &str, process: &str) -> Result<(), StoreError> {
        let result = sqlx::query(sql!(
            "UPDATE tool_calls SET process_id = ?
            WHERE call_id = ? AND dispatched_at IS NOT NULL AND completed_at IS NULL"
        ))
        .bind(process)
        .bind(id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Stale);
        }
        Ok(())
    }

    pub(crate) async fn request_cancel(&self, id: &str) -> Result<bool, StoreError> {
        let result = sqlx::query(sql!(
            "UPDATE tool_calls SET state = 'cancel_requested'
            WHERE call_id = ? AND state IN ('admitted', 'dispatched', 'cancel_requested')"
        ))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub(crate) async fn finish_call(
        &self,
        event: &AuditEvent<'_>,
        replay: &str,
        encrypted: Option<(&[u8], i64)>,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        let (payload, expiry) = encrypted.map_or((None, None), |(p, t)| (Some(p), Some(t)));
        let result = sqlx::query(sql!(
            "UPDATE tool_calls SET state = ?, sandbox_id = ?,
            replay_json = ?, encrypted_payload = ?, encrypted_expires_at = ?, completed_at = ?
            WHERE call_id = ? AND completed_at IS NULL"
        ))
        .bind(event.state)
        .bind(event.sandbox_id)
        .bind(replay)
        .bind(payload)
        .bind(expiry)
        .bind(now())
        .bind(event.call_id)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Stale);
        }
        insert_audit(&mut tx, event).await?;
        tx.commit().await?;
        event.log();
        Ok(())
    }

    pub(crate) async fn pending_script_cleanup(
        &self,
        cursor: &str,
    ) -> Result<Vec<ScriptCleanup>, StoreError> {
        Ok(sqlx::query_as(sql!(
            "SELECT call_id, sandbox_id, process_id, script_path, completed_at
            FROM tool_calls WHERE call_id > ? AND sandbox_id IS NOT NULL AND script_path IS NOT NULL
            AND completed_at IS NOT NULL ORDER BY call_id LIMIT 16"
        ))
        .bind(cursor)
        .fetch_all(&self.pool)
        .await?)
    }

    pub(crate) async fn clear_script(&self, id: &str) -> Result<(), StoreError> {
        sqlx::query(sql!(
            "UPDATE tool_calls SET script_path = NULL WHERE call_id = ?"
        ))
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn clear_expired_payloads(&self, cutoff: i64) -> Result<(), StoreError> {
        sqlx::query(sql!(
            "UPDATE tool_calls SET encrypted_payload = NULL, encrypted_expires_at = NULL
            WHERE encrypted_payload IS NOT NULL AND encrypted_expires_at <= ?"
        ))
        .bind(cutoff)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn audit(&self, event: &AuditEvent<'_>) -> Result<(), StoreError> {
        let mut connection = self.pool.acquire().await?;
        insert_audit(&mut connection, event).await?;
        event.log();
        Ok(())
    }
}

async fn read_call(
    connection: &mut SqliteConnection,
    tenant: &str,
    id: &str,
) -> Result<Option<CallRow>, StoreError> {
    let row = sqlx::query_as(sql!("SELECT c.call_id, w.session_id, c.workspace_id, c.request_fingerprint,
        c.state, c.sandbox_id, c.process_id, c.script_path, c.dispatched_at, c.replay_json,
        c.encrypted_payload, c.encrypted_expires_at
        FROM tool_calls c JOIN workspaces w ON w.id = c.workspace_id WHERE w.tenant_id = ? AND c.call_id = ?"))
        .bind(tenant).bind(id).fetch_optional(connection).await?;
    Ok(row)
}

async fn insert_audit(
    connection: &mut SqliteConnection,
    event: &AuditEvent<'_>,
) -> Result<(), StoreError> {
    let code = event.error_code.map(enum_value).transpose()?;
    sqlx::query(sql!("INSERT INTO audit_events
        (id, tenant_id, workspace_id, call_id, sandbox_id, event, state, error_code, wall_ms, created_at)
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"))
        .bind(Uuid::now_v7().to_string()).bind(event.tenant_id).bind(event.workspace_id)
        .bind(event.call_id).bind(event.sandbox_id).bind(event.event).bind(event.state).bind(code)
        .bind(event.wall_ms.map(|value| i64::try_from(value).unwrap_or(i64::MAX))).bind(now())
        .execute(connection).await?;
    Ok(())
}
