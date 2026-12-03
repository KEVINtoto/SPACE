use sqlx::FromRow;
use uuid::Uuid;

use super::{Store, StoreError};
use crate::{SandboxRole, transport::GuestService};

#[derive(FromRow)]
pub(crate) struct PendingUiAction {
    pub sandbox_id: String,
    boot_id: String,
    action_id: String,
}

impl PendingUiAction {
    pub fn boot_id(&self) -> Result<Uuid, StoreError> {
        self.boot_id.parse().map_err(|_| StoreError::Stale)
    }

    pub fn service(&self) -> GuestService {
        if self.action_id.starts_with("computer:") {
            GuestService::Computer
        } else {
            GuestService::Browser
        }
    }

    pub fn action_id(&self) -> Result<Uuid, StoreError> {
        self.action_id
            .strip_prefix("computer:")
            .unwrap_or(&self.action_id)
            .parse()
            .map_err(|_| StoreError::Stale)
    }
}

impl Store {
    pub async fn default_browser_context(
        &self,
        workspace: &str,
    ) -> Result<Option<String>, StoreError> {
        Ok(sqlx::query_scalar(sql!(
            "SELECT id FROM browser_sessions WHERE workspace_id = ? AND is_default = 1"
        ))
        .bind(workspace)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn record_browser_context(
        &self,
        workspace: &str,
        role: SandboxRole,
        id: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(sql!(
            "INSERT INTO browser_sessions (id, workspace_id, sandbox_role, is_default)
             VALUES (?, ?, ?, NOT EXISTS (
                 SELECT 1 FROM browser_sessions WHERE workspace_id = ? AND is_default = 1
             ))
             ON CONFLICT(id) DO NOTHING"
        ))
        .bind(id)
        .bind(workspace)
        .bind(role.as_str())
        .bind(workspace)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn remove_browser_context(
        &self,
        workspace: &str,
        id: &str,
    ) -> Result<(), StoreError> {
        sqlx::query(sql!(
            "DELETE FROM browser_sessions WHERE workspace_id = ? AND id = ?"
        ))
        .bind(workspace)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn pending_ui_action(
        &self,
        workspace: &str,
    ) -> Result<Option<PendingUiAction>, StoreError> {
        Ok(sqlx::query_as(sql!(
            "SELECT sandbox_id, boot_id, action_id FROM pending_ui_actions WHERE workspace_id = ?"
        ))
        .bind(workspace)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn record_ui_action(
        &self,
        workspace: &str,
        sandbox: &str,
        service: GuestService,
        boot: Uuid,
        id: Uuid,
    ) -> Result<(), StoreError> {
        sqlx::query(sql!(
            "INSERT INTO pending_ui_actions (workspace_id, sandbox_id, boot_id, action_id)
             VALUES (?, ?, ?, ?)"
        ))
        .bind(workspace)
        .bind(sandbox)
        .bind(boot.to_string())
        .bind(stored_action_id(service, id))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn clear_ui_action(
        &self,
        workspace: &str,
        service: GuestService,
        id: Uuid,
    ) -> Result<(), StoreError> {
        sqlx::query(sql!(
            "DELETE FROM pending_ui_actions WHERE workspace_id = ? AND action_id = ?"
        ))
        .bind(workspace)
        .bind(stored_action_id(service, id))
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

fn stored_action_id(service: GuestService, id: Uuid) -> String {
    match service {
        GuestService::Browser => id.to_string(),
        // An older Gateway fails closed on this marker until phase 5 can reconcile it.
        GuestService::Computer => format!("computer:{id}"),
    }
}
