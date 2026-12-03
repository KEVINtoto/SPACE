use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use agent_sandbox_protocol::{WorkspaceLifecycle as Life, WorkspaceTopology};
use agent_space_client::{
    Error as SpaceError,
    models::{PageQuery, SandboxAction, SandboxOperationResponse, SandboxState},
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, OwnedRwLockReadGuard, RwLock},
    time::{Instant, sleep, timeout, timeout_at},
};

use crate::{
    Gateway, GatewayError,
    audit::AuditEvent,
    store::{SandboxRow, WorkspaceRow},
    transport::GuestWorkspace,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxRole {
    Unified,
    Code,
    Ui,
}

impl SandboxRole {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::Code => "code",
            Self::Ui => "ui",
        }
    }

    pub(crate) const fn for_topology(topology: WorkspaceTopology) -> &'static [Self] {
        match topology {
            WorkspaceTopology::Unified => &[Self::Unified],
            WorkspaceTopology::IsolatedByTool => &[Self::Code, Self::Ui],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceAction {
    Pause,
    Suspend,
    Wake,
    Delete,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkspaceIntent {
    Pause,
    Suspend,
    Wake,
    Delete,
    Rollback,
}

impl From<WorkspaceAction> for WorkspaceIntent {
    fn from(value: WorkspaceAction) -> Self {
        match value {
            WorkspaceAction::Pause => Self::Pause,
            WorkspaceAction::Suspend => Self::Suspend,
            WorkspaceAction::Wake => Self::Wake,
            WorkspaceAction::Delete => Self::Delete,
        }
    }
}

impl WorkspaceIntent {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pause => "pause",
            Self::Suspend => "suspend",
            Self::Wake => "wake",
            Self::Delete => "delete",
            Self::Rollback => "rollback",
        }
    }

    pub fn in_progress_state(self) -> Life {
        match self {
            Self::Delete | Self::Rollback => Life::Deleting,
            Self::Pause | Self::Suspend | Self::Wake => Life::Draining,
        }
    }

    fn target(self) -> Life {
        match self {
            Self::Pause => Life::Paused,
            Self::Suspend => Life::Suspended,
            Self::Wake => Life::Active,
            Self::Delete | Self::Rollback => Life::Deleted,
        }
    }

    fn native(self) -> SandboxAction {
        match self {
            Self::Pause => SandboxAction::Pause,
            Self::Suspend => SandboxAction::Suspend,
            Self::Wake => SandboxAction::Wake,
            Self::Delete | Self::Rollback => SandboxAction::Delete,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    pub session_id: String,
    pub topology: WorkspaceTopology,
    pub state: Life,
    pub sandboxes: Vec<WorkspaceSandbox>,
    pub in_flight_calls: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkspaceSandbox {
    pub role: SandboxRole,
    pub sandbox_id: Option<String>,
    pub state: Life,
    pub pending_operation_id: Option<String>,
}

#[derive(Default)]
pub(crate) struct WorkspaceGate {
    transition: Mutex<()>,
    lifecycle: Arc<RwLock<()>>,
    in_flight: AtomicUsize,
    pub ui: Mutex<GuestWorkspace>,
}

pub(crate) struct WorkspaceLease {
    pub sandbox: String,
    pub role: SandboxRole,
    pub gate: Arc<WorkspaceGate>,
    _read: OwnedRwLockReadGuard<()>,
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        self.gate.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Gateway {
    pub async fn create_workspace(
        &self,
        session: &str,
        topology: Option<WorkspaceTopology>,
    ) -> Result<Workspace, GatewayError> {
        crate::state::validate_id(session, "invalid session ID")?;
        let row = self.bind_workspace(session, topology).await?;
        let id = row.id;
        let gate = self.gate(&id);
        let _transition = gate.transition.lock().await;
        let _write = gate.lifecycle.write().await;
        let row = self.workspace_row(&id).await?;
        if row.state()? == Life::Creating {
            self.provision_workspace(row).await?;
        } else if row.intent()? == Some(WorkspaceIntent::Rollback) {
            self.reconcile_workspace(&row, WorkspaceIntent::Rollback)
                .await?;
            return Err(GatewayError::Unavailable);
        } else if matches!(row.state()?, Life::Failed | Life::Deleted) {
            return Err(GatewayError::Unavailable);
        }
        self.get_workspace(&id).await
    }

    pub async fn get_workspace(&self, workspace: &str) -> Result<Workspace, GatewayError> {
        let row = self.workspace_row(workspace).await?;
        let sandboxes = row
            .sandboxes
            .iter()
            .map(|sandbox| {
                Ok::<_, GatewayError>(WorkspaceSandbox {
                    role: sandbox.role()?,
                    state: sandbox.state()?,
                    sandbox_id: sandbox.sandbox_id.clone(),
                    pending_operation_id: sandbox.pending_operation_id.clone(),
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let state = row.state()?;
        let topology = row.topology()?;
        let in_flight_calls = self.gate(workspace).in_flight.load(Ordering::Relaxed);
        Ok(Workspace {
            id: row.id,
            session_id: row.session_id,
            topology,
            state,
            sandboxes,
            in_flight_calls,
        })
    }

    pub async fn workspace_action(
        &self,
        workspace: &str,
        action: WorkspaceAction,
    ) -> Result<Workspace, GatewayError> {
        let id = workspace.to_owned();
        // Keep accepted lifecycle operations owned if the HTTP client disconnects.
        let gateway = self.clone();
        self.0
            .tasks
            .spawn(async move { gateway.apply_workspace_action(&id, action.into()).await })
            .await
            .map_err(|_| GatewayError::Internal)?
    }

    async fn apply_workspace_action(
        &self,
        id: &str,
        intent: WorkspaceIntent,
    ) -> Result<Workspace, GatewayError> {
        let mut row = self.workspace_row(id).await?;
        let gate = self.gate(id);
        let _transition = gate.transition.lock().await;
        row = self.workspace_row(&row.id).await?;
        if let Some(pending) = row.intent()? {
            // Finish the accepted intent before admitting a different operation.
            let _write = gate.lifecycle.write().await;
            self.reconcile_workspace(&row, pending).await?;
            row = self.workspace_row(id).await?;
        }
        let state = row.state()?;
        if state == intent.target() {
            return self.get_workspace(id).await;
        }
        if state == Life::Deleted || (state == Life::Failed && intent != WorkspaceIntent::Delete) {
            return Err(GatewayError::Unavailable);
        }

        if state == Life::Creating {
            let _write = gate.lifecycle.write().await;
            if intent == WorkspaceIntent::Delete {
                // A lost create response may still have allocated a sandbox.
                // Recover only submitted creates so DELETE never provisions an untouched role.
                for role in &row.sandboxes {
                    if role.state()? == Life::Creating && role.create_submitted_at.is_some() {
                        match self.reconcile_create(role).await {
                            Err(GatewayError::Space(error)) if definite_create_failure(&error) => {
                                self.0.store.finish_role(role, Life::Failed).await?;
                            }
                            result => result?,
                        }
                    }
                }
            } else {
                self.provision_workspace(row).await?;
            }
            row = self.workspace_row(id).await?;
        }

        self.0.store.begin_workspace_intent(&row, intent).await?;
        // The durable state rejects new readers before the writer waits for
        // any admitted tool calls to finish.
        let _write = gate.lifecycle.write().await;
        let row = self.workspace_row(id).await?;
        self.reconcile_workspace(&row, intent).await?;
        self.get_workspace(id).await
    }

    pub(crate) async fn bind_workspace(
        &self,
        session: &str,
        topology: Option<WorkspaceTopology>,
    ) -> Result<WorkspaceRow, GatewayError> {
        let row = self
            .0
            .store
            .bind_workspace(
                self.tenant(),
                session,
                topology.unwrap_or(self.0.config.topology),
                &self.0.config,
            )
            .await?
            .ok_or(GatewayError::Quota("workspace quota exhausted"))?;
        if let Some(requested) = topology
            && requested != row.topology()?
        {
            return Err(GatewayError::Conflict);
        }
        Ok(row)
    }

    pub(crate) async fn code_lease(&self, id: &str) -> Result<WorkspaceLease, GatewayError> {
        self.tool_lease(id, SandboxRole::Code).await
    }

    pub(crate) async fn tool_lease(
        &self,
        id: &str,
        requested: SandboxRole,
    ) -> Result<WorkspaceLease, GatewayError> {
        let gate = self.gate(id);
        let row = self.workspace_row(id).await?;
        match row.state()? {
            Life::Active => {}
            Life::Creating | Life::Paused | Life::Suspended => {
                self.activate_workspace(id, &gate).await?
            }
            Life::Draining if row.intent()? == Some(WorkspaceIntent::Wake) => {
                self.activate_workspace(id, &gate).await?
            }
            _ => return Err(GatewayError::Unavailable),
        }

        let read = gate.lifecycle.clone().read_owned().await;
        let row = self.workspace_row(id).await?;
        if row.state()? != Life::Active {
            return Err(GatewayError::Unavailable);
        }
        let role = row
            .sandboxes
            .iter()
            .find(|role| {
                role.role()
                    .is_ok_and(|role| role == requested || role == SandboxRole::Unified)
            })
            .ok_or(GatewayError::Unavailable)?;
        let sandbox_role = role.role()?;
        let sandbox = role.sandbox_id.clone().ok_or(GatewayError::Unavailable)?;
        let native = self.0.space.get_sandbox(&sandbox).await?;
        if matches!(
            native.state,
            SandboxState::Paused | SandboxState::Suspended | SandboxState::Stopped
        ) {
            drop(read);
            {
                let _transition = gate.transition.lock().await;
                let row = self.workspace_row(id).await?;
                if row.state()? != Life::Active {
                    return Err(GatewayError::Unavailable);
                }
                self.0
                    .store
                    .begin_workspace_intent(&row, WorkspaceIntent::Wake)
                    .await?;
                let _write = gate.lifecycle.write().await;
                let row = self.workspace_row(id).await?;
                self.reconcile_workspace(&row, WorkspaceIntent::Wake)
                    .await?;
            }
            let read = gate.lifecycle.clone().read_owned().await;
            let current = self.workspace_row(id).await?;
            if current.state()? != Life::Active
                || !current.sandboxes.iter().any(|role| {
                    role.role().ok() == Some(sandbox_role)
                        && role.sandbox_id.as_deref() == Some(&sandbox)
                })
            {
                return Err(GatewayError::Unavailable);
            }
            gate.in_flight.fetch_add(1, Ordering::Relaxed);
            return Ok(WorkspaceLease {
                sandbox,
                role: sandbox_role,
                gate,
                _read: read,
            });
        }
        if native.state != SandboxState::Running {
            return Err(GatewayError::Unavailable);
        }
        gate.in_flight.fetch_add(1, Ordering::Relaxed);
        Ok(WorkspaceLease {
            sandbox,
            role: sandbox_role,
            gate,
            _read: read,
        })
    }

    async fn activate_workspace(&self, id: &str, gate: &WorkspaceGate) -> Result<(), GatewayError> {
        let _transition = gate.transition.lock().await;
        let mut row = self.workspace_row(id).await?;
        if row.state()? == Life::Active {
            return Ok(());
        }
        match row.state()? {
            Life::Creating => {
                let _write = gate.lifecycle.write().await;
                self.provision_workspace(row).await
            }
            Life::Paused | Life::Suspended | Life::Draining => {
                let intent = WorkspaceIntent::Wake;
                match row.intent()? {
                    None => self.0.store.begin_workspace_intent(&row, intent).await?,
                    Some(pending) if pending == intent => {}
                    _ => return Err(GatewayError::Unavailable),
                }
                let _write = gate.lifecycle.write().await;
                row = self.workspace_row(id).await?;
                self.reconcile_workspace(&row, intent).await
            }
            _ => Err(GatewayError::Unavailable),
        }
    }

    async fn provision_workspace(&self, row: WorkspaceRow) -> Result<(), GatewayError> {
        for role in &row.sandboxes {
            if role.state()? == Life::Active {
                continue;
            }
            match self.reconcile_create(role).await {
                Ok(()) => {}
                Err(GatewayError::Space(error)) if definite_create_failure(&error) => {
                    self.0.store.finish_role(role, Life::Failed).await?;
                    let current = self.workspace_row(&row.id).await?;
                    self.0
                        .store
                        .begin_workspace_intent(&current, WorkspaceIntent::Rollback)
                        .await?;
                    let current = self.workspace_row(&row.id).await?;
                    self.reconcile_workspace(&current, WorkspaceIntent::Rollback)
                        .await?;
                    return Err(GatewayError::Space(error));
                }
                Err(error) => return Err(error),
            }
        }
        self.0.store.finish_workspace(&row, Life::Active).await?;
        self.audit_workspace(&row, "workspace_created", "active")
            .await?;
        Ok(())
    }

    async fn reconcile_create(&self, role: &SandboxRow) -> Result<(), GatewayError> {
        let budget = self.0.config.operation_timeout;
        let (sandbox, operation) = match (&role.sandbox_id, &role.pending_operation_id) {
            (Some(sandbox), Some(operation)) => (sandbox.clone(), operation.clone()),
            _ => {
                // SPACE retains create keys for 24 hours. A missing receipt
                // outside that window cannot be replayed safely.
                if role.create_submitted_at.is_some_and(|time| {
                    jiff::Timestamp::now().as_second().saturating_sub(time) >= 23 * 3600
                }) {
                    return Err(GatewayError::Unavailable);
                }
                let request = role.create_request()?;
                self.0.store.begin_create(role).await?;
                let accepted = timeout(
                    budget,
                    self.0
                        .space
                        .create_sandbox(&request, &role.create_idempotency_key),
                )
                .await
                .map_err(|_| GatewayError::Unavailable)??;
                self.0
                    .store
                    .remember_operation(role, &accepted.sandbox_id, &accepted.operation_id)
                    .await?;
                (accepted.sandbox_id, accepted.operation_id)
            }
        };
        self.0.space.wait_operation(&operation, budget).await?;
        self.wait_for_running(&sandbox).await?;
        self.0.store.finish_role(role, Life::Active).await?;
        Ok(())
    }

    async fn reconcile_workspace(
        &self,
        row: &WorkspaceRow,
        intent: WorkspaceIntent,
    ) -> Result<(), GatewayError> {
        let deadline = Instant::now() + self.0.config.operation_timeout;
        for target in &row.sandboxes {
            if target.state()? == intent.target()
                && target.pending_operation_id.is_none()
                && intent != WorkspaceIntent::Wake
            {
                continue;
            }
            self.reconcile_role(row, target, intent, deadline).await?;
        }

        let state = if intent == WorkspaceIntent::Rollback {
            Life::Failed
        } else {
            intent.target()
        };
        self.0.store.finish_workspace(row, state).await?;
        let label = match state {
            Life::Active => "active",
            Life::Paused => "paused",
            Life::Suspended => "suspended",
            Life::Deleted => "deleted",
            Life::Failed => "failed",
            _ => return Err(GatewayError::Internal),
        };
        self.audit_workspace(row, "workspace_lifecycle", label)
            .await?;
        Ok(())
    }

    async fn reconcile_role(
        &self,
        workspace: &WorkspaceRow,
        role: &SandboxRow,
        intent: WorkspaceIntent,
        deadline: Instant,
    ) -> Result<(), GatewayError> {
        let Some(sandbox) = role.sandbox_id.as_deref() else {
            if intent.target() == Life::Deleted {
                self.0.store.finish_role(role, Life::Deleted).await?;
                return Ok(());
            }
            return Err(GatewayError::Unavailable);
        };
        let mut role = role.clone();
        loop {
            let mut operation = role.pending_operation_id.clone();
            if operation.is_none()
                && intent == WorkspaceIntent::Wake
                && timeout_at(deadline, self.0.space.get_sandbox(sandbox))
                    .await
                    .map_err(|_| GatewayError::Unavailable)??
                    .state
                    == SandboxState::Running
            {
                self.0.store.finish_role(&role, Life::Active).await?;
                return Ok(());
            }

            if operation.is_none() {
                let key = format!(
                    "ws-{}:{}:{}:{}:{}",
                    intent.as_str(),
                    workspace.id,
                    role.role()?.as_str(),
                    workspace.epoch,
                    role.action_attempt
                );
                match self.submit_lifecycle(sandbox, intent, &key, deadline).await {
                    Ok(accepted) => {
                        self.0
                            .store
                            .remember_operation(&role, sandbox, &accepted.operation_id)
                            .await?;
                        operation = Some(accepted.operation_id);
                    }
                    Err(GatewayError::Space(error))
                        if intent.target() == Life::Deleted && not_found(&error) =>
                    {
                        self.0.store.finish_role(&role, Life::Deleted).await?;
                        return Ok(());
                    }
                    Err(GatewayError::Space(error))
                        if intent.target() == Life::Deleted
                            && error.is_suspend_upload_conflict() =>
                    {
                        self.retry_suspend_delete(&mut role, deadline).await?;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }

            let result = self
                .0
                .space
                .wait_operation(
                    operation.as_deref().ok_or(GatewayError::Internal)?,
                    deadline.saturating_duration_since(Instant::now()),
                )
                .await;
            match result {
                Ok(_) => {}
                Err(error)
                    if intent.target() == Life::Deleted && error.is_suspend_upload_conflict() =>
                {
                    self.retry_suspend_delete(&mut role, deadline).await?;
                    continue;
                }
                Err(error @ SpaceError::OperationRejected(_)) => {
                    self.0.store.retry_role(&role).await?;
                    return Err(GatewayError::Space(error));
                }
                Err(error) => return Err(GatewayError::Space(error)),
            }
            if intent == WorkspaceIntent::Wake {
                self.wait_for_running(sandbox).await?;
            }
            self.0.store.finish_role(&role, intent.target()).await?;
            return Ok(());
        }
    }

    async fn retry_suspend_delete(
        &self,
        role: &mut SandboxRow,
        deadline: Instant,
    ) -> Result<(), GatewayError> {
        // A terminal conflict is immutable under its original key. Advance
        // the per-role attempt before issuing the next DELETE.
        self.0.store.retry_role(role).await?;
        role.pending_operation_id = None;
        role.action_attempt += 1;
        timeout_at(deadline, sleep(Duration::from_secs(1)))
            .await
            .map_err(|_| GatewayError::Unavailable)?;
        Ok(())
    }

    async fn submit_lifecycle(
        &self,
        sandbox: &str,
        intent: WorkspaceIntent,
        key: &str,
        deadline: Instant,
    ) -> Result<SandboxOperationResponse, GatewayError> {
        timeout(deadline.saturating_duration_since(Instant::now()), async {
            if intent.target() == Life::Deleted {
                self.0.space.request_delete_sandbox(sandbox, key).await
            } else {
                self.0
                    .space
                    .sandbox_action(sandbox, intent.native(), key)
                    .await
            }
        })
        .await
        .map_err(|_| GatewayError::Unavailable)?
        .map_err(Into::into)
    }

    async fn wait_for_running(&self, sandbox: &str) -> Result<(), GatewayError> {
        timeout(self.0.config.operation_timeout, async {
            loop {
                match self.0.space.get_sandbox(sandbox).await?.state {
                    SandboxState::Running => {
                        self.0
                            .space
                            .list_processes(
                                sandbox,
                                &PageQuery {
                                    cursor: None,
                                    limit: Some(1),
                                },
                            )
                            .await?;
                        return Ok(());
                    }
                    SandboxState::Creating
                    | SandboxState::Starting
                    | SandboxState::Restoring
                    | SandboxState::Resuming => {
                        sleep(Duration::from_millis(100)).await;
                    }
                    _ => return Err(GatewayError::Unavailable),
                }
            }
        })
        .await
        .map_err(|_| GatewayError::Unavailable)?
    }

    pub(crate) async fn recover_workspace_intents(&self) -> Result<(), GatewayError> {
        for id in self.0.store.pending_workspaces(self.tenant()).await? {
            let gateway = self.clone();
            self.0.tasks.spawn(async move {
                tokio::select! {
                    () = gateway.0.shutdown.cancelled() => {}
                    result = gateway.recover_workspace(&id) => {
                        if result.is_err() {
                            tracing::warn!(target: "agent_tool_gateway::audit", workspace_id = id, "workspace intent remains pending");
                        }
                    }
                }
            });
        }
        Ok(())
    }

    async fn recover_workspace(&self, id: &str) -> Result<(), GatewayError> {
        let gate = self.gate(id);
        let _transition = gate.transition.lock().await;
        let row = self.workspace_row(id).await?;
        if let Some(intent) = row.intent()? {
            let _write = gate.lifecycle.write().await;
            self.reconcile_workspace(&row, intent).await?;
        }
        Ok(())
    }

    async fn workspace_row(&self, id: &str) -> Result<WorkspaceRow, GatewayError> {
        self.0
            .store
            .workspace(self.tenant(), id)
            .await?
            .ok_or(GatewayError::Missing)
    }

    fn gate(&self, id: &str) -> Arc<WorkspaceGate> {
        self.0.workspaces.entry(id.to_owned()).or_default().clone()
    }

    async fn audit_workspace(
        &self,
        row: &WorkspaceRow,
        event: &'static str,
        state: &str,
    ) -> Result<(), GatewayError> {
        self.0
            .store
            .audit(&AuditEvent {
                tenant_id: self.tenant(),
                workspace_id: &row.id,
                call_id: None,
                sandbox_id: None,
                event,
                state,
                error_code: None,
                wall_ms: None,
            })
            .await?;
        Ok(())
    }
}

pub(crate) fn not_found(error: &SpaceError) -> bool {
    error
        .http_failure()
        .is_some_and(|failure| failure.status == http::StatusCode::NOT_FOUND)
}

fn definite_create_failure(error: &SpaceError) -> bool {
    matches!(error, SpaceError::OperationRejected(_))
        || error.http_failure().is_some_and(|failure| {
            failure.status.is_client_error()
                && !failure.error.as_ref().is_some_and(|error| error.retryable)
        })
}
