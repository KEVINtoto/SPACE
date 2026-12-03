use agent_sandbox_protocol::{WorkspaceLifecycle, WorkspaceTopology};
use agent_space_client::models::CreateSandboxRequest;
use sqlx::{FromRow, SqliteConnection};
use uuid::Uuid;

use crate::{
    GatewayConfig,
    workspace::{SandboxRole, WorkspaceIntent},
};

use super::{Store, StoreError, enum_value, now, parse_enum};

#[derive(Debug, FromRow)]
pub(crate) struct WorkspaceRow {
    pub id: String,
    pub session_id: String,
    topology: String,
    state: String,
    pub epoch: i64,
    pending_action: Option<String>,
    #[sqlx(skip)]
    pub sandboxes: Vec<SandboxRow>,
}

impl WorkspaceRow {
    pub fn topology(&self) -> Result<WorkspaceTopology, StoreError> {
        parse_enum(&self.topology)
    }
    pub fn state(&self) -> Result<WorkspaceLifecycle, StoreError> {
        parse_enum(&self.state)
    }

    pub fn intent(&self) -> Result<Option<WorkspaceIntent>, StoreError> {
        self.pending_action.as_deref().map(parse_enum).transpose()
    }
}

#[derive(Clone, Debug, FromRow)]
pub(crate) struct SandboxRow {
    pub workspace_id: String,
    role: String,
    pub sandbox_id: Option<String>,
    state: String,
    pub create_idempotency_key: String,
    create_request: String,
    pub pending_operation_id: Option<String>,
    pub action_attempt: i64,
    pub create_submitted_at: Option<i64>,
}

impl SandboxRow {
    pub fn role(&self) -> Result<SandboxRole, StoreError> {
        parse_enum(&self.role)
    }
    pub fn state(&self) -> Result<WorkspaceLifecycle, StoreError> {
        parse_enum(&self.state)
    }

    pub fn create_request(&self) -> Result<CreateSandboxRequest, StoreError> {
        Ok(serde_json::from_str(&self.create_request)?)
    }
}

impl Store {
    pub(crate) async fn bind_workspace(
        &self,
        tenant: &str,
        session: &str,
        topology: WorkspaceTopology,
        config: &GatewayConfig,
    ) -> Result<Option<WorkspaceRow>, StoreError> {
        let mut tx = self.pool.begin().await?;
        let existing: Option<(String,)> = sqlx::query_as(sql!(
            "SELECT id FROM workspaces
            WHERE tenant_id = ? AND session_id = ?"
        ))
        .bind(tenant)
        .bind(session)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((id,)) = existing {
            let workspace = read_workspace(&mut tx, tenant, &id).await?;
            tx.commit().await?;
            return Ok(workspace);
        }
        let count: i64 = sqlx::query_scalar(sql!(
            "SELECT count(*) FROM workspaces
            WHERE tenant_id = ? AND state NOT IN ('deleted', 'failed')"
        ))
        .bind(tenant)
        .fetch_one(&mut *tx)
        .await?;
        if count >= i64::from(config.quotas.max_workspaces) {
            return Ok(None);
        }
        let id = format!("ws_{}", Uuid::now_v7());
        let stamp = now();
        sqlx::query(sql!(
            "INSERT INTO workspaces
            (id, tenant_id, session_id, topology, state, created_at, updated_at)
            VALUES (?, ?, ?, ?, 'creating', ?, ?)"
        ))
        .bind(&id)
        .bind(tenant)
        .bind(session)
        .bind(enum_value(topology)?)
        .bind(stamp)
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        for &role in SandboxRole::for_topology(topology) {
            let request = config.policy.create_request(config, &id, role);
            sqlx::query(sql!(
                "INSERT INTO workspace_sandboxes
                (workspace_id, role, state, create_idempotency_key, create_request)
                VALUES (?, ?, 'creating', ?, ?)"
            ))
            .bind(&id)
            .bind(role.as_str())
            .bind(format!("ws-create:{id}:{}", role.as_str()))
            .bind(serde_json::to_string(&request)?)
            .execute(&mut *tx)
            .await?;
        }
        let workspace = read_workspace(&mut tx, tenant, &id).await?;
        tx.commit().await?;
        Ok(workspace)
    }

    pub(crate) async fn workspace(
        &self,
        tenant: &str,
        id: &str,
    ) -> Result<Option<WorkspaceRow>, StoreError> {
        let mut connection = self.pool.acquire().await?;
        read_workspace(&mut connection, tenant, id).await
    }

    pub(crate) async fn pending_workspaces(&self, tenant: &str) -> Result<Vec<String>, StoreError> {
        let ids = sqlx::query_scalar(sql!(
            "SELECT id FROM workspaces WHERE tenant_id = ? AND pending_action IS NOT NULL"
        ))
        .bind(tenant)
        .fetch_all(&self.pool)
        .await?;
        Ok(ids)
    }

    pub(crate) async fn begin_workspace_intent(
        &self,
        workspace: &WorkspaceRow,
        intent: WorkspaceIntent,
    ) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await?;
        let state = enum_value(intent.in_progress_state())?;
        let result = sqlx::query(sql!(
            "UPDATE workspaces SET state = ?, pending_action = ?, epoch = epoch + 1,
            updated_at = ? WHERE id = ? AND epoch = ? AND pending_action IS NULL"
        ))
        .bind(state)
        .bind(enum_value(intent)?)
        .bind(now())
        .bind(&workspace.id)
        .bind(workspace.epoch)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Stale);
        }
        sqlx::query(sql!(
            "UPDATE workspace_sandboxes SET action_attempt = 0
            WHERE workspace_id = ? AND pending_operation_id IS NULL"
        ))
        .bind(&workspace.id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn finish_workspace(
        &self,
        workspace: &WorkspaceRow,
        state: WorkspaceLifecycle,
    ) -> Result<(), StoreError> {
        let result = sqlx::query(sql!(
            "UPDATE workspaces SET state = ?, pending_action = NULL,
            updated_at = ? WHERE id = ? AND epoch = ?"
        ))
        .bind(enum_value(state)?)
        .bind(now())
        .bind(&workspace.id)
        .bind(workspace.epoch)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Stale);
        }
        Ok(())
    }

    pub(crate) async fn begin_create(&self, role: &SandboxRow) -> Result<(), StoreError> {
        sqlx::query(sql!(
            "UPDATE workspace_sandboxes SET create_submitted_at = coalesce(create_submitted_at, ?)
            WHERE workspace_id = ? AND role = ? AND state = 'creating'"
        ))
        .bind(now())
        .bind(&role.workspace_id)
        .bind(&role.role)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub(crate) async fn remember_operation(
        &self,
        role: &SandboxRow,
        sandbox: &str,
        operation: &str,
    ) -> Result<(), StoreError> {
        let result = sqlx::query(sql!("UPDATE workspace_sandboxes SET sandbox_id = ?, pending_operation_id = ?
            WHERE workspace_id = ? AND role = ? AND pending_operation_id IS NULL AND action_attempt = ?"))
            .bind(sandbox).bind(operation).bind(&role.workspace_id).bind(&role.role).bind(role.action_attempt)
            .execute(&self.pool).await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Stale);
        }
        Ok(())
    }

    pub(crate) async fn finish_role(
        &self,
        role: &SandboxRow,
        state: WorkspaceLifecycle,
    ) -> Result<(), StoreError> {
        let result = sqlx::query(sql!(
            "UPDATE workspace_sandboxes SET state = ?, pending_operation_id = NULL
            WHERE workspace_id = ? AND role = ? AND action_attempt = ?"
        ))
        .bind(enum_value(state)?)
        .bind(&role.workspace_id)
        .bind(&role.role)
        .bind(role.action_attempt)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Stale);
        }
        Ok(())
    }

    pub(crate) async fn retry_role(&self, role: &SandboxRow) -> Result<(), StoreError> {
        let result = sqlx::query(sql!("UPDATE workspace_sandboxes SET pending_operation_id = NULL,
            action_attempt = action_attempt + 1 WHERE workspace_id = ? AND role = ? AND action_attempt = ?"))
            .bind(&role.workspace_id).bind(&role.role).bind(role.action_attempt)
            .execute(&self.pool).await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Stale);
        }
        Ok(())
    }
}

async fn read_workspace(
    connection: &mut SqliteConnection,
    tenant: &str,
    id: &str,
) -> Result<Option<WorkspaceRow>, StoreError> {
    let workspace: Option<WorkspaceRow> = sqlx::query_as(sql!(
        "SELECT id, session_id, topology, state, epoch,
        pending_action FROM workspaces WHERE tenant_id = ? AND id = ?"
    ))
    .bind(tenant)
    .bind(id)
    .fetch_optional(&mut *connection)
    .await?;
    if let Some(mut workspace) = workspace {
        workspace.sandboxes = sqlx::query_as(sql!("SELECT workspace_id, role, sandbox_id, state,
            create_idempotency_key, create_request, pending_operation_id, action_attempt, create_submitted_at
            FROM workspace_sandboxes WHERE workspace_id = ? ORDER BY role"))
            .bind(id).fetch_all(connection).await?;
        Ok(Some(workspace))
    } else {
        Ok(None)
    }
}
