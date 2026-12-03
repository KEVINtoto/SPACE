use std::{fs::File, io, sync::Arc, time::Duration};

use agent_sandbox_protocol::{
    RunBrowserInput, RunCodeInput, RunComputerInput, ToolCallResponse, ToolCallState,
    ToolCallStatus, ToolUsage, envelope::SandboxUsageSnapshot,
};
use agent_space_client::SpaceClient;
use dashmap::{DashMap, mapref::entry::Entry};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{sync::Semaphore, time::MissedTickBehavior};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use uuid::Uuid;

use crate::{
    Artifact, ArtifactStore, GatewayConfig, GatewayError,
    artifacts::LocalArtifacts,
    audit::AuditEvent,
    policy::CodePaths,
    replay::ReplayRecord,
    store::{CallRow, Store},
    tools::ToolInput,
    workspace::WorkspaceGate,
};

#[derive(Clone)]
pub struct Gateway(pub(crate) Arc<Inner>);

pub(crate) struct TenantContext {
    id: &'static str,
}

pub(crate) struct Inner {
    pub config: GatewayConfig,
    pub space: SpaceClient,
    pub store: Store,
    pub artifacts: Arc<dyn ArtifactStore>,
    pub workspaces: DashMap<String, Arc<WorkspaceGate>>,
    active: DashMap<String, ActiveCall>,
    capacity: Semaphore,
    tenant: TenantContext,
    pub tasks: TaskTracker,
    pub shutdown: CancellationToken,
    _directory_lock: File,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[derive(Clone)]
struct ActiveCall {
    fingerprint: [u8; 32],
    cancel: CancellationToken,
}

struct ActiveGuard {
    gateway: Gateway,
    id: String,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.gateway.0.active.remove(&self.id);
    }
}

#[derive(Debug, Serialize)]
pub struct CancelResult {
    pub call_id: String,
    pub state: ToolCallState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response: Option<ToolCallResponse>,
}

impl Gateway {
    pub async fn open(config: GatewayConfig, space: SpaceClient) -> Result<Self, GatewayError> {
        config.validate()?;
        let (store, lock) = Store::open(&config.data_dir).await?;
        let artifacts = Arc::new(LocalArtifacts::open(store.clone(), &config.data_dir).await?);
        let gateway = Self(Arc::new(Inner {
            capacity: Semaphore::new(config.quotas.max_parallel_calls),
            config,
            space,
            store,
            artifacts,
            workspaces: DashMap::new(),
            active: DashMap::new(),
            tenant: TenantContext { id: "local" },
            tasks: TaskTracker::new(),
            shutdown: CancellationToken::new(),
            _directory_lock: lock,
        }));
        gateway.expire_replay_payloads().await?;
        gateway.start_retention_cleanup();
        gateway.recover_workspace_intents().await?;
        Ok(gateway)
    }

    pub async fn shutdown(&self) {
        self.0.shutdown.cancel();
        self.0.tasks.close();
        self.0.tasks.wait().await;
    }

    pub(crate) async fn ready(&self) -> bool {
        !self.0.shutdown.is_cancelled() && self.0.store.ping().await.is_ok()
    }

    pub(crate) async fn sample_sandbox(&self, sandbox: &str) -> Option<SandboxUsageSnapshot> {
        if !self.0.config.policy.sample_sandbox_stats {
            return None;
        }
        let stats = tokio::time::timeout(
            self.0.config.process_control_timeout,
            self.0.space.get_stats(sandbox),
        )
        .await
        .ok()?
        .ok()?;
        Some(SandboxUsageSnapshot {
            cpu_usage_usec: stats.cpu_usage_usec,
            memory_current: stats.memory_current,
            network_tx_bytes: stats.network_tx_bytes,
            network_rx_bytes: stats.network_rx_bytes,
        })
    }

    pub async fn get_artifact(&self, id: &str) -> Result<Artifact, GatewayError> {
        validate_id(id, "invalid artifact ID")?;
        Ok(self.0.artifacts.read(self.tenant(), id).await?)
    }

    pub async fn run_code(&self, input: RunCodeInput) -> Result<ToolCallResponse, GatewayError> {
        self.run_tool(ToolInput::Code(input), CancellationToken::new())
            .await
    }

    pub async fn run_browser(
        &self,
        input: RunBrowserInput,
    ) -> Result<ToolCallResponse, GatewayError> {
        self.run_tool(ToolInput::Browser(input), CancellationToken::new())
            .await
    }

    pub async fn run_computer(
        &self,
        input: RunComputerInput,
    ) -> Result<ToolCallResponse, GatewayError> {
        self.run_tool(ToolInput::Computer(input), CancellationToken::new())
            .await
    }

    pub(crate) async fn run_tool(
        &self,
        mut input: ToolInput,
        request_cancelled: CancellationToken,
    ) -> Result<ToolCallResponse, GatewayError> {
        if self.0.shutdown.is_cancelled() {
            return Err(GatewayError::Unavailable);
        }
        validate_id(input.session(), "invalid session ID")?;
        let id = input.call_id().take().unwrap_or_else(new_call_id);
        validate_id(&id, "invalid call ID")?;
        let saved = self.0.store.call(self.tenant(), &id).await?;
        let workspace = match saved {
            Some(row) if row.session_id != input.session() => return Err(GatewayError::Conflict),
            Some(row) => row.workspace_id,
            None => self.bind_workspace(input.session(), None).await?.id,
        };

        let quotas = self.0.config.quotas.clone();
        let (input, fingerprint, workspace, paths) = tokio::task::spawn_blocking(move || {
            let digest = fingerprint(&workspace, &input)?;
            let paths = match &input {
                ToolInput::Code(input) => Some(CodePaths::validate(input, &quotas)),
                ToolInput::Browser(_) | ToolInput::Computer(_) => None,
            };
            Ok::<_, GatewayError>((input, digest, workspace, paths))
        })
        .await
        .map_err(|_| GatewayError::Internal)??;

        let active = ActiveCall {
            fingerprint,
            cancel: CancellationToken::new(),
        };
        match self.0.active.entry(id.clone()) {
            Entry::Occupied(previous) if previous.get().fingerprint != fingerprint => {
                return Err(GatewayError::Conflict);
            }
            Entry::Occupied(_) => return Err(GatewayError::InFlight),
            Entry::Vacant(entry) => {
                entry.insert(active.clone());
            }
        }
        let guard = ActiveGuard {
            gateway: self.clone(),
            id: id.clone(),
        };
        let gateway = self.clone();
        self.0
            .tasks
            .spawn(async move {
                let _guard = guard;
                let row = gateway
                    .0
                    .store
                    .admit(
                        gateway.tenant(),
                        &id,
                        &workspace,
                        input.name(),
                        &fingerprint,
                    )
                    .await?;
                if row.request_fingerprint != fingerprint {
                    return Err(GatewayError::Conflict);
                }
                if row.replay_json.is_some() {
                    return gateway.replay(row).await;
                }
                match row.state()? {
                    ToolCallState::Dispatched | ToolCallState::CancelRequested
                        if row.dispatched_at.is_some() =>
                    {
                        let response = match input {
                            ToolInput::Code(_) => gateway.recover_interrupted_call(&row).await,
                            ToolInput::Browser(_) | ToolInput::Computer(_) => {
                                crate::tools::interrupted_ui_call(&row)
                            }
                        };
                        gateway.finish(response).await
                    }
                    ToolCallState::CancelRequested => {
                        let response = crate::tools::stopped_before_start(&row);
                        gateway.finish(response).await
                    }
                    ToolCallState::Admitted => {
                        let permit = gateway.0.capacity.try_acquire();
                        if permit.is_err() {
                            // The record remains admitted, allowing the identical input
                            // to retry once capacity frees up.
                            return Err(GatewayError::Quota("parallel call quota exhausted"));
                        }
                        let cancelled = async {
                            tokio::select! {
                                () = gateway.0.shutdown.cancelled() => {},
                                () = request_cancelled.cancelled() => {},
                            }
                            let _ = gateway.0.store.request_cancel(&id).await;
                            active.cancel.cancel();
                        };
                        let execution = async {
                            match input {
                                ToolInput::Code(input) => {
                                    gateway
                                        .execute_code(
                                            &row,
                                            input,
                                            paths.expect("code inputs have path validation"),
                                            &active.cancel,
                                        )
                                        .await
                                }
                                ToolInput::Browser(input) => {
                                    gateway.execute_browser(&row, input, &active.cancel).await
                                }
                                ToolInput::Computer(input) => {
                                    gateway.execute_computer(&row, input, &active.cancel).await
                                }
                            }
                        };
                        tokio::pin!(execution, cancelled);
                        let response = tokio::select! {
                            biased;
                            response = &mut execution => response?,
                            () = &mut cancelled => execution.await?,
                        };
                        gateway.finish(response).await
                    }
                    _ => Err(GatewayError::Internal),
                }
            })
            .await
            .map_err(|_| GatewayError::Internal)?
    }

    pub async fn cancel_call(&self, id: &str) -> Result<CancelResult, GatewayError> {
        validate_id(id, "invalid call ID")?;
        let initial = self.0.store.call(self.tenant(), id).await?;
        if initial.is_none() && !self.0.active.contains_key(id) {
            return Err(GatewayError::Missing);
        }
        if let Some(row) = initial
            && row.replay_json.is_some()
        {
            return self.finished_cancel(row).await;
        }
        let requested = self.0.store.request_cancel(id).await?;
        if !requested
            && let Some(row) = self.0.store.call(self.tenant(), id).await?
            && row.replay_json.is_some()
        {
            return self.finished_cancel(row).await;
        }
        if let Some(entry) = self.0.active.get(id) {
            entry.cancel.cancel();
        } else if let Some(row) = self.0.store.call(self.tenant(), id).await? {
            if row.replay_json.is_some() {
                return self.finished_cancel(row).await;
            }
            if row.state()? == ToolCallState::CancelRequested && row.dispatched_at.is_none() {
                match self.finish(crate::tools::stopped_before_start(&row)).await {
                    Ok(response) => {
                        return Ok(CancelResult {
                            call_id: id.to_owned(),
                            state: ToolCallState::Cancelled,
                            response: Some(response),
                        });
                    }
                    Err(GatewayError::State(crate::store::StoreError::Stale)) => {
                        let terminal = self
                            .0
                            .store
                            .call(self.tenant(), id)
                            .await?
                            .ok_or(GatewayError::Missing)?;
                        return self.finished_cancel(terminal).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(CancelResult {
            call_id: id.to_owned(),
            state: ToolCallState::CancelRequested,
            response: None,
        })
    }

    async fn finished_cancel(&self, row: CallRow) -> Result<CancelResult, GatewayError> {
        Ok(CancelResult {
            call_id: row.call_id.clone(),
            state: row.state()?,
            response: Some(self.replay(row).await?),
        })
    }

    pub(crate) fn tenant(&self) -> &str {
        self.0.tenant.id
    }

    pub(crate) async fn finish(
        &self,
        response: ToolCallResponse,
    ) -> Result<ToolCallResponse, GatewayError> {
        let replay = serde_json::to_string(&ReplayRecord::from_response(&response))
            .map_err(|_| GatewayError::Internal)?;
        let encrypted = self
            .0
            .config
            .replay
            .as_ref()
            .and_then(|replay| replay.seal(&response));
        let audit = AuditEvent::completion(self.tenant(), &response, status_label(response.status));
        self.0
            .store
            .finish_call(
                &audit,
                &replay,
                encrypted
                    .as_ref()
                    .map(|(data, expiry)| (data.as_slice(), *expiry)),
            )
            .await?;
        Ok(response)
    }

    async fn replay(&self, row: CallRow) -> Result<ToolCallResponse, GatewayError> {
        if let Some(plain) = self
            .0
            .config
            .replay
            .as_ref()
            .and_then(|replay| replay.open(&row))
        {
            return Ok(plain);
        }
        if row
            .encrypted_expires_at
            .is_some_and(|expiry| expiry <= jiff::Timestamp::now().as_second())
        {
            self.expire_replay_payloads().await?;
        }
        let replay: ReplayRecord =
            serde_json::from_str(row.replay_json.as_deref().ok_or(GatewayError::Internal)?)
                .map_err(|_| GatewayError::Internal)?;
        Ok(replay.into_response(row))
    }

    async fn expire_replay_payloads(&self) -> Result<(), GatewayError> {
        self.0
            .store
            .clear_expired_payloads(jiff::Timestamp::now().as_second())
            .await?;
        Ok(())
    }

    fn start_retention_cleanup(&self) {
        let weak = Arc::downgrade(&self.0);
        let shutdown = self.0.shutdown.clone();
        self.0.tasks.spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(60));
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut script_cursor = String::new();
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    _ = ticks.tick() => {
                        let Some(inner) = weak.upgrade() else { break; };
                        let gateway = Gateway(inner);
                        let clean = async {
                            gateway.expire_replay_payloads().await?;
                            gateway.cleanup_finished_scripts(&mut script_cursor).await
                        };
                        tokio::select! {
                            () = shutdown.cancelled() => break,
                            outcome = clean => {
                                if outcome.is_err() {
                                    tracing::warn!(target: "agent_tool_gateway::audit", "unable to complete retention cleanup");
                                }
                            }
                        }
                    }
                }
            }
        });
    }
}

pub(crate) fn response_for(row: &CallRow) -> ToolCallResponse {
    ToolCallResponse {
        call_id: row.call_id.clone(),
        session_id: row.session_id.clone(),
        workspace_id: row.workspace_id.clone(),
        sandbox_id: row.sandbox_id.clone(),
        status: ToolCallStatus::Failed,
        result: Value::Null,
        artifacts: Vec::new(),
        warnings: Vec::new(),
        redacted_on_replay: false,
        error: None,
        usage: ToolUsage::default(),
    }
}

pub(crate) fn new_call_id() -> String {
    format!("tc_{}", Uuid::now_v7())
}

pub(crate) fn validate_id(value: &str, label: &'static str) -> Result<(), GatewayError> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
        || matches!(value, "." | "..")
    {
        return Err(GatewayError::Invalid(label));
    }
    Ok(())
}

fn status_label(status: ToolCallStatus) -> &'static str {
    match status {
        ToolCallStatus::Succeeded => "succeeded",
        ToolCallStatus::Failed => "failed",
        ToolCallStatus::TimedOut => "timed_out",
        ToolCallStatus::Cancelled => "cancelled",
        ToolCallStatus::Indeterminate => "indeterminate",
    }
}

fn fingerprint(workspace: &str, input: &ToolInput) -> Result<[u8; 32], GatewayError> {
    struct Hasher(Sha256);
    impl io::Write for Hasher {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.update(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut hash = Hasher(Sha256::new());
    let prefix = (input.name(), input.session(), workspace);
    match input {
        ToolInput::Code(input) => {
            serde_json::to_writer(&mut hash, &(prefix.0, prefix.1, prefix.2, input))
        }
        ToolInput::Computer(input) => {
            let mut document = serde_json::to_value(input).map_err(|_| GatewayError::Internal)?;
            document.sort_all_objects();
            serde_json::to_writer(&mut hash, &(prefix.0, prefix.1, prefix.2, document))
        }
        ToolInput::Browser(input) => {
            let mut document = serde_json::to_value(input).map_err(|_| GatewayError::Internal)?;
            document.sort_all_objects();
            serde_json::to_writer(&mut hash, &(prefix.0, prefix.1, prefix.2, document))
        }
    }
    .map_err(|_| GatewayError::Internal)?;
    Ok(hash.0.finalize().into())
}
